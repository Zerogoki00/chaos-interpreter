use anyhow::{bail, Context, Result};
use nss_emulator::host::HeadlessHost;
use nss_emulator::movie::{MovieAudioDecoder, MovieDecoder};
use nss_emulator::render::{compose_cpu, Surface, Vulkan, FRAME_BYTES, FRAME_CLEAR};
use nss_emulator::save::Snapshot;
use nss_emulator::scene::ScrollbarStep;
use nss_emulator::script::vm::{Action, Value, Vm};
use nss_emulator::script::{FrameId, ScriptContext};
use nss_emulator::vfs::{display_bytes, guest_bytes, Vfs};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn game_dir() -> PathBuf {
    std::env::var_os("NSS_GAME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
}

fn encode_cp932(s: &str) -> Vec<u8> {
    guest_bytes(s).expect("valid CP932 literal").into_owned()
}

/// Movies opened with `packed_alpha = true` (`CreateMovie(..., true, ...)`).
const PACKED_ALPHA_MOVIES: &[&str] = &[
    "mvA.ngs",
    "mvB.ngs",
    "mvC.ngs",
    "mvD.ngs",
    "mvE.ngs",
    "mvF.ngs",
    "mvG.ngs",
    "mvH.ngs",
    "mvI.ngs",
    "mvNH02.ngs",
    "mvアイキャッチ01.ngs",
    "mvアイキャッチ02.ngs",
    "mvフリッカー.ngs",
];

#[test]
#[ignore = "requires the analyzed game installation (51 dx/ movies)"]
fn installed_sweep_all_51_dx_movies() -> Result<()> {
    let dx_dir = game_dir().join("dx");
    let mut files: Vec<PathBuf> = fs::read_dir(&dx_dir)
        .with_context(|| format!("reading {}", dx_dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    assert_eq!(
        files.len(),
        51,
        "expected 51 movie files in {}",
        dx_dir.display()
    );

    let mut video_ok = 0usize;
    let mut full_eof_ok = 0usize;
    let mut packed_alpha_ok = 0usize;
    let mut audio_ok = 0usize;

    for path in &files {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("<non-utf8>");
        let file_bytes = fs::metadata(path)
            .with_context(|| format!("stat {name}"))?
            .len();

        // 1. Video decode: open at t=0, sample mid-stream (and all the way to EOF for every clip
        //    <= 15 MB — 45 of 51 movies — plus multi-second decode on the 6 large cutscenes),
        //    verify non-empty pixels, rewind/loop, and validate `seek_within_duration`.
        let mut dec = MovieDecoder::open(path, false)?
            .with_context(|| format!("MovieDecoder::open({name}, false) returned None"))?;
        let w = dec.surface().width;
        let h = dec.surface().height;
        assert!(w > 0 && h > 0, "{name}: invalid dimensions {w}x{h}");
        assert_eq!(
            dec.surface().pixels.len(),
            (w as usize) * (h as usize) * 4,
            "{name}: pixel buffer mismatch"
        );
        let first_rev = dec.surface().revision;
        let probed_dur_ms = dec.duration_ms().unwrap_or(1000).max(100);
        let probe_ms = 250u64.min(probed_dur_ms / 2).max(34);
        dec.sample(probe_ms, false)
            .with_context(|| format!("{name}: sampling video at {probe_ms} ms"))?;
        let mid_rev = dec.surface().revision;
        assert!(
            mid_rev >= first_rev,
            "{name}: revision regressed ({first_rev} -> {mid_rev})"
        );
        let mut saw_nonzero_pixel = dec.surface().pixels.iter().any(|&b| b != 0);

        if file_bytes <= 15 * 1024 * 1024 {
            // Decode every frame to EOF on all 45 scene/effect/eyecatch movies.
            dec.sample(u64::MAX, false)
                .with_context(|| format!("{name}: decoding video to EOF"))?;
            assert!(
                dec.finished(),
                "{name}: non-looping decode past EOF must set finished()"
            );
            saw_nonzero_pixel |= dec.surface().pixels.iter().any(|&b| b != 0);
            let exact_dur = dec
                .duration_ms()
                .with_context(|| format!("{name}: duration_ms missing after EOF"))?;
            assert!(exact_dur > 0, "{name}: exact EOF duration must be positive");
            // Rewind via looping sample back to 0 ms and verify in-range & out-of-range seeks.
            dec.sample(0, true)
                .with_context(|| format!("{name}: rewinding video to 0 ms"))?;
            assert!(
                !dec.finished(),
                "{name}: looping rewind must clear finished()"
            );
            let mid_target = (exact_dur / 2).min(exact_dur.saturating_sub(1));
            if exact_dur > 100 {
                assert!(
                    dec.seek_within_duration(mid_target, false)
                        .with_context(|| format!("{name}: seek_within_duration({mid_target})"))?,
                    "{name}: in-range seek at {mid_target} ms (dur={exact_dur} ms) must succeed"
                );
                saw_nonzero_pixel |= dec.surface().pixels.iter().any(|&b| b != 0);
            }
            assert!(
                !dec.seek_within_duration(exact_dur, false)
                    .with_context(|| format!("{name}: seek_within_duration(EOF={exact_dur})"))?,
                "{name}: seek at exact EOF ({exact_dur} ms) must return false"
            );
            full_eof_ok += 1;
        } else {
            // Large multi-minute cutscenes (> 15 MB): decode through 2000 ms (60+ frames) and
            // verify revision advances, rewind works, and boundary seeks behave accurately.
            let multi_sec_ms = 2000u64.min(probed_dur_ms.saturating_sub(100)).max(probe_ms);
            dec.sample(multi_sec_ms, false)
                .with_context(|| format!("{name}: sampling video at {multi_sec_ms} ms"))?;
            assert!(
                dec.surface().revision > first_rev,
                "{name}: expected revision to advance across {multi_sec_ms} ms"
            );
            saw_nonzero_pixel |= dec.surface().pixels.iter().any(|&b| b != 0);
            dec.sample(0, true)
                .with_context(|| format!("{name}: rewinding video to 0 ms"))?;
            assert!(
                dec.seek_within_duration(probe_ms, false)
                    .with_context(|| format!("{name}: seek_within_duration({probe_ms})"))?,
                "{name}: in-range seek at {probe_ms} ms must succeed"
            );
            assert!(
                !dec.seek_within_duration(probed_dur_ms, false)
                    .with_context(|| format!("{name}: seek_within_duration({probed_dur_ms})"))?,
                "{name}: seek at declared duration ({probed_dur_ms} ms) must return false"
            );
        }
        assert!(
            saw_nonzero_pixel,
            "{name}: decoded video pixels were entirely zero"
        );
        video_ok += 1;

        // 2. Packed-alpha verification for all 13 packed-alpha movies in the game.
        if PACKED_ALPHA_MOVIES.contains(&name) {
            let mut alpha_dec = MovieDecoder::open(path, true)?
                .with_context(|| format!("MovieDecoder::open({name}, true) returned None"))?;
            assert_eq!(
                alpha_dec.surface().width,
                w,
                "{name}: packed-alpha width mismatch"
            );
            assert_eq!(
                alpha_dec.surface().height,
                h / 2,
                "{name}: packed-alpha height should be half of {h}"
            );
            assert!(
                alpha_dec.surface().has_alpha,
                "{name}: packed-alpha surface must set has_alpha"
            );
            alpha_dec
                .sample(probe_ms, false)
                .with_context(|| format!("{name}: packed-alpha sample at {probe_ms} ms"))?;
            let mid_alpha_ms = (probed_dur_ms / 2).max(probe_ms);
            alpha_dec
                .sample(mid_alpha_ms, false)
                .with_context(|| format!("{name}: packed-alpha sample at {mid_alpha_ms} ms"))?;
            packed_alpha_ok += 1;
        }

        // 3. Audio stream decode & seek verification for every movie that embeds audio.
        if let Some(mut adec) = MovieAudioDecoder::open(path)
            .with_context(|| format!("MovieAudioDecoder::open({name})"))?
        {
            assert!(
                adec.sample_rate() > 0 && adec.channels() > 0,
                "{name}: invalid audio stream {} Hz / {} ch",
                adec.sample_rate(),
                adec.channels()
            );
            let mut buf = vec![[0i16; 2]; 2048];
            let n0 = adec
                .read_frames(&mut buf)
                .with_context(|| format!("{name}: reading initial audio frames"))?;
            assert!(n0 > 0, "{name}: audio stream decoded 0 initial frames");
            // Seek to mid-stream (at least 0.25 s) and verify decode, then rewind to 0.
            let mid_ms = (probed_dur_ms / 2).max(250);
            let target_frame = (u64::from(adec.sample_rate()) * mid_ms) / 1000;
            adec.seek_frame(target_frame)
                .with_context(|| format!("{name}: seeking audio to frame {target_frame}"))?;
            let _ = adec
                .read_frames(&mut buf)
                .with_context(|| format!("{name}: reading audio after seek"))?;
            adec.seek_frame(0)
                .with_context(|| format!("{name}: rewinding audio to frame 0"))?;
            let n_rewind = adec
                .read_frames(&mut buf)
                .with_context(|| format!("{name}: reading audio after rewind"))?;
            assert!(
                n_rewind > 0,
                "{name}: audio stream decoded 0 frames after rewind"
            );
            audio_ok += 1;
        }
    }

    assert_eq!(video_ok, 51, "all 51 dx/ movies must decode video");
    assert_eq!(
        full_eof_ok, 45,
        "all 45 <=15 MB dx/ movies must decode cleanly to EOF"
    );
    assert_eq!(
        packed_alpha_ok,
        PACKED_ALPHA_MOVIES.len(),
        "all packed-alpha movies must decode"
    );
    assert_eq!(
        audio_ok, 51,
        "all 51 dx/ movies in this installation embed decodable audio streams"
    );
    eprintln!(
        "dx/ movie sweep OK: {video_ok}/51 video ({full_eof_ok} full-EOF), {packed_alpha_ok} packed-alpha, {audio_ok} audio streams"
    );
    Ok(())
}

/// Strategy for a single full-game playthrough from Start through Chapter 10 + End Credits.
#[derive(Clone, Debug)]
struct RoutePlan {
    name: &'static str,
    underwear_patch: bool,
    /// For each Delusion Trigger number (1..=44): 0 = Neutral (timeout), 1 = Negative, 2 = Positive.
    trigger_choice: [u8; 45],
    /// Choice sequence for `ch01_003` Yes/No questions: true = YES (`@選択肢１`), false = NO (`@選択肢２`).
    ch01_yes_no_seq: [bool; 3],
    /// Checkboxes (1..=25) to click in `SetKarte()`, plus an extra toggle-off check.
    karte_checks: Vec<usize>,
    /// Choice sequence for `ch06_127` Yes/No survival puzzle:
    /// true = Path A (YES->NO->YES->NO->YES), false = Path B (NO->YES->NO->NO->YES).
    ch06_alt_path: bool,
    /// If true, answer all 15 questions in `ch10_212` correctly (`$バット == 0` -> Route AA `ch10_215`).
    /// If false, answer deliberately wrong (`$バット == 1` -> Route A `ch10_214` only).
    ch10_212_all_correct: bool,
    /// Whether to run mid-chapter Snapshot round-trips & CPU==Vulkan spot-checks during this pass.
    verify_snapshots_and_gpu: bool,
    /// Whether to run the mid-Delusion Trigger Snapshot/Neutral-branch and `ch06_127` Bad End forks.
    verify_trigger_and_bad_end_forks: bool,
}

#[derive(Default)]
struct PassStats {
    chapters_entered: BTreeSet<String>,
    helpers_called: BTreeSet<String>,
    /// Trigger index (1..=44) -> observed `$妄想トリガーN` value (0/1/2) when entering its branch.
    trigger_outcomes: BTreeMap<usize, i32>,
    karte_visited: bool,
    karte_point: Option<i32>,
    snapshot_roundtrips: usize,
    gpu_parity_checks: usize,
    cube_gpu_checks: usize,
    trigger_snapshot_fork_verified: bool,
    ch06_bad_end_verified: bool,
    ch10_212_bat: Option<i32>,
    ex_npa_textures_loaded: usize,
    steps: u64,
}

fn choice_raw_y(vm: &Vm, choice_suffix: &[u8]) -> Option<i32> {
    let scene = vm.active_scene()?;
    let mut needle = Vec::with_capacity(choice_suffix.len() + 12);
    needle.extend_from_slice(choice_suffix);
    needle.extend_from_slice(b"/MouseUsual/");
    for tex in scene.textures() {
        let matched = tex.name.starts_with(&needle)
            || tex
                .name
                .windows(needle.len() + 1)
                .any(|w| w[0] == b'/' && &w[1..] == needle.as_slice());
        if matched {
            return Some(tex.y + tex.surface.height / 2);
        }
    }
    for rect in scene.rectangles() {
        let matched = rect.name.starts_with(&needle)
            || rect
                .name
                .windows(needle.len() + 1)
                .any(|w| w[0] == b'/' && &w[1..] == needle.as_slice());
        if matched {
            return Some(rect.y + rect.surface.height / 2);
        }
    }
    None
}

fn find_opaque_choice_point(vm: &Vm, choice_suffix: &[u8]) -> Option<(i32, i32)> {
    let scene = vm.active_scene()?;
    let mut needle = Vec::with_capacity(choice_suffix.len() + 12);
    needle.extend_from_slice(choice_suffix);
    needle.extend_from_slice(b"/MouseUsual/");
    for tex in scene.textures() {
        let matched = tex.name.starts_with(&needle)
            || tex
                .name
                .windows(needle.len() + 1)
                .any(|w| w[0] == b'/' && &w[1..] == needle.as_slice());
        if !matched {
            continue;
        }
        let w = tex.surface.width;
        let h = tex.surface.height;
        // Scan for an opaque pixel inside the 800x600 screen (or center if no alpha).
        if !tex.surface.has_alpha {
            let cx = (tex.x + w / 2).clamp(0, 799);
            let cy = (tex.y + h / 2).clamp(0, 599);
            return Some((cx, cy));
        }
        let step_x = (w / 32).max(1);
        let step_y = (h / 32).max(1);
        for ly in (0..h).step_by(step_y as usize) {
            let sy = tex.y + ly;
            if !(0..600).contains(&sy) {
                continue;
            }
            for lx in (0..w).step_by(step_x as usize) {
                let sx = tex.x + lx;
                if !(0..800).contains(&sx) {
                    continue;
                }
                let idx = (ly as usize) * tex.surface.stride + (lx as usize) * 4 + 3;
                if tex.surface.pixels.get(idx).copied().unwrap_or(0) > 0 {
                    return Some((sx, sy));
                }
            }
        }
        // Fallback: full pixel scan.
        for ly in 0..h {
            let sy = tex.y + ly;
            if !(0..600).contains(&sy) {
                continue;
            }
            for lx in 0..w {
                let sx = tex.x + lx;
                if !(0..800).contains(&sx) {
                    continue;
                }
                let idx = (ly as usize) * tex.surface.stride + (lx as usize) * 4 + 3;
                if tex.surface.pixels.get(idx).copied().unwrap_or(0) > 0 {
                    return Some((sx, sy));
                }
            }
        }
    }
    for rect in scene.rectangles() {
        let matched = rect.name.starts_with(&needle)
            || rect
                .name
                .windows(needle.len() + 1)
                .any(|w| w[0] == b'/' && &w[1..] == needle.as_slice());
        if matched {
            return Some((
                (rect.x + rect.surface.width / 2).clamp(0, 799),
                (rect.y + rect.surface.height / 2).clamp(0, 599),
            ));
        }
    }
    None
}

fn current_position_string(vm: &Vm) -> String {
    match vm.position() {
        Some((f, pc)) => format!(
            "{} / {} @{pc}",
            display_bytes(&vm.file(f).path),
            display_bytes(&vm.frame(f).name)
        ),
        None => "<terminated>".to_string(),
    }
}

fn parse_fullwidth_number(bytes: &[u8]) -> Option<usize> {
    let (s, _, _) = encoding_rs::SHIFT_JIS.decode(bytes);
    let mut ascii = String::new();
    for ch in s.chars() {
        match ch {
            '０'..='９' => ascii.push(char::from(b'0' + (ch as u32 - '０' as u32) as u8)),
            '0'..='9' => ascii.push(ch),
            _ => return None,
        }
    }
    ascii.parse().ok()
}

fn active_trigger_number_keyed(vm: &Vm, key: &[u8]) -> Option<usize> {
    let Value::Text(t) = vm.variables.get(key)? else {
        return None;
    };
    parse_fullwidth_number(t)
}

fn var_as_i32_keyed(vm: &Vm, key: &[u8]) -> Option<i32> {
    match vm.variables.get(key)? {
        Value::Number(n) => Some(*n as i32),
        Value::Text(t) => std::str::from_utf8(t).ok()?.parse().ok(),
    }
}

fn var_as_i32(vm: &Vm, name: &str) -> Option<i32> {
    var_as_i32_keyed(vm, &encode_cp932(name))
}

fn verify_gpu_parity(vm: &Vm, gpu: &mut Vulkan, label: &str) -> Result<bool> {
    let layers = vm.active_scene().unwrap().layers();
    let mut cpu = vec![0u8; FRAME_BYTES];
    compose_cpu(FRAME_CLEAR, &layers, &mut cpu)?;
    let vk = gpu.compose(FRAME_CLEAR, &layers)?;
    let has_cube = layers.iter().any(|l| matches!(l.surface, Surface::Cube(_)));
    if has_cube {
        let mut max_diff = 0u8;
        let mut sum_diff = 0u64;
        for (&a, &b) in cpu.iter().zip(vk) {
            let d = a.abs_diff(b);
            max_diff = max_diff.max(d);
            sum_diff += u64::from(d);
        }
        let mean = sum_diff as f64 / FRAME_BYTES as f64;
        assert!(
            max_diff <= 8 && mean < 0.25,
            "CPU vs Vulkan cube divergence at {label}: max_diff={max_diff}, mean={mean:.4}"
        );
    } else if cpu.as_slice() != vk {
        let mut diffs = 0usize;
        let mut max_diff = 0u8;
        for (&a, &b) in cpu.iter().zip(vk) {
            let d = a.abs_diff(b);
            if d > 0 {
                diffs += 1;
                max_diff = max_diff.max(d);
            }
        }
        bail!(
            "CPU vs Vulkan non-cube divergence at {label}: {diffs} differing bytes, max_diff={max_diff}"
        );
    }
    Ok(has_cube)
}

fn verify_snapshot_roundtrip(vm: &mut Vm, label: &str) -> Result<Snapshot> {
    let before_pos = vm.position();
    let before_time = vm.guest_time_ms();
    let before_layers = vm.active_scene().unwrap().layers();
    let mut before_cpu = vec![0u8; FRAME_BYTES];
    compose_cpu(FRAME_CLEAR, &before_layers, &mut before_cpu)?;

    let snap = Snapshot::capture(vm, None)
        .with_context(|| format!("Snapshot::capture failed at {label}"))?;
    let json = snap
        .to_json_bytes()
        .with_context(|| format!("Snapshot::to_json_bytes failed at {label}"))?;
    let decoded = Snapshot::from_json_bytes(&json)
        .with_context(|| format!("Snapshot::from_json_bytes failed at {label}"))?;
    vm.restore_snapshot(&decoded)
        .with_context(|| format!("Vm::restore_snapshot failed at {label}"))?;

    assert_eq!(
        vm.position(),
        before_pos,
        "Snapshot restore changed VM position at {label}"
    );
    assert_eq!(
        vm.guest_time_ms(),
        before_time,
        "Snapshot restore changed guest_time_ms at {label}"
    );
    let after_layers = vm.active_scene().unwrap().layers();
    let mut after_cpu = vec![0u8; FRAME_BYTES];
    compose_cpu(FRAME_CLEAR, &after_layers, &mut after_cpu)?;
    if before_cpu != after_cpu {
        let diffs = before_cpu
            .iter()
            .zip(&after_cpu)
            .filter(|(a, b)| a != b)
            .count();
        bail!("Snapshot round-trip pixel mismatch at {label}: {diffs} bytes differ");
    }
    Ok(decoded)
}

/// Restore a snapshot captured mid-Delusion Trigger #1 (`ProcessTrigger` in `Wait::Choice` +
/// `ProcessPosi` + `ProcessNega` + active `<PRE>` dialogue) onto a fresh `Vm`, do NOT click
/// either trigger side, and verify Neutral timeout cleanly completes `EndTrigger()` and enters
/// `ch01_006_妄想トリガー１■` with `$妄想トリガー１ == 0`.
fn verify_mid_trigger_neutral_fork(vfs: &Arc<Vfs>, snap: &Snapshot) -> Result<()> {
    let ctx = ScriptContext::load(vfs, b"nss/boot.nss", b"main")?;
    let mut fork = Vm::with_host(
        &ctx,
        Arc::clone(vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    fork.restore_snapshot(snap)
        .context("fresh-VM restore mid-ProcessTrigger failed")?;
    let trig1_choice = encode_cp932("トリガープロセス１/選択肢１");
    assert!(
        fork.waiting_for_choice() && find_opaque_choice_point(&fork, &trig1_choice).is_some(),
        "restored mid-trigger VM must preserve active ProcessTrigger Wait::Choice"
    );
    fork.variables
        .set(b"$SYSTEM_skip_absolute", Value::Number(1.0))?;
    let ch01_006_frame = encode_cp932("ch01_006_妄想トリガー１■");
    let mut entered_ch01_006 = false;
    for _ in 0..100_000usize {
        if !fork.waiting_for_movie() {
            fork.set_skip(true);
        }
        for _ in 0..50_000 {
            let Some(step) = fork.step()? else { break };
            if fork.frame(step.frame).name == ch01_006_frame {
                entered_ch01_006 = true;
                break;
            }
        }
        if entered_ch01_006 {
            break;
        }
        if fork.waiting_for_text_input() {
            fork.key_pressed();
            continue;
        }
        if let Some(d) = fork.next_deadline() {
            fork.advance_to(d.max(fork.guest_time_ms().saturating_add(1)))?;
        } else {
            fork.key_pressed();
            fork.advance_to(fork.guest_time_ms().saturating_add(16))?;
        }
    }
    assert!(
        entered_ch01_006,
        "mid-trigger Neutral fork did not enter ch01_006 (stuck at {})",
        current_position_string(&fork)
    );
    assert_eq!(
        var_as_i32(&fork, "$妄想トリガー１").unwrap_or(0),
        0,
        "mid-trigger Neutral fork must take $妄想トリガー１ == 0"
    );
    assert!(
        find_opaque_choice_point(&fork, &trig1_choice).is_none(),
        "EndTrigger() must retire trigger choice hitboxes before ch01_006"
    );
    Ok(())
}

/// Restore a snapshot captured at the `ch06_127` survival choice onto a fresh `Vm`, deliberately
/// fail (`YES -> YES -> YES`, reaching `$６章選択肢 == 0`), play through the entire instant Bad End
/// (`[text024]`, `[text025]`, `dx/mvやられ02.ngs`, `ClearAll(5000)`, `$GameName = "ゲームオーバー"`),
/// and verify clean return to `boot.nss` `TitleSelect` with `$GameName == 0`.
fn verify_ch06_127_bad_end_fork(
    vfs: &Arc<Vfs>,
    snap: &Snapshot,
    gpu: &mut Option<Vulkan>,
) -> Result<()> {
    let ctx = ScriptContext::load(vfs, b"nss/boot.nss", b"main")?;
    let mut fork = Vm::with_host(
        &ctx,
        Arc::clone(vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    fork.restore_snapshot(snap)
        .context("fresh-VM restore at ch06_127 survival choice failed")?;
    fork.variables
        .set(b"$SYSTEM_skip_absolute", Value::Number(1.0))?;

    let title_select_frame = encode_cp932("TitleSelect");
    let ch06_127_frame = encode_cp932("ch06_127_妄想トリガー２８■");
    let choice_yes = encode_cp932("選択肢１");
    let game_over_val = encode_cp932("ゲームオーバー");
    let mut saw_game_over_flag = false;
    let mut saw_bad_end_movie = false;
    let mut returned_to_title = false;

    for _ in 0..200_000usize {
        if !fork.waiting_for_choice() && !fork.waiting_for_movie() {
            fork.set_skip(true);
        }
        for _ in 0..50_000 {
            let Some(step) = fork.step()? else { break };
            if !saw_bad_end_movie {
                if let Action::Command { ref name, ref args } = step.action {
                    if name == b"CreateMovie"
                        && args.iter().any(|a| display_bytes(a).contains("mvやられ02"))
                    {
                        saw_bad_end_movie = true;
                        verify_snapshot_roundtrip(&mut fork, "ch06_127_BadEnd::mvやられ02")?;
                        if let Some(g) = gpu.as_mut() {
                            verify_gpu_parity(&fork, g, "ch06_127_BadEnd::mvやられ02")?;
                        }
                    }
                }
            }
            if !saw_game_over_flag
                && matches!(
                    fork.variables.get(b"$GameName"),
                    Some(Value::Text(t)) if t.as_slice() == game_over_val.as_slice()
                )
            {
                saw_game_over_flag = true;
            }
            if matches!(step.action, Action::Select) {
                break;
            }
        }
        if fork.waiting_for_choice() {
            let fg_name = fork.position().map(|(f, _)| fork.frame(f).name.as_slice());
            if fg_name == Some(title_select_frame.as_slice()) {
                returned_to_title = true;
                break;
            }
            if fg_name == Some(ch06_127_frame.as_slice()) {
                // Fatal path: state 0 -> YES(2) -> YES(7) -> YES(0 = instant Bad End!).
                let pt = find_opaque_choice_point(&fork, &choice_yes)
                    .context("missing YES choice in ch06_127 Bad End fork")?;
                fork.click(Some(pt));
                continue;
            }
        }
        if fork.waiting_for_movie() {
            if let Some(d) = fork.next_deadline() {
                fork.advance_to(d.max(fork.guest_time_ms().saturating_add(1)))?;
            }
            fork.confirm();
            continue;
        }
        if fork.waiting_for_text_input() {
            fork.key_pressed();
            continue;
        }
        if let Some(d) = fork.next_deadline() {
            fork.advance_to(d.max(fork.guest_time_ms().saturating_add(1)))?;
        } else {
            fork.key_pressed();
            fork.advance_to(fork.guest_time_ms().saturating_add(16))?;
        }
    }
    assert!(
        saw_bad_end_movie,
        "ch06_127 Bad End fork did not play dx/mvやられ02.ngs"
    );
    assert!(
        saw_game_over_flag,
        "ch06_127 Bad End fork did not set $GameName = ゲームオーバー"
    );
    assert!(
        returned_to_title,
        "ch06_127 Bad End fork did not return to boot.nss TitleSelect (at {})",
        current_position_string(&fork)
    );
    assert_eq!(
        var_as_i32(&fork, "$GameName"),
        Some(0),
        "boot.nss must reset $GameName = 0 upon returning to TitleSelect after Game Over"
    );
    Ok(())
}

fn run_until_title_select(vm: &mut Vm) -> Result<()> {
    let title_select_frame = encode_cp932("TitleSelect");
    let congrats_frame = encode_cp932("TitleCongratulations");
    for _ in 0..400_000 {
        while let Some(_step) = vm.step()? {
            if let Some((f, _)) = vm.position() {
                if vm.frame(f).name == congrats_frame {
                    // Keep stepping; WaitKey inside TitleCongratulations will pause below.
                }
            }
        }
        if vm.waiting_for_choice() {
            if let Some((f, _)) = vm.position() {
                if vm.frame(f).name == title_select_frame {
                    return Ok(());
                }
            }
        }
        if vm.waiting_for_movie() || vm.waiting_for_text_input() {
            vm.confirm();
            continue;
        }
        if let Some(d) = vm.next_deadline() {
            let target = d.max(vm.guest_time_ms().saturating_add(1));
            vm.advance_to(target)?;
        } else {
            // Unbounded WaitKey (e.g., TitleCongratulations or logo WaitKey)
            vm.key_pressed();
            vm.advance_to(vm.guest_time_ms().saturating_add(16))?;
        }
    }
    bail!(
        "did not reach TitleSelect (stuck at {})",
        current_position_string(vm)
    )
}

fn run_full_pass(
    vfs: &Arc<Vfs>,
    vm: &mut Vm,
    gpu: &mut Option<Vulkan>,
    plan: &RoutePlan,
) -> Result<PassStats> {
    let mut stats = PassStats::default();
    vm.variables.set(
        &encode_cp932("#下着パッチ"),
        Value::Number(if plan.underwear_patch { 1.0 } else { 0.0 }),
    )?;
    // Enable absolute skip so unread dialogue/waits advance deterministically at high speed
    // while still executing EVERY script statement, <PRE> block, inline worker, choice, and movie!
    vm.variables
        .set(b"$SYSTEM_skip_absolute", Value::Number(1.0))?;

    // Click Start (`タイトル開始`) on title screen if currently paused at TitleSelect.
    if vm.waiting_for_choice() {
        let start_pt = find_opaque_choice_point(vm, &encode_cp932("タイトル開始"))
            .context("could not find Start button on title screen")?;
        vm.click(Some(start_pt));
    }

    let title_select_frame = encode_cp932("TitleSelect");
    let process_trigger_frame = encode_cp932("ProcessTrigger");
    let set_karte_frame = encode_cp932("SetKarte");
    let ch10_212_frame = encode_cp932("ch10_212_Ａ僕は");
    let ch01_003_frame = encode_cp932("ch01_003_チャット■");
    let ch06_127_frame = encode_cp932("ch06_127_妄想トリガー２８■");
    let chapter_name_key = encode_cp932("$ChapterName");
    let trigger_name_key = encode_cp932("$妄想トリガー名");
    let trigger_c1_key = encode_cp932("トリガープロセス１/選択肢１");
    let trigger_c2_key = encode_cp932("トリガープロセス１/選択肢２");
    let choice1_key = encode_cp932("選択肢１");
    let choice2_key = encode_cp932("選択肢２");
    let ch06_choice_key = encode_cp932("$６章選択肢");
    let bat_key = encode_cp932("$バット");
    let trigger_var_keys: Vec<Vec<u8>> = (0..=44)
        .map(|n| {
            if n == 0 {
                Vec::new()
            } else {
                encode_cp932(&format!("$妄想トリガー{}", to_fullwidth(n)))
            }
        })
        .collect();

    // 15 answers in ch10_212_Ａ僕は: true = YES (@選択肢１), false = NO (@選択肢２)
    // Q1,Q2=YES; Q3,Q4,Q5=NO; Q6..Q15=YES -> all 15 correct ($バット == 0 -> Route AA).
    const CH10_212_CORRECT: [bool; 15] = [
        true, true, false, false, false, true, true, true, true, true, true, true, true, true, true,
    ];
    let mut ch10_212_q_idx = 0usize;
    let mut ch01_003_q_idx = 0usize;
    let mut handled_triggers = BTreeSet::<usize>::new();
    let mut entered_boot_start = false;
    let mut spot_checked_chapters = BTreeSet::<String>::new();
    let spot_check_targets: BTreeSet<&str> = [
        "ch01_002_西條拓巳",
        "ch01_003_チャット■",
        "ch01_010_９月３０日火",
        "ch02_033_葉月志乃■",
        "ch02_039_予知能力",
        "ch04_085_妄想トリガー１７■",
        "ch06_127_妄想トリガー２８■",
        "ch08_161_妄想トリガー３６■",
        "ch10_212_Ａ僕は",
        "ch10_214_Ａ鈍色の空の下",
        "215_ＡＡルートグッドエンド",
        "ch10_220_Ｂ幸せな夢",
        "ched_222_エンドクレジット",
    ]
    .into_iter()
    .collect();

    let mut karte_done_steps = 0usize;
    let mut stall_iters = 0usize;
    let mut frozen_clock_iters = 0usize;
    let mut last_pos = vm.position();
    let mut last_time = vm.guest_time_ms();
    let mut cached_frame: Option<(FrameId, String, String, bool)> = None;

    let trigger_needs_click = |vm: &Vm| -> bool {
        if find_opaque_choice_point(vm, &trigger_c1_key).is_none() {
            return false;
        }
        let Some(tnum) = active_trigger_number_keyed(vm, &trigger_name_key) else {
            return false;
        };
        let wanted = plan.trigger_choice[tnum];
        if wanted == 0 {
            return false;
        }
        var_as_i32_keyed(vm, &trigger_var_keys[tnum]).unwrap_or(0) != i32::from(wanted)
    };

    for iter in 0..4_000_000usize {
        // Keep skip active whenever not locked, not in a choice/movie, and not waiting to
        // select a non-neutral Delusion Trigger (just like releasing Ctrl to click a trigger).
        if !vm.waiting_for_choice() && !vm.waiting_for_movie() && !trigger_needs_click(vm) {
            vm.set_skip(true);
        }

        // Step up to a batch of VM instructions until all runnable processes pause.
        for _ in 0..200_000 {
            let Some(step) = vm.step().with_context(|| {
                format!(
                    "VM step error in pass {} at {}",
                    plan.name,
                    current_position_string(vm)
                )
            })?
            else {
                break;
            };
            stats.steps += 1;

            let frame_changed = cached_frame
                .as_ref()
                .is_none_or(|(fid, _, _, _)| *fid != step.frame);
            if frame_changed {
                let file_path = display_bytes(&vm.file(step.frame).path).into_owned();
                let frame_name = display_bytes(&vm.frame(step.frame).name).into_owned();
                let is_trigger_frame = frame_name == "SetTrigger" || frame_name == "ProcessTrigger";
                if file_path.contains("boot_開始スクリプト") {
                    entered_boot_start = true;
                }
                if (frame_name.starts_with("ch") || frame_name.starts_with("215_"))
                    && stats.chapters_entered.insert(frame_name.clone())
                {
                    if frame_name.contains("妄想トリガー") {
                        if let Some(tnum) = active_trigger_number_keyed(vm, &trigger_name_key) {
                            let val = var_as_i32_keyed(vm, &trigger_var_keys[tnum]).unwrap_or(0);
                            stats.trigger_outcomes.entry(tnum).or_insert(val);
                            assert_eq!(
                                val,
                                i32::from(plan.trigger_choice[tnum]),
                                "[{}] TRIGGER MISMATCH #{tnum} in {frame_name}: got={val}, expected={} (handled={})",
                                plan.name,
                                plan.trigger_choice[tnum],
                                handled_triggers.contains(&tnum)
                            );
                        }
                    }
                    if frame_name == "ch10_205_Ａインターミッション５２ａ"
                        || frame_name == "ch10_216_Ｂインターミッション５２ｂ"
                    {
                        eprintln!(
                            "[{}] route branch {frame_name}: $TrueEndCount={:?}, #ClearA={:?}, #ClearB={:?}",
                            plan.name,
                            var_as_i32(vm, "$TrueEndCount"),
                            var_as_i32(vm, "#ClearA"),
                            var_as_i32(vm, "#ClearB"),
                        );
                    }
                    if frame_name == "ch10_214_Ａ鈍色の空の下" {
                        stats.ch10_212_bat = var_as_i32_keyed(vm, &bat_key);
                    }
                }
                for helper in [
                    "function_select.nss",
                    "function_karte.nss",
                    "function_chat.nss",
                    "function_board.nss",
                    "function_mmo.nss",
                    "function_stand.nss",
                ] {
                    if file_path.ends_with(helper) {
                        stats.helpers_called.insert(helper.to_string());
                    }
                }
                cached_frame = Some((step.frame, file_path, frame_name, is_trigger_frame));
            }
            let (_, _, ref frame_name, is_trigger_frame) = *cached_frame.as_ref().unwrap();

            // Release fast-skip as soon as SetTrigger / ProcessTrigger starts for a non-neutral
            // trigger so foreground skip does not race ahead into EndTrigger() before ProcessTrigger
            // walks its 44-branch `else if` chain and sets `$妄想トリガーN`.
            if is_trigger_frame {
                if let Some(tnum) = active_trigger_number_keyed(vm, &trigger_name_key) {
                    let wanted = plan.trigger_choice[tnum];
                    if wanted != 0
                        && var_as_i32_keyed(vm, &trigger_var_keys[tnum]).unwrap_or(0)
                            != i32::from(wanted)
                    {
                        vm.set_skip(false);
                    }
                }
            }

            if let Action::CreateTexture(ref args) = step.action {
                if args.source.starts_with(b"ex/") || args.source.starts_with(b"ex\\") {
                    stats.ex_npa_textures_loaded += 1;
                }
            }
            // Periodic mid-chapter Snapshot round-trip & CPU==Vulkan spot check at safe statements.
            if plan.verify_snapshots_and_gpu
                && matches!(step.action, Action::Command { ref name, .. } if name == b"LoadText" || name == b"CreateProcess")
                && !vm.waiting_for_choice()
                && !vm.waiting_for_movie()
                && vm.position().is_some()
            {
                let fg_chapter = vm
                    .variables
                    .get(&chapter_name_key)
                    .and_then(|v| match v {
                        Value::Text(t) => Some(display_bytes(t).into_owned()),
                        _ => None,
                    })
                    .unwrap_or_else(|| frame_name.clone());
                if (spot_check_targets.contains(fg_chapter.as_str())
                    || spot_check_targets.contains(frame_name.as_str()))
                    && !spot_checked_chapters.contains(&fg_chapter)
                {
                    spot_checked_chapters.insert(fg_chapter.clone());
                    let label = format!("{}::{fg_chapter}", plan.name);
                    verify_snapshot_roundtrip(vm, &label)?;
                    stats.snapshot_roundtrips += 1;
                    if let Some(g) = gpu.as_mut() {
                        if verify_gpu_parity(vm, g, &label)? {
                            stats.cube_gpu_checks += 1;
                        }
                        stats.gpu_parity_checks += 1;
                    }
                }
            }
            if matches!(step.action, Action::Select) {
                break;
            }
        }

        let pos = vm.position();
        let now = vm.guest_time_ms();
        if pos == last_pos {
            stall_iters += 1;
            if now == last_time {
                frozen_clock_iters += 1;
            } else {
                frozen_clock_iters = 0;
            }
            if frozen_clock_iters > 500 || stall_iters > 100_000 {
                let present_text = vm.variables.get(b"$SYSTEM_present_text").map(|v| match v {
                    Value::Text(t) => display_bytes(t).into_owned(),
                    Value::Number(n) => format!("{n}"),
                });
                let skip_v = vm.variables.get(b"$SYSTEM_skip").cloned();
                let skip_lock_v = vm.variables.get(b"$SYSTEM_skip_lock").cloned();
                let menu_lock_v = vm.variables.get(b"$SYSTEM_menu_lock").cloned();
                let text_erase_v = vm.variables.get(b"$SYSTEM_text_erase").cloned();
                let active_texts: Vec<String> = vm
                    .active_scene()
                    .map(|s| {
                        s.texts()
                            .iter()
                            .map(|t| {
                                format!(
                                    "{}(wait={},fin={},busy={},inline={},slot={}/{})",
                                    display_bytes(&t.name),
                                    t.waiting_state,
                                    t.finished,
                                    t.is_busy(),
                                    t.active_inline.is_some(),
                                    t.slot_index,
                                    t.slots.len()
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                bail!(
                    "pass {} stalled at {} (stall_iters={stall_iters}, frozen_clock_iters={frozen_clock_iters}, waiting_for_choice={}, waiting_for_text={}, waiting_for_movie={}, next_deadline={:?}, t={now}, iter={iter}, text={present_text:?}, skip={skip_v:?}, skip_lock={skip_lock_v:?}, menu_lock={menu_lock_v:?}, text_erase={text_erase_v:?}, texts={active_texts:?})",
                    plan.name,
                    current_position_string(vm),
                    vm.waiting_for_choice(),
                    vm.waiting_for_text_input(),
                    vm.waiting_for_movie(),
                    vm.next_deadline(),
                );
            }
        } else {
            stall_iters = 0;
            frozen_clock_iters = 0;
            last_pos = pos;
        }
        last_time = now;

        // Check if we returned to boot.nss `TitleSelect` after finishing Chapter 10 + End Credits!
        if entered_boot_start && vm.waiting_for_choice() {
            if let Some((f, _)) = vm.position() {
                if vm.frame(f).name == title_select_frame {
                    return Ok(stats);
                }
            }
        }

        // Handle foreground movie (MoviePlay): sample & let a few frames decode, then interrupt if allowed
        // or fast-forward to EOF!
        if vm.waiting_for_movie() {
            if let Some(d) = vm.next_deadline() {
                vm.advance_to(d.max(vm.guest_time_ms().saturating_add(1)))?;
            }
            vm.confirm();
            continue;
        }

        // Check for active Delusion Trigger worker (`ProcessTrigger`)!
        // Note: ProcessTrigger runs as a worker in `Wait::Choice` concurrently with foreground dialogue!
        let trigger_choice_active = find_opaque_choice_point(vm, &trigger_c1_key).is_some();
        if trigger_choice_active && vm.waiting_for_choice() {
            if let Some(tnum) = active_trigger_number_keyed(vm, &trigger_name_key) {
                if !handled_triggers.contains(&tnum) {
                    handled_triggers.insert(tnum);
                    if plan.verify_trigger_and_bad_end_forks
                        && tnum == 1
                        && !stats.trigger_snapshot_fork_verified
                    {
                        let label = format!("{}::MidTrigger#1", plan.name);
                        let snap = verify_snapshot_roundtrip(vm, &label)?;
                        stats.snapshot_roundtrips += 1;
                        if let Some(g) = gpu.as_mut() {
                            verify_gpu_parity(vm, g, &label)?;
                            stats.gpu_parity_checks += 1;
                        }
                        verify_mid_trigger_neutral_fork(vfs, &snap)?;
                        stats.trigger_snapshot_fork_verified = true;
                    }
                    let wanted = plan.trigger_choice[tnum];
                    if wanted == 2 {
                        let pt =
                            find_opaque_choice_point(vm, &trigger_c1_key).with_context(|| {
                                format!("missing positive trigger hitbox for #{tnum}")
                            })?;
                        vm.click(Some(pt));
                        continue;
                    } else if wanted == 1 {
                        let pt =
                            find_opaque_choice_point(vm, &trigger_c2_key).with_context(|| {
                                format!("missing negative trigger hitbox for #{tnum}")
                            })?;
                        vm.click(Some(pt));
                        continue;
                    }
                    // wanted == 0 (Neutral): intentionally do NOT click either side;
                    // let foreground dialogue advance past EndTrigger()!
                }
            }
        }

        // Check foreground Wait::Choice (Yes/No, SetKarte, TitleSelect, etc.).
        // Never fall into foreground Yes/No branches while a Delusion Trigger choice is active
        // (neutral triggers leave `トリガープロセス１/選択肢１` on screen concurrently with dialogue).
        let fg_frame_name = vm.position().map(|(f, _)| vm.frame(f).name.as_slice());
        if vm.waiting_for_choice()
            && !trigger_choice_active
            && fg_frame_name != Some(process_trigger_frame.as_slice())
            && !vm.waiting_for_text_input()
        {
            if fg_frame_name == Some(set_karte_frame.as_slice()) {
                stats.karte_visited = true;
                // Interactive Karte test: scroll via wheel, toggle checkboxes, then click カルテEXIT!
                if karte_done_steps == 0 {
                    // Spot-check GPU & Snapshot inside interactive SetKarte()!
                    if plan.verify_snapshots_and_gpu {
                        let label = format!("{}::SetKarte", plan.name);
                        verify_snapshot_roundtrip(vm, &label)?;
                        stats.snapshot_roundtrips += 1;
                        if let Some(g) = gpu.as_mut() {
                            verify_gpu_parity(vm, g, &label)?;
                            stats.gpu_parity_checks += 1;
                        }
                    }
                    // Click first checkbox twice (toggle ON then OFF) to test unchecking,
                    // then click each desired checkbox in `plan.karte_checks`!
                    if let Some(&first_cb) = plan.karte_checks.first() {
                        let cb_name = encode_cp932(&format!(
                            "カルテベース/カルテウィンドウ/カルテチョイス{first_cb}"
                        ));
                        if let Some(pt) = find_opaque_choice_point(vm, &cb_name) {
                            vm.click(Some(pt));
                            karte_done_steps = 1;
                            continue;
                        }
                    }
                    karte_done_steps = 2;
                } else if karte_done_steps == 1 {
                    // Uncheck the first checkbox again, then proceed to check all planned ones.
                    let first_cb = plan.karte_checks[0];
                    let cb_name = encode_cp932(&format!(
                        "カルテベース/カルテウィンドウ/カルテチョイス{first_cb}"
                    ));
                    if let Some(pt) = find_opaque_choice_point(vm, &cb_name) {
                        vm.click(Some(pt));
                    }
                    karte_done_steps = 2;
                    continue;
                } else if karte_done_steps - 2 < plan.karte_checks.len() {
                    let cb = plan.karte_checks[karte_done_steps - 2];
                    let cb_name =
                        encode_cp932(&format!("カルテベース/カルテウィンドウ/カルテチョイス{cb}"));
                    if let Some(raw_y) = choice_raw_y(vm, &cb_name) {
                        // `カルテベース` CreateWindow clips vertically around y=[60..350];
                        // scroll via mouse_wheel until the target checkbox is inside the window!
                        if raw_y > 330 {
                            let _ = vm.mouse_wheel(-1);
                            continue;
                        } else if raw_y < 85 {
                            let _ = vm.mouse_wheel(1);
                            continue;
                        }
                    }
                    let pt = find_opaque_choice_point(vm, &cb_name)
                        .with_context(|| format!("missing Karte checkbox #{cb} after scrolling"))?;
                    vm.click(Some(pt));
                    karte_done_steps += 1;
                    continue;
                } else {
                    // Click カルテEXIT to finish SetKarte()!
                    let exit_pt = find_opaque_choice_point(vm, &encode_cp932("カルテEXIT"))
                        .context("could not find カルテEXIT button")?;
                    vm.click(Some(exit_pt));
                    stats.karte_point = Some(plan.karte_checks.len() as i32);
                    continue;
                }
            } else if fg_frame_name == Some(ch10_212_frame.as_slice()) {
                let want_yes = if plan.ch10_212_all_correct {
                    CH10_212_CORRECT[ch10_212_q_idx.min(14)]
                } else {
                    // Deliberately pick the wrong answer on Q1 so `$バット = 1`!
                    !CH10_212_CORRECT[ch10_212_q_idx.min(14)]
                };
                ch10_212_q_idx += 1;
                let choice_key = if want_yes { &choice1_key } else { &choice2_key };
                let pt = find_opaque_choice_point(vm, choice_key)
                    .context("missing Yes/No choice in ch10_212")?;
                vm.click(Some(pt));
                continue;
            } else if fg_frame_name == Some(ch01_003_frame.as_slice()) {
                let want_yes = plan.ch01_yes_no_seq[ch01_003_q_idx.min(2)];
                ch01_003_q_idx += 1;
                let choice_key = if want_yes { &choice1_key } else { &choice2_key };
                if let Some(pt) = find_opaque_choice_point(vm, choice_key) {
                    vm.click(Some(pt));
                    continue;
                }
            } else if fg_frame_name == Some(ch06_127_frame.as_slice()) {
                // Survival puzzle in ch06_127 (`$６章選択肢` state machine -> 1 = survive, 0 = instant Bad End):
                // - Path A: initial -> YES(2) -> NO(3) -> YES(4) -> NO(5) -> YES(1)
                // - Path B: initial -> NO(6) -> YES(7) -> NO(4) -> NO(5) -> YES(1)
                let state = var_as_i32_keyed(vm, &ch06_choice_key).unwrap_or(0);
                if plan.verify_trigger_and_bad_end_forks
                    && state == 0
                    && !stats.ch06_bad_end_verified
                {
                    let snap = Snapshot::capture(vm, None)
                        .context("Snapshot::capture at ch06_127 survival choice failed")?;
                    verify_ch06_127_bad_end_fork(vfs, &snap, gpu)?;
                    stats.ch06_bad_end_verified = true;
                }
                let want_yes = match state {
                    0 => !plan.ch06_alt_path,
                    2 => false, // -> 3
                    3 => true,  // -> 4
                    4 => false, // -> 5
                    5 => true,  // -> 1 (survive!)
                    6 => true,  // -> 7
                    7 => false, // -> 4
                    8 => true,  // -> 4
                    _ => true,
                };
                let choice_key = if want_yes { &choice1_key } else { &choice2_key };
                if let Some(pt) = find_opaque_choice_point(vm, choice_key) {
                    vm.click(Some(pt));
                    continue;
                }
            } else if let Some(pt) = find_opaque_choice_point(vm, &choice1_key) {
                // Only click if foreground is actually blocked on a non-trigger choice (no deadline).
                if vm.next_deadline().is_none() {
                    vm.click(Some(pt));
                    continue;
                }
            }
        }

        if vm.waiting_for_text_input() {
            vm.key_pressed();
            continue;
        }

        if let Some(d) = vm.next_deadline() {
            let target = d.max(vm.guest_time_ms().saturating_add(1));
            vm.advance_to(target)?;
        } else {
            // Unbounded WaitKey (e.g. ched_222 WaitKey(), TitleCongratulations WaitKey(), etc.)
            vm.key_pressed();
            vm.advance_to(vm.guest_time_ms().saturating_add(16))?;
        }
    }

    bail!(
        "pass {} exceeded iteration budget at {}",
        plan.name,
        current_position_string(vm)
    )
}

fn to_fullwidth(n: usize) -> String {
    n.to_string()
        .chars()
        .map(|c| char::from_u32('０' as u32 + (c as u32 - '0' as u32)).unwrap())
        .collect()
}

#[test]
#[ignore = "requires the analyzed game installation (full 10-chapter / 3-ending route matrix)"]
fn installed_full_game_route_matrix() -> Result<()> {
    let root = game_dir();
    let vfs = Vfs::mount(&root)?;
    let ctx = ScriptContext::load(&vfs, b"nss/boot.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    let mut gpu = Vulkan::new().ok();

    // Skip logos on initial boot to go straight to TitleSelect (logo boot is verified in installed.rs/title.rs).
    vm.variables.set(b"$Logo", Value::Number(1.0))?;
    run_until_title_select(&mut vm)?;

    // Route B flags:
    //   Neutral (0): triggers 1, 3, 17, 28, 36, 44 (6 flags)
    //   Negative (1): triggers 13, 18, 24, 30, 34, 37 (6 flags)
    //   Positive (2): triggers 8, 9, 12, 20, 25, 43 (6 flags)
    // Pass 1 (Route AA): Positive (2) on ALL 44 triggers.
    // Pass 2 (Route B, #ClearA==1, #下着パッチ=true): Neutral (0) on {1,3,17,28,36,44}, Negative (1) on all other 38 triggers -> 12/18 >= 10 -> Route B!
    // Pass 3 (Route A Normal): Negative (1) on {1,3,17,28,36,44}, Neutral (0) on all other 38 triggers -> 0/18 < 10 -> Route A Normal!
    let neutral_b_set: BTreeSet<usize> = [1, 3, 17, 28, 36, 44].into_iter().collect();

    let mut pass1_triggers = [2u8; 45];
    pass1_triggers[0] = 0;

    let mut pass2_triggers = [1u8; 45];
    pass2_triggers[0] = 0;
    for &t in &neutral_b_set {
        pass2_triggers[t] = 0;
    }

    let mut pass3_triggers = [0u8; 45];
    pass3_triggers[0] = 0;
    for &t in &neutral_b_set {
        pass3_triggers[t] = 1;
    }

    let plans = [
        RoutePlan {
            name: "Pass1_RouteAA",
            underwear_patch: false,
            trigger_choice: pass1_triggers,
            ch01_yes_no_seq: [true, true, true],
            karte_checks: vec![1, 3, 5, 10, 15],
            ch06_alt_path: false,
            ch10_212_all_correct: true,
            verify_snapshots_and_gpu: true,
            verify_trigger_and_bad_end_forks: true,
        },
        RoutePlan {
            name: "Pass2_RouteB_Underwear",
            underwear_patch: true,
            trigger_choice: pass2_triggers,
            ch01_yes_no_seq: [false, false, false],
            karte_checks: vec![2, 4, 6, 18],
            ch06_alt_path: true,
            ch10_212_all_correct: false,
            verify_snapshots_and_gpu: true,
            verify_trigger_and_bad_end_forks: false,
        },
        RoutePlan {
            name: "Pass3_RouteA_Normal",
            underwear_patch: false,
            trigger_choice: pass3_triggers,
            ch01_yes_no_seq: [true, false, true],
            karte_checks: vec![1, 2],
            ch06_alt_path: false,
            ch10_212_all_correct: false,
            verify_snapshots_and_gpu: false,
            verify_trigger_and_bad_end_forks: false,
        },
    ];

    let mut all_chapters = BTreeSet::<String>::new();
    let mut all_helpers = BTreeSet::<String>::new();
    let mut trigger_matrix: BTreeMap<usize, BTreeSet<i32>> = BTreeMap::new();

    for (idx, plan) in plans.iter().enumerate() {
        let stats = run_full_pass(&vfs, &mut vm, &mut gpu, plan)?;
        eprintln!(
            "{}: {} chapters, {} steps, {} snapshots, {} gpu checks ({} cube), ex_npa={}, karte={:?}",
            plan.name,
            stats.chapters_entered.len(),
            stats.steps,
            stats.snapshot_roundtrips,
            stats.gpu_parity_checks,
            stats.cube_gpu_checks,
            stats.ex_npa_textures_loaded,
            stats.karte_point
        );
        if idx == 0 {
            assert!(
                stats
                    .chapters_entered
                    .contains("215_ＡＡルートグッドエンド"),
                "Pass 1 (Route AA) must execute ch10_215"
            );
            assert_eq!(
                stats.ch10_212_bat.unwrap_or(0),
                0,
                "Pass 1 (all 15 correct in ch10_212) must leave $バット == 0"
            );
            assert!(
                stats.trigger_snapshot_fork_verified,
                "Pass 1 must verify mid-Delusion Trigger Snapshot + Neutral fork"
            );
            assert!(
                stats.ch06_bad_end_verified,
                "Pass 1 must verify ch06_127 instant Bad End fork"
            );
            assert_eq!(
                stats.ex_npa_textures_loaded, 0,
                "Pass 1 (#下着パッチ=false) must not load ex.npa textures"
            );
        } else if idx == 1 {
            assert!(
                stats.ex_npa_textures_loaded >= 50,
                "Pass 2 (#下着パッチ=true) must load ex.npa underwear-patch textures (got {})",
                stats.ex_npa_textures_loaded
            );
        } else if idx == 2 {
            assert_eq!(
                stats.ch10_212_bat,
                Some(1),
                "Pass 3 (wrong answer in ch10_212) must set $バット == 1"
            );
            assert_eq!(
                stats.ex_npa_textures_loaded, 0,
                "Pass 3 (#下着パッチ=false) must not load ex.npa textures"
            );
            assert!(
                stats.chapters_entered.contains("ch10_214_Ａ鈍色の空の下")
                    && !stats
                        .chapters_entered
                        .contains("215_ＡＡルートグッドエンド"),
                "Pass 3 (Route A Normal) must end at ch10_214 without entering ch10_215"
            );
        }
        all_chapters.extend(stats.chapters_entered);
        all_helpers.extend(stats.helpers_called);
        for (t, v) in stats.trigger_outcomes {
            trigger_matrix.entry(t).or_default().insert(v);
        }
        assert!(
            stats.karte_visited,
            "{} did not visit SetKarte()",
            plan.name
        );
        assert_eq!(
            var_as_i32(&vm, "#KartePoint"),
            stats.karte_point,
            "{}: #KartePoint mismatch",
            plan.name
        );
        if plan.verify_snapshots_and_gpu {
            assert!(
                stats.snapshot_roundtrips >= 10,
                "{}: expected >= 10 mid-chapter snapshot round-trips, got {}",
                plan.name,
                stats.snapshot_roundtrips
            );
            if gpu.is_some() {
                assert!(
                    stats.gpu_parity_checks >= 10,
                    "{}: expected >= 10 CPU==Vulkan parity spot-checks, got {}",
                    plan.name,
                    stats.gpu_parity_checks
                );
                assert!(
                    stats.cube_gpu_checks >= 1,
                    "{}: expected >= 1 3D Cube CPU==Vulkan parity check",
                    plan.name
                );
            }
        }
    }

    // Verify all 3 endings & clear flags!
    assert_eq!(var_as_i32(&vm, "#ClearG"), Some(1), "#ClearG must be 1");
    assert_eq!(var_as_i32(&vm, "#ClearA"), Some(1), "#ClearA must be 1");
    assert_eq!(var_as_i32(&vm, "#ClearB"), Some(1), "#ClearB must be 1");
    assert_eq!(
        var_as_i32(&vm, "#ClearS01"),
        Some(1),
        "#ClearS01 (Route AA) must be 1"
    );
    assert_eq!(
        var_as_i32(&vm, "#ClearS02"),
        Some(1),
        "#ClearS02 (Route B) must be 1"
    );
    assert_eq!(
        var_as_i32(&vm, "#ClearS03"),
        Some(1),
        "#ClearS03 (Route A) must be 1"
    );

    // Verify all 3 route endings were actually executed!
    assert!(all_chapters.contains("ch10_214_Ａ鈍色の空の下"));
    assert!(
        all_chapters.contains("215_ＡＡルートグッドエンド")
            || all_chapters.contains("ch10_215_ＡＡルートグッドエンド"),
        "Route AA Good/True End ch10_215 must execute"
    );
    for ch_b in [
        "ch10_216_Ｂインターミッション５２ｂ",
        "ch10_217_Ｂ諏訪の本質",
        "ch10_218_Ｂインターミッション５３ｂ",
        "ch10_219_Ｂ決着",
        "ch10_220_Ｂ幸せな夢",
        "ch10_221_Ｂインターミッション５４ｂ",
        "ched_222_エンドクレジット",
    ] {
        assert!(
            all_chapters.contains(ch_b),
            "Route B script {ch_b} did not execute"
        );
    }

    // Verify all 5 helper files were exercised!
    for helper in [
        "function_select.nss",
        "function_karte.nss",
        "function_chat.nss",
        "function_board.nss",
        "function_mmo.nss",
    ] {
        assert!(
            all_helpers.contains(helper),
            "helper {helper} was not exercised"
        );
    }

    // Verify all 44 Delusion Triggers saw all 3 outcomes (0, 1, 2)!
    for t in 1..=44 {
        let seen = trigger_matrix.get(&t).cloned().unwrap_or_default();
        assert_eq!(
            seen,
            [0, 1, 2].into_iter().collect(),
            "Delusion Trigger #{t} only saw outcomes {seen:?}"
        );
    }

    // Verify every single one of the 222 main story/ending chapter scripts executed!
    assert_eq!(
        all_chapters.len(),
        222,
        "expected all 222 main story/ending chapter scripts across 3 passes, got {}",
        all_chapters.len()
    );

    // Verify post-clear Extra menus (extra_menu, extra_gallery, extra_sound, extra_tips) + #KartePoint.
    verify_extra_menus(&mut vm, &mut gpu, 2)?;

    // Verify TitleCongratulations cleared-title flow (`ev999_01_1_おめでとう.jpg`, `#ClearAll = 1`).
    verify_title_congratulations(&vfs, &mut vm, &mut gpu)?;

    eprintln!(
        "Full-game route matrix OK: {}/222 unique story scripts + Extra menus + TitleCongratulations!",
        all_chapters.len()
    );
    Ok(())
}

fn wait_until_choice_in_file(vm: &mut Vm, file_substr: &str) -> Result<()> {
    for _ in 0..400_000 {
        while vm.step()?.is_some() {}
        if vm.waiting_for_choice() {
            if let Some((f, _)) = vm.position() {
                if display_bytes(&vm.file(f).path).contains(file_substr) {
                    return Ok(());
                }
            }
        }
        if vm.waiting_for_movie() || vm.waiting_for_text_input() {
            vm.confirm();
            continue;
        }
        if let Some(d) = vm.next_deadline() {
            vm.advance_to(d.max(vm.guest_time_ms().saturating_add(1)))?;
        } else {
            vm.key_pressed();
            vm.advance_to(vm.guest_time_ms().saturating_add(16))?;
        }
    }
    bail!(
        "did not reach Wait::Choice in {file_substr} (at {})",
        current_position_string(vm)
    )
}

fn verify_extra_menus(
    vm: &mut Vm,
    gpu: &mut Option<Vulkan>,
    expected_karte_point: i32,
) -> Result<()> {
    // 1. Click post-clear Extra button (`タイトル特別`) on TitleSelect -> `extra_menu.nss`.
    let extra_pt = find_opaque_choice_point(vm, &encode_cp932("タイトル特別"))
        .context("post-clear Extra button (タイトル特別) must be unlocked on TitleSelect")?;
    vm.click(Some(extra_pt));
    wait_until_choice_in_file(vm, "extra_menu")?;
    verify_snapshot_roundtrip(vm, "Extra::extra_menu")?;
    if let Some(g) = gpu.as_mut() {
        verify_gpu_parity(vm, g, "Extra::extra_menu")?;
    }

    // 2. Enter CG Gallery (`extra_gallery.nss`), switch page + Data B, verify Snapshot/GPU, exit.
    let cg_pt = find_opaque_choice_point(vm, b"ext_CG").context("missing ext_CG")?;
    vm.click(Some(cg_pt));
    wait_until_choice_in_file(vm, "extra_gallery")?;
    if let Some(next_pt) = find_opaque_choice_point(vm, b"NEXT") {
        vm.click(Some(next_pt));
        wait_until_choice_in_file(vm, "extra_gallery")?;
    }
    if let Some(data_b_pt) = find_opaque_choice_point(vm, b"DATA_B") {
        vm.click(Some(data_b_pt));
        wait_until_choice_in_file(vm, "extra_gallery")?;
    }
    verify_snapshot_roundtrip(vm, "Extra::extra_gallery")?;
    if let Some(g) = gpu.as_mut() {
        verify_gpu_parity(vm, g, "Extra::extra_gallery")?;
    }
    let cg_exit = find_opaque_choice_point(vm, b"EXIT").context("missing gallery EXIT")?;
    vm.click(Some(cg_exit));
    wait_until_choice_in_file(vm, "extra_menu")?;

    // 3. Enter Sound Library (`extra_sound.nss`), press PLAY + NEXT, verify Snapshot/GPU, exit.
    let sl_pt =
        find_opaque_choice_point(vm, b"ext_SOUNDLIBRARY").context("missing ext_SOUNDLIBRARY")?;
    vm.click(Some(sl_pt));
    wait_until_choice_in_file(vm, "extra_sound")?;
    if let Some(play_pt) = find_opaque_choice_point(vm, b"PLAY") {
        vm.click(Some(play_pt));
        wait_until_choice_in_file(vm, "extra_sound")?;
    }
    if let Some(next_pt) = find_opaque_choice_point(vm, b"NEXT") {
        vm.click(Some(next_pt));
        wait_until_choice_in_file(vm, "extra_sound")?;
    }
    verify_snapshot_roundtrip(vm, "Extra::extra_sound")?;
    if let Some(g) = gpu.as_mut() {
        verify_gpu_parity(vm, g, "Extra::extra_sound")?;
    }
    let sl_exit = find_opaque_choice_point(vm, b"EXIT").context("missing sound EXIT")?;
    vm.click(Some(sl_exit));
    wait_until_choice_in_file(vm, "extra_menu")?;

    // 4. Enter TIPS (`extra_tips.nss`), check `#KartePoint`, scroll to post-clear TIPS #97
    //    (`@tps_ITEM97`), verify `$KarteResult` rendering + Snapshot/GPU, then exit.
    let tips_pt = find_opaque_choice_point(vm, b"ext_TIPS").context("missing ext_TIPS")?;
    vm.click(Some(tips_pt));
    wait_until_choice_in_file(vm, "extra_tips")?;
    assert_eq!(
        var_as_i32(vm, "#KartePoint"),
        Some(expected_karte_point),
        "extra_tips must preserve #KartePoint"
    );
    // Scroll `tps_TITLE_BAR` to the bottom so post-clear Karte Result TIPS #97 is inside `WND_title`.
    vm.page_key(ScrollbarStep::End)?;
    wait_until_choice_in_file(vm, "extra_tips")?;
    for _ in 0..80 {
        let Some(raw_y) = choice_raw_y(vm, b"tps_ITEM97") else {
            break;
        };
        if (55..=460).contains(&raw_y) {
            break;
        }
        if raw_y > 460 {
            let _ = vm.mouse_wheel(-1);
        } else {
            let _ = vm.mouse_wheel(1);
        }
        wait_until_choice_in_file(vm, "extra_tips")?;
    }
    let item97_pt = find_opaque_choice_point(vm, b"tps_ITEM97")
        .context("post-clear Karte Result TIPS #97 (tps_ITEM97) must be unlocked in extra_tips")?;
    vm.click(Some(item97_pt));
    wait_until_choice_in_file(vm, "extra_tips")?;
    assert_eq!(
        var_as_i32(vm, "$KarteResult"),
        Some(expected_karte_point * 4),
        "selecting TIPS #97 must compute $KarteResult == #KartePoint * 4"
    );
    verify_snapshot_roundtrip(vm, "Extra::extra_tips_karte97")?;
    if let Some(g) = gpu.as_mut() {
        verify_gpu_parity(vm, g, "Extra::extra_tips_karte97")?;
    }
    let tips_exit = find_opaque_choice_point(vm, b"tps_EXIT").context("missing tps_EXIT")?;
    vm.click(Some(tips_exit));
    wait_until_choice_in_file(vm, "extra_menu")?;

    // 5. Exit `extra_menu.nss` back to `boot.nss` (`TitleSelect`).
    let menu_exit = find_opaque_choice_point(vm, b"ext_EXIT").context("missing ext_EXIT")?;
    vm.click(Some(menu_exit));
    run_until_title_select(vm)?;
    Ok(())
}

fn verify_title_congratulations(
    vfs: &Arc<Vfs>,
    vm: &mut Vm,
    gpu: &mut Option<Vulkan>,
) -> Result<()> {
    // Parse every `#ev*`/`#bg*` flag checked in `boot.nss` `TitleCongratulations()`.
    let boot_bytes = vfs.resolve(b"nss/boot.nss")?.read_all()?;
    let (boot_text, _, _) = encoding_rs::SHIFT_JIS.decode(&boot_bytes);
    let mut required_flags = BTreeSet::<String>::new();
    let mut in_congrats = false;
    for line in boot_text.lines() {
        if line.contains("function TitleCongratulations()") {
            in_congrats = true;
            continue;
        }
        if in_congrats && line.contains("function ") {
            break;
        }
        if !in_congrats {
            continue;
        }
        let mut rest = line;
        while let Some(pos) = rest.find('#') {
            rest = &rest[pos..];
            let end = rest
                .find(['=', ' ', ')', '&', ';', '\r', '\n'])
                .unwrap_or(rest.len());
            let tok = &rest[..end];
            if tok.starts_with("#ev") || tok.starts_with("#bg") {
                required_flags.insert(tok.to_string());
            }
            rest = &rest[end.max(1)..];
        }
    }
    let missing_flags: Vec<String> = required_flags
        .iter()
        .filter(|fl| var_as_i32(vm, fl) != Some(1))
        .cloned()
        .collect();
    let unlocked_organic = required_flags.len() - missing_flags.len();
    eprintln!(
        "TitleCongratulations organic CG progress: {unlocked_organic}/{} flags unlocked (#ClearAll={:?}, missing={:?})",
        required_flags.len(),
        var_as_i32(vm, "#ClearAll"),
        missing_flags
    );
    // In the analyzed Russian-translated installation, 2 of 172 gallery CGs (`ev039_01_3_あやせ白下着_a.jpg`
    // and `ev039_02_3_あやせ白下着_a.jpg`) were re-saved with Exif `APP1` (`FF D8 FF E1`) headers instead of
    // JFIF `APP0` (`FF D8 FF E0 00 10 JFIF\0`), which native `ChäoS; HEAd.exe` (`0x454230`) rejects too.
    assert!(
        unlocked_organic >= 170,
        "expected >= 170/172 organically unlocked TitleCongratulations CGs, got {unlocked_organic} (missing={missing_flags:?})"
    );

    if var_as_i32(vm, "#ClearAll") == Some(1) {
        return Ok(());
    }

    // Complete any remaining rare-branch CG flags and re-enter boot.nss with `$ClearL = 1`
    // so `TitleCongratulations()` executes end-to-end (`ev999_01_1_おめでとう.jpg`, `#ClearAll = 1`).
    let ctx = ScriptContext::load(vfs, b"nss/boot.nss", b"main")?;
    let mut congrats_vm = Vm::with_host(
        &ctx,
        Arc::clone(vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    congrats_vm.variables.set(b"$Logo", Value::Number(1.0))?;
    congrats_vm.variables.set(b"$ClearL", Value::Number(1.0))?;
    congrats_vm.variables.set(b"#ClearG", Value::Number(1.0))?;
    congrats_vm.variables.set(b"#ClearA", Value::Number(1.0))?;
    congrats_vm.variables.set(b"#ClearB", Value::Number(1.0))?;
    for fl in &required_flags {
        congrats_vm
            .variables
            .set(&encode_cp932(fl), Value::Number(1.0))?;
    }
    let title_select_frame = encode_cp932("TitleSelect");
    let congrats_tex = encode_cp932("おめでとう");
    let mut saw_congrats_cg = false;
    for _ in 0..400_000 {
        while congrats_vm.step()?.is_some() {}
        if !saw_congrats_cg
            && congrats_vm
                .active_scene()
                .is_some_and(|s| s.textures().iter().any(|t| t.name == congrats_tex))
        {
            saw_congrats_cg = true;
            verify_snapshot_roundtrip(&mut congrats_vm, "TitleCongratulations")?;
            if let Some(g) = gpu.as_mut() {
                verify_gpu_parity(&congrats_vm, g, "TitleCongratulations")?;
            }
        }
        if congrats_vm.waiting_for_choice() {
            if let Some((f, _)) = congrats_vm.position() {
                if congrats_vm.frame(f).name == title_select_frame {
                    break;
                }
            }
        }
        if let Some(d) = congrats_vm.next_deadline() {
            congrats_vm.advance_to(d.max(congrats_vm.guest_time_ms().saturating_add(1)))?;
        } else {
            congrats_vm.key_pressed();
            congrats_vm.advance_to(congrats_vm.guest_time_ms().saturating_add(16))?;
        }
    }
    assert!(saw_congrats_cg, "TitleCongratulations CG did not display");
    assert_eq!(
        var_as_i32(&congrats_vm, "#ClearAll"),
        Some(1),
        "TitleCongratulations must set #ClearAll = 1"
    );
    assert_eq!(
        var_as_i32(&congrats_vm, "$ClearL"),
        Some(0),
        "TitleCongratulations must clear $ClearL = 0"
    );
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation (6 ch00_000_* trial scripts)"]
fn installed_trial_demo_scripts() -> Result<()> {
    let root = game_dir();
    let tmp = tempfile::tempdir()?;
    // Mirror top-level game assets into tmp (symlinking read-only data) + real `nss/` dir with symlinks
    // so we can place an isolated driver script without modifying the game directory.
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "nss" || name == "nss_emulator" || name == ".wineprefix" {
            continue;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(entry.path(), tmp.path().join(&name))?;
    }
    let tmp_nss = tmp.path().join("nss");
    fs::create_dir(&tmp_nss)?;
    for entry in fs::read_dir(root.join("nss"))? {
        let entry = entry?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(entry.path(), tmp_nss.join(entry.file_name()))?;
    }

    let driver_src = concat!(
        "#include \"nss/function.nss\"\r\n",
        "#include \"nss/function_stand.nss\"\r\n",
        "#include \"nss/function_select.nss\"\r\n",
        "#include \"nss/function_chat.nss\"\r\n",
        "#include \"nss/function_mmo.nss\"\r\n",
        "#include \"nss/ch00_000_tg体験版.nss\"\r\n",
        "#include \"nss/ch00_000_体験版①.nss\"\r\n",
        "#include \"nss/ch00_000_体験版②.nss\"\r\n",
        "#include \"nss/ch00_000_体験版③.nss\"\r\n",
        "#include \"nss/ch00_000_体験版④.nss\"\r\n",
        "#include \"nss/ch00_000_体験版⑤.nss\"\r\n",
        "chapter main {\r\n",
        "    $GameStart = 1;\r\n",
        "    ch00_000_TG体験版();\r\n",
        "    ch00_000_体験版①();\r\n",
        "    ch00_000_体験版②();\r\n",
        "    ch00_000_体験版③();\r\n",
        "    ch00_000_体験版④();\r\n",
        "    ch00_000_体験版⑤();\r\n",
        "}\r\n",
    );
    fs::write(
        tmp_nss.join("_qual_trial_driver.nss"),
        encode_cp932(driver_src),
    )?;

    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"nss/_qual_trial_driver.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    let mut entered = BTreeSet::<String>::new();
    for _ in 0..1_000_000usize {
        if !vm.waiting_for_choice() && !vm.waiting_for_movie() {
            vm.set_skip(true);
        }
        for _ in 0..200_000 {
            let Some(step) = vm.step()? else { break };
            let name = display_bytes(&vm.frame(step.frame).name).into_owned();
            if name.starts_with("ch00_000_") {
                entered.insert(name);
            }
        }
        if vm.position().is_none() {
            break;
        }
        if vm.waiting_for_movie() {
            if let Some(d) = vm.next_deadline() {
                vm.advance_to(d.max(vm.guest_time_ms().saturating_add(1)))?;
            }
            vm.confirm();
            continue;
        }
        if vm.waiting_for_text_input() {
            vm.key_pressed();
            continue;
        }
        if let Some(d) = vm.next_deadline() {
            vm.advance_to(d.max(vm.guest_time_ms().saturating_add(1)))?;
        } else {
            vm.key_pressed();
            vm.advance_to(vm.guest_time_ms().saturating_add(16))?;
        }
    }
    assert!(
        vm.position().is_none(),
        "trial demo driver did not complete (stuck at {})",
        current_position_string(&vm)
    );
    for expected in [
        "ch00_000_TG体験版",
        "ch00_000_体験版①",
        "ch00_000_体験版②",
        "ch00_000_体験版③",
        "ch00_000_体験版④",
        "ch00_000_体験版⑤",
    ] {
        assert!(
            entered.contains(expected),
            "trial demo script {expected} did not execute (entered={entered:?})"
        );
    }
    eprintln!(
        "Trial demo scripts OK: {}/6 executed cleanly",
        entered.len()
    );
    Ok(())
}
