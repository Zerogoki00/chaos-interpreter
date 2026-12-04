use anyhow::{bail, Context, Result};
use chaos_interpreter::backlog::MAX_BACKLOG_CODE_UNITS;
use chaos_interpreter::host::HeadlessHost;
use chaos_interpreter::movie::{MovieAudioDecoder, MovieDecoder};
use chaos_interpreter::render::{compose_cpu, Surface, Vulkan, FRAME_BYTES, FRAME_CLEAR};
use chaos_interpreter::save::Snapshot;
use chaos_interpreter::scene::{Scene, SceneScope, ScrollbarStep};
use chaos_interpreter::script::vm::{Action, Value, Vm, VmMemoryStats};
use chaos_interpreter::script::{FrameId, ScriptContext};
use chaos_interpreter::sound::{
    AudioBackend, Category, Playback, SoftwareAudio, SoundId, SoundSource,
};
use chaos_interpreter::vfs::{display_bytes, guest_bytes, Vfs};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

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
        if name == "nss"
            || name == "nss_emulator"
            || name == "chaos-interpreter"
            || name == ".wineprefix"
        {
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

/// Read current Linux process Resident Set Size (VmRSS) in KiB from `/proc/self/status`.
fn current_rss_kib() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib);
        }
    }
    None
}

#[derive(Default)]
struct LatencyStats {
    samples_ns: Vec<u64>,
}

impl LatencyStats {
    fn record_ns(&mut self, ns: u64) {
        self.samples_ns.push(ns);
    }

    fn summary(&self) -> (usize, f64, f64, f64, f64, f64) {
        if self.samples_ns.is_empty() {
            return (0, 0.0, 0.0, 0.0, 0.0, 0.0);
        }
        let mut sorted = self.samples_ns.clone();
        sorted.sort_unstable();
        let n = sorted.len();
        let sum: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
        let mean = (sum as f64) / (n as f64);
        let pct = |p: f64| -> f64 {
            let idx = (((n - 1) as f64) * p).round() as usize;
            sorted[idx.min(n - 1)] as f64
        };
        (
            n,
            mean,
            pct(0.50),
            pct(0.95),
            pct(0.99),
            sorted[n - 1] as f64,
        )
    }

    fn format_us(&self) -> String {
        let (n, mean, p50, p95, p99, max) = self.summary();
        format!(
            "n={n}, mean={:.1}us, p50={:.1}us, p95={:.1}us, p99={:.1}us, max={:.1}us",
            mean / 1_000.0,
            p50 / 1_000.0,
            p95 / 1_000.0,
            p99 / 1_000.0,
            max / 1_000.0
        )
    }
}

#[derive(Default)]
struct BucketProfile {
    steps: u64,
    total_step_ns: u64,
    pure_vm_steps: u64,
    pure_vm_ns: u64,
    host_cmd_steps: u64,
    host_cmd_ns: u64,
    frame_step_us: LatencyStats,
    frame_advance_us: LatencyStats,
    frame_total_us: LatencyStats,
}

impl BucketProfile {
    fn record_step(&mut self, action: &Action, ns: u64) {
        self.steps += 1;
        self.total_step_ns += ns;
        let is_pure = matches!(
            action,
            Action::Assign(..)
                | Action::Branch(_)
                | Action::Call(_)
                | Action::CallScene(_)
                | Action::CallCut(_)
                | Action::ShiftScene(_)
                | Action::ShiftCut(_)
                | Action::Return
                | Action::Skip
                | Action::Select
                | Action::SelectedCase(_)
        );
        if is_pure {
            self.pure_vm_steps += 1;
            self.pure_vm_ns += ns;
        } else {
            self.host_cmd_steps += 1;
            self.host_cmd_ns += ns;
        }
    }
}

fn classify_bucket(file_path: &str, is_overlay: bool) -> &'static str {
    if is_overlay {
        return "overlay";
    }
    if file_path.ends_with("function_chat.nss") {
        "function_chat"
    } else if file_path.ends_with("function_board.nss") {
        "function_board"
    } else if file_path.ends_with("function_select.nss") {
        "function_select"
    } else if file_path.ends_with("function_karte.nss") {
        "function_karte"
    } else if file_path.ends_with("function_mmo.nss") {
        "function_mmo"
    } else if file_path.ends_with("function_stand.nss") {
        "function_stand"
    } else {
        "gameplay"
    }
}

fn benchmark_scene_compose(
    label: &str,
    vm: &Vm,
    gpu: &mut Option<Vulkan>,
    warm_iters: usize,
) -> Result<()> {
    let scene = vm.active_scene().context("missing active scene")?;
    let mut layers_stats = LatencyStats::default();
    let mut cpu_stats = LatencyStats::default();
    let mut vk_stats = LatencyStats::default();
    let mut cpu_buf = vec![0u8; FRAME_BYTES];

    let layers0 = scene.layers();
    let layer_count = layers0.len();
    let mut cold_vk_us = 0.0f64;
    if let Some(g) = gpu.as_mut() {
        let t0 = Instant::now();
        let _ = g.compose(FRAME_CLEAR, &layers0)?;
        cold_vk_us = t0.elapsed().as_nanos() as f64 / 1_000.0;
    }

    for _ in 0..warm_iters {
        let tl = Instant::now();
        let layers = scene.layers();
        layers_stats.record_ns(tl.elapsed().as_nanos() as u64);

        let tc = Instant::now();
        compose_cpu(FRAME_CLEAR, &layers, &mut cpu_buf)?;
        cpu_stats.record_ns(tc.elapsed().as_nanos() as u64);

        if let Some(g) = gpu.as_mut() {
            let tg = Instant::now();
            let _ = g.compose(FRAME_CLEAR, &layers)?;
            vk_stats.record_ns(tg.elapsed().as_nanos() as u64);
        }
    }

    let (_, _, layers_p50_ns, _, _, _) = layers_stats.summary();
    let layers_p50_us = layers_p50_ns / 1_000.0;
    assert!(
        layers_p50_us < 2_000.0,
        "[compose:{label}] Scene::layers p50 regressed to {layers_p50_us:.1}us"
    );
    let vk_line = if let Some(g) = gpu.as_ref() {
        let (_, _, vk_p50_ns, _, _, _) = vk_stats.summary();
        let vk_p50_us = vk_p50_ns / 1_000.0;
        let dev_lower = g.device_name().to_ascii_lowercase();
        let is_sw_vk = dev_lower.contains("llvmpipe") || dev_lower.contains("swiftshader");
        let budget_us = if is_sw_vk { 100_000.0 } else { 16_667.0 };
        assert!(
            vk_p50_us < budget_us,
            "[compose:{label}] Vulkan warm compose p50 {vk_p50_us:.1}us exceeded {budget_us:.0}us budget on {}",
            g.device_name()
        );
        let us = g.upload_stats();
        format!(
            "vk_cold={cold_vk_us:.1}us | vk_warm({}) | pool={}/{}B (res={}, up={}, ev={}, eph={}) | cube_faces={}",
            vk_stats.format_us(),
            us.resident_bytes,
            g.surface_pool_capacity_bytes(),
            us.resident_surfaces,
            us.surface_uploads,
            us.surface_evictions,
            us.ephemeral_uploads,
            g.cube_cached_faces()
        )
    } else {
        "vk=unavailable".to_string()
    };
    eprintln!(
        "[compose:{label}] layers={layer_count} | Scene::layers({}) | cpu({}) | {vk_line}",
        layers_stats.format_us(),
        cpu_stats.format_us()
    );
    Ok(())
}

fn log_mem_stats(tag: &str, stats: &VmMemoryStats, gpu: Option<&Vulkan>) {
    let rss = current_rss_kib().unwrap_or(0);
    let gpu_info = gpu
        .map(|g| {
            let u = g.upload_stats();
            format!(
                "vk_pool={:.1}MiB(res={},ev={},cap={:.1}MiB) cube_faces={}",
                u.resident_bytes as f64 / (1024.0 * 1024.0),
                u.resident_surfaces,
                u.surface_evictions,
                g.surface_pool_capacity_bytes() as f64 / (1024.0 * 1024.0),
                g.cube_cached_faces()
            )
        })
        .unwrap_or_else(|| "vk=none".to_string());
    eprintln!(
        "[mem:{tag}] rss={rss}KiB | slots={} (uniq={}, {:.1}KiB, roots={}, extra={}) | procs={}/{} locals={} | scene(obj={},tex={},mov={},snd={},txt={},mgr={},tr={},lnk={}) | audio_tracks={} | fonts(glyphs={}, {:.1}KiB, h/m={}/{}, ev={}, faces={}/{}) | read_text({} files, {:.1}KiB) | backlog(units={}, entries={}, rows={}) | {gpu_info}",
        stats.script_slots,
        stats.unique_script_files,
        stats.unique_script_bytes as f64 / 1024.0,
        stats.cached_roots,
        stats.extra_slot_chapters,
        stats.active_gameplay_processes,
        stats.gameplay_processes,
        stats.gameplay_locals,
        stats.gameplay_scene.objects,
        stats.gameplay_scene.textures,
        stats.gameplay_scene.movies,
        stats.gameplay_scene.sounds,
        stats.gameplay_scene.texts,
        stats.gameplay_scene.managers,
        stats.gameplay_scene.transitions,
        stats.gameplay_scene.links,
        stats.audio_tracks,
        stats.font_cache.cached_glyphs,
        stats.font_cache.cached_bytes as f64 / 1024.0,
        stats.font_cache.hits,
        stats.font_cache.misses,
        stats.font_cache.evictions,
        stats.font_cache.loaded_faces,
        stats.font_cache.face_aliases,
        stats.read_text_files,
        stats.read_text_bytes as f64 / 1024.0,
        stats.backlog_code_units,
        stats.backlog_entries,
        stats.backlog_rows,
    );
}

#[test]
#[ignore = "requires the analyzed game installation (Phase 6B profiling & memory soak)"]
fn installed_phase6b_profiling_and_memory_soak() -> Result<()> {
    let root = game_dir();
    let vfs = Vfs::mount(&root)?;
    let boot_ctx = ScriptContext::boot(&vfs)?;
    let mut gpu = Vulkan::new().ok();
    if let Some(g) = gpu.as_ref() {
        eprintln!(
            "Phase 6B Profiling GPU: {} (graphics_cube={})",
            g.device_name(),
            g.has_graphics_cube_pass()
        );
    } else {
        eprintln!("Phase 6B Profiling GPU: unavailable (CPU-only)");
    }

    // =========================================================================
    // PART 1 & 2: VM Per-Frame Step Profiling + CPU/Vulkan Compose Benchmarks
    // =========================================================================
    let mut vm = Vm::with_host(
        &boot_ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    vm.variables
        .set(b"$SYSTEM_skip_absolute", Value::Number(1.0))?;
    let mut buckets: BTreeMap<&'static str, BucketProfile> = BTreeMap::new();

    // Advance one 16 ms simulated player frame (budget = 512 steps, matching PlayerSession::step_frame).
    let step_sim_frame = |vm: &mut Vm,
                          dt_ms: u64,
                          buckets: &mut BTreeMap<&'static str, BucketProfile>|
     -> Result<(usize, &'static str)> {
        let t_frame = Instant::now();
        let next_t = vm.guest_time_ms().saturating_add(dt_ms);
        let t_adv = Instant::now();
        vm.advance_to(next_t)?;
        let adv_ns = t_adv.elapsed().as_nanos() as u64;

        let mut frame_steps = 0usize;
        let mut frame_step_ns = 0u64;
        let mut dominant_bucket = if vm.is_overlay_active() {
            "overlay"
        } else {
            "gameplay"
        };
        for _ in 0..512 {
            let t_s = Instant::now();
            let Some(step) = vm.step()? else {
                break;
            };
            let s_ns = t_s.elapsed().as_nanos() as u64;
            let fpath = display_bytes(&vm.file(step.frame).path);
            let b = classify_bucket(&fpath, vm.is_overlay_active());
            if b != "gameplay" {
                dominant_bucket = b;
            }
            buckets
                .entry(b)
                .or_default()
                .record_step(&step.action, s_ns);
            frame_step_ns += s_ns;
            frame_steps += 1;
            if matches!(step.action, Action::Select) {
                break;
            }
        }
        let total_ns = t_frame.elapsed().as_nanos() as u64;
        let entry = buckets.entry(dominant_bucket).or_default();
        entry.frame_advance_us.record_ns(adv_ns);
        entry.frame_step_us.record_ns(frame_step_ns);
        entry.frame_total_us.record_ns(total_ns);
        Ok((frame_steps, dominant_bucket))
    };

    // 1a. Reach TitleSelect cleanly in 16 ms frames (skipping logo WaitKey with key_pressed).
    let title_select_frame = encode_cp932("TitleSelect");
    let mut reached_title = false;
    for _ in 0..8000 {
        step_sim_frame(&mut vm, 16, &mut buckets)?;
        if vm.waiting_for_choice()
            && vm
                .position()
                .is_some_and(|(f, _)| vm.frame(f).name == title_select_frame)
        {
            reached_title = true;
            break;
        }
        if vm.next_deadline().is_none() && !vm.waiting_for_choice() {
            vm.key_pressed();
        }
    }
    assert!(
        reached_title,
        "did not reach TitleSelect (at {})",
        current_position_string(&vm)
    );
    benchmark_scene_compose("title", &vm, &mut gpu, 30)?;
    log_mem_stats("after_boot_title", &vm.memory_stats(), gpu.as_ref());

    // 1b. Click Start and play through Chapter 1 (ch00_001 -> ch01_002 cube -> ch01_003 chat/select
    //     -> ch01_006 trigger -> ch01_010 mmo) and Chapter 2 (ch02_033 karte -> ch02_039 board),
    //     capturing compose benchmarks and per-chapter memory snapshots along the way!
    let start_pt = find_opaque_choice_point(&vm, &encode_cp932("タイトル開始"))
        .context("missing Start on title")?;
    vm.click(Some(start_pt));

    let set_karte_frame = encode_cp932("SetKarte");
    let choice1_key = encode_cp932("選択肢１");
    let trigger_c1_key = encode_cp932("トリガープロセス１/選択肢１");
    let trigger_name_key = encode_cp932("$妄想トリガー名");
    let chapter_name_key = encode_cp932("$ChapterName");

    let mut bench_cube_done = false;
    let mut bench_dialogue_done = false;
    let mut bench_karte_done = false;
    let mut bench_board_done = false;
    let mut karte_clicks = 0usize;
    let mut handled_triggers = BTreeSet::<usize>::new();
    let mut chapters_seen = BTreeSet::<String>::new();
    let mut ch_transition_stats: Vec<(String, VmMemoryStats)> = Vec::new();
    let mut reached_ch02_039 = false;

    for iter in 0..300_000usize {
        let fg_name = vm
            .position()
            .map(|(f, _)| display_bytes(&vm.frame(f).name).into_owned())
            .unwrap_or_default();
        let ch_name = vm
            .variables
            .get(&chapter_name_key)
            .and_then(|v| match v {
                Value::Text(t) => Some(display_bytes(t).into_owned()),
                _ => None,
            })
            .unwrap_or_default();

        if !ch_name.is_empty() && chapters_seen.insert(ch_name.clone()) {
            let st = vm.memory_stats();
            if chapters_seen.len() <= 8
                || ch_name.starts_with("ch02_")
                || ch_name.starts_with("ch03_")
            {
                log_mem_stats(&format!("ch:{ch_name}"), &st, gpu.as_ref());
            }
            ch_transition_stats.push((ch_name.clone(), st));
            if ch_name == "ch02_040_妄想トリガー８■" || ch_name.starts_with("ch03_") {
                reached_ch02_039 = true;
                break;
            }
        }

        // Capture live compose benchmarks on iconic scenes:
        if !bench_dialogue_done
            && ch_name == "ch01_005_登校"
            && vm
                .active_scene()
                .is_some_and(|s| s.textures().len() >= 3 && !s.texts().is_empty())
        {
            bench_dialogue_done = true;
            benchmark_scene_compose("dialogue_stand", &vm, &mut gpu, 30)?;
        }
        if !bench_cube_done
            && ch_name == "ch01_002_西條拓巳"
            && vm
                .active_scene()
                .is_some_and(|s| s.cubes().iter().any(|c| c.opacity > 0))
        {
            bench_cube_done = true;
            benchmark_scene_compose("cube_room_3d", &vm, &mut gpu, 30)?;
        }
        if !bench_board_done
            && ch_name == "ch02_039_予知能力"
            && vm
                .active_scene()
                .is_some_and(|s| s.textures().len() >= 2 && !s.texts().is_empty())
        {
            bench_board_done = true;
            benchmark_scene_compose("board_bbs", &vm, &mut gpu, 30)?;
        }

        // Keep skip on outside interactive choices/movies/triggers so we cruise across chapters while
        // still profiling real 16 ms frames inside helper scripts.
        let in_helper = vm.position().is_some_and(|(f, _)| {
            let p = display_bytes(&vm.file(f).path);
            p.ends_with("function_chat.nss")
                || p.ends_with("function_board.nss")
                || p.ends_with("function_karte.nss")
                || p.ends_with("function_mmo.nss")
                || p.ends_with("function_select.nss")
        });
        let trigger_active = find_opaque_choice_point(&vm, &trigger_c1_key).is_some();
        if !vm.waiting_for_choice() && !vm.waiting_for_movie() && !trigger_active {
            vm.set_skip(true);
        }

        // Use real 16 ms frames inside helpers & first 1500 iters, and deadline-stepping for long dialogue skips.
        if in_helper || iter < 1500 || fg_name == "SetKarte" {
            step_sim_frame(&mut vm, 16, &mut buckets)?;
        } else {
            let dt = vm
                .next_deadline()
                .map(|d| d.saturating_sub(vm.guest_time_ms()).clamp(1, 1000))
                .unwrap_or(16);
            step_sim_frame(&mut vm, dt, &mut buckets)?;
        }

        if vm.waiting_for_movie() {
            if let Some(d) = vm.next_deadline() {
                vm.advance_to(d.max(vm.guest_time_ms().saturating_add(1)))?;
            }
            vm.confirm();
            continue;
        }
        if trigger_active && vm.waiting_for_choice() {
            if let Some(tnum) = active_trigger_number_keyed(&vm, &trigger_name_key) {
                if handled_triggers.insert(tnum) {
                    if let Some(pt) = find_opaque_choice_point(&vm, &trigger_c1_key) {
                        vm.click(Some(pt));
                        continue;
                    }
                }
            }
        }
        if vm.waiting_for_choice() && !trigger_active && !vm.waiting_for_text_input() {
            if vm
                .position()
                .is_some_and(|(f, _)| vm.frame(f).name == set_karte_frame)
            {
                if !bench_karte_done {
                    bench_karte_done = true;
                    benchmark_scene_compose("karte_25checkbox", &vm, &mut gpu, 30)?;
                }
                if karte_clicks < 6 {
                    let idx = (karte_clicks % 5) + 1;
                    let cb = encode_cp932(&format!(
                        "カルテベース/カルテウィンドウ/カルテチョイス{idx}"
                    ));
                    if let Some(pt) = find_opaque_choice_point(&vm, &cb) {
                        vm.click(Some(pt));
                    }
                    let _ = vm.mouse_wheel(-2);
                    karte_clicks += 1;
                } else if let Some(pt) = find_opaque_choice_point(&vm, &encode_cp932("カルテEXIT"))
                {
                    vm.click(Some(pt));
                }
                continue;
            }
            if let Some(pt) = find_opaque_choice_point(&vm, &choice1_key) {
                vm.click(Some(pt));
                continue;
            }
        }
        if vm.waiting_for_text_input()
            || (!vm.waiting_for_choice() && !vm.waiting_for_movie() && vm.next_deadline().is_none())
        {
            vm.key_pressed();
        }
        if vm.position().is_none() {
            break;
        }
    }
    assert!(
        reached_ch02_039,
        "did not reach end of Chapter 2 profiling span (pos={}, last chapters={:?})",
        current_position_string(&vm),
        chapters_seen.iter().rev().take(5).collect::<Vec<_>>()
    );

    // 1c. Profile overlays (sys_menu, sys_config, sys_backlog) with real populated backlog!
    vm.set_skip(false);
    // Open sys_backlog directly via mouse wheel up (or open_overlay).
    assert!(vm.open_overlay(b"nss/sys_backlog.nss", true)?);
    for _ in 0..30 {
        step_sim_frame(&mut vm, 16, &mut buckets)?;
        if vm.waiting_for_choice() {
            break;
        }
    }
    benchmark_scene_compose("overlay_backlog", &vm, &mut gpu, 30)?;
    // Scroll backlog up and down 20 times (3-notch wheel ticks) to measure live backlog re-render + overlay step time!
    let t_bscroll = Instant::now();
    for _ in 0..10 {
        vm.mouse_wheel(3)?;
        step_sim_frame(&mut vm, 16, &mut buckets)?;
    }
    for _ in 0..10 {
        vm.mouse_wheel(-3)?;
        step_sim_frame(&mut vm, 16, &mut buckets)?;
    }
    let avg_bscroll_ms = t_bscroll.elapsed().as_secs_f64() * 1000.0 / 20.0;
    eprintln!(
        "[overlay:backlog_scroll] 20 scroll ticks (backlog_rows={}) took {:.2} ms ({:.2} ms/scroll)",
        vm.backlog.rows(),
        t_bscroll.elapsed().as_secs_f64() * 1000.0,
        avg_bscroll_ms
    );
    assert!(
        avg_bscroll_ms < 2.5,
        "backlog scroll latency regressed ({avg_bscroll_ms:.2} ms/scroll; expected < 2.5 ms after windowed row slicing)"
    );
    vm.right_click()?;
    for _ in 0..60 {
        step_sim_frame(&mut vm, 16, &mut buckets)?;
        if !vm.is_overlay_active() {
            break;
        }
    }
    assert!(!vm.is_overlay_active(), "sys_backlog overlay did not close");

    // Open sys_config overlay and step tabs/sliders!
    assert!(vm.open_overlay(b"nss/sys_config.nss", true)?);
    for _ in 0..60 {
        step_sim_frame(&mut vm, 16, &mut buckets)?;
        if vm.waiting_for_choice() {
            break;
        }
    }
    benchmark_scene_compose("overlay_config", &vm, &mut gpu, 30)?;
    vm.right_click()?;
    for _ in 0..60 {
        step_sim_frame(&mut vm, 16, &mut buckets)?;
        if !vm.is_overlay_active() {
            break;
        }
    }
    assert!(!vm.is_overlay_active(), "sys_config overlay did not close");

    eprintln!("=== VM Step & Per-Frame Profile by Bucket ===");
    for (name, b) in &buckets {
        let avg_ns = if b.steps > 0 {
            b.total_step_ns as f64 / b.steps as f64
        } else {
            0.0
        };
        let pure_ns = if b.pure_vm_steps > 0 {
            b.pure_vm_ns as f64 / b.pure_vm_steps as f64
        } else {
            0.0
        };
        let host_ns = if b.host_cmd_steps > 0 {
            b.host_cmd_ns as f64 / b.host_cmd_steps as f64
        } else {
            0.0
        };
        eprintln!(
            "  [{name:<15}] steps={:<7} avg={:.2}us/step (pure={} @ {:.2}us, host={} @ {:.2}us) | frame_step({}) | frame_adv({}) | frame_total({})",
            b.steps,
            avg_ns / 1_000.0,
            b.pure_vm_steps,
            pure_ns / 1_000.0,
            b.host_cmd_steps,
            host_ns / 1_000.0,
            b.frame_step_us.format_us(),
            b.frame_advance_us.format_us(),
            b.frame_total_us.format_us(),
        );
    }

    // Assert every required VM/helper/overlay bucket was profiled and meets frame-time budgets.
    for required in [
        "gameplay",
        "overlay",
        "function_chat",
        "function_board",
        "function_select",
        "function_karte",
        "function_mmo",
        "function_stand",
    ] {
        let b = buckets
            .get(required)
            .unwrap_or_else(|| panic!("missing profiled VM bucket {required}"));
        assert!(
            b.steps > 0 && b.pure_vm_steps > 0,
            "VM bucket {required} had no profiled steps"
        );
        let pure_mean_us = (b.pure_vm_ns as f64 / b.pure_vm_steps as f64) / 1_000.0;
        let (_, _, adv_p50_ns, _, _, _) = b.frame_advance_us.summary();
        let (_, _, total_p50_ns, _, _, _) = b.frame_total_us.summary();
        let adv_p50_us = adv_p50_ns / 1_000.0;
        let total_p50_us = total_p50_ns / 1_000.0;
        assert!(
            pure_mean_us < 100.0,
            "VM bucket {required} pure-step mean regressed to {pure_mean_us:.2}us/step"
        );
        assert!(
            adv_p50_us < 2_000.0,
            "VM bucket {required} frame advance p50 regressed to {adv_p50_us:.1}us"
        );
        assert!(
            total_p50_us < 16_667.0,
            "VM bucket {required} frame total p50 {total_p50_us:.1}us exceeded 16.67ms 60 FPS budget"
        );
    }

    // Assert memory/cache stability across all chapter transitions observed in Chapters 1-3.
    assert!(
        ch_transition_stats.len() >= 25,
        "expected >= 25 chapter transition snapshots, got {}",
        ch_transition_stats.len()
    );
    let mut max_ch1_locals = 0usize;
    let mut ch2_entry_locals = None;
    let mut max_ch2_locals = 0usize;
    let mut ch3_entry_locals = None;
    for (ch, st) in &ch_transition_stats {
        assert!(
            st.gameplay_scene.managers <= 4,
            "chapter {ch} leaked scene managers ({})",
            st.gameplay_scene.managers
        );
        assert_eq!(
            st.extra_slot_chapters, 0,
            "chapter {ch} leaked extra_slot_chapters ({})",
            st.extra_slot_chapters
        );
        assert!(
            st.gameplay_scene.objects <= 200,
            "chapter {ch} had excessive scene objects ({})",
            st.gameplay_scene.objects
        );
        assert!(
            st.audio_tracks <= 80,
            "chapter {ch} had excessive audio tracks ({})",
            st.audio_tracks
        );
        assert!(
            st.font_cache.loaded_faces <= 4,
            "chapter {ch} loaded too many font faces ({})",
            st.font_cache.loaded_faces
        );
        assert!(st.font_cache.cached_glyphs <= st.font_cache.max_glyphs);
        assert!(st.font_cache.cached_bytes <= st.font_cache.max_bytes);
        assert!(st.backlog_code_units <= MAX_BACKLOG_CODE_UNITS);
        if ch.starts_with("ch01_") {
            max_ch1_locals = max_ch1_locals.max(st.gameplay_locals);
        } else if ch.starts_with("ch02_") {
            ch2_entry_locals.get_or_insert(st.gameplay_locals);
            max_ch2_locals = max_ch2_locals.max(st.gameplay_locals);
        } else if ch.starts_with("ch03_") {
            ch3_entry_locals.get_or_insert(st.gameplay_locals);
        }
    }
    assert!(
        max_ch1_locals >= 40 && ch2_entry_locals.is_some_and(|n| n <= 25),
        "Ch1->Ch2 transition must reclaim chapter locals (ch1_peak={max_ch1_locals}, ch2_entry={ch2_entry_locals:?})"
    );
    assert!(
        max_ch2_locals >= 50 && ch3_entry_locals.is_some_and(|n| n <= 25),
        "Ch2->Ch3 transition must reclaim chapter locals (ch2_peak={max_ch2_locals}, ch3_entry={ch3_entry_locals:?})"
    );

    // =========================================================================
    // PART 3: SoftwareAudio vs Guest-Clock Drift (Long Scenes, Loops, Movies)
    // =========================================================================
    eprintln!("=== SoftwareAudio vs Guest-Clock Drift ===");
    {
        // 3a. 10-minute (600,000 ms) 16/17 ms tick simulation on:
        //     - CH00.ogg (44.1 kHz) with custom SetLoopPoint(10_000, 35_000) -> 24+ loops
        //     - CH00.ogg with SetFrequency(1137) resampled looping
        //     - Installed 48 kHz Vorbis asset (discovered dynamically from sound/)
        let ch00_asset = vfs.resolve(b"sound/bgm/CH00.ogg")?;
        let mut audio_48k_asset = None;
        let sound_root = root.join("sound");
        if sound_root.is_dir() {
            let mut dirs = vec![sound_root];
            while let Some(dir) = dirs.pop() {
                if audio_48k_asset.is_some() {
                    break;
                }
                for ent in fs::read_dir(&dir)?.flatten() {
                    let p = ent.path();
                    if p.is_dir() {
                        dirs.push(p);
                    } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ogg")) {
                        if let Ok(rel) = p.strip_prefix(&root) {
                            let rel_str = rel.to_string_lossy().replace('\\', "/");
                            if let Ok(asset) = vfs.resolve(rel_str.as_bytes()) {
                                let mut probe = SoftwareAudio::new();
                                let sid = SoundId::next();
                                if probe
                                    .create(
                                        sid,
                                        &SoundSource {
                                            category: Category::Se,
                                            asset: Some(asset.clone()),
                                        },
                                    )
                                    .is_ok()
                                {
                                    // Probe whether sample rate != 44100 by checking duration/frame behavior or ogg header.
                                    if let Ok(bytes) = asset.read_all() {
                                        if bytes.len() >= 44 {
                                            // Vorbis identification header has sample rate at offset +12 after `\x01vorbis`.
                                            if let Some(idx) =
                                                bytes.windows(7).position(|w| w == b"\x01vorbis")
                                            {
                                                if idx + 16 <= bytes.len() {
                                                    let sr = u32::from_le_bytes(
                                                        bytes[idx + 12..idx + 16]
                                                            .try_into()
                                                            .unwrap(),
                                                    );
                                                    if sr == 48_000 {
                                                        audio_48k_asset = Some((rel_str, asset));
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut headless_mixer = SoftwareAudio::new();
        let mut live_mixer = SoftwareAudio::new();
        let id_loop = SoundId::next();
        let id_freq = SoundId::next();
        let id_48k = SoundId::next();
        let ch00_src = SoundSource {
            category: Category::Bgm,
            asset: Some(ch00_asset),
        };
        for m in [&mut headless_mixer, &mut live_mixer] {
            m.create(id_loop, &ch00_src)?;
            m.set_loop(id_loop, true);
            m.set_loop_point(id_loop, 10_000, 35_000);
            m.set_playback(id_loop, Playback::Playing);

            m.create(id_freq, &ch00_src)?;
            m.set_loop(id_freq, true);
            m.set_loop_point(id_freq, 5_000, 25_000);
            m.set_frequency(id_freq, 1137);
            m.set_playback(id_freq, Playback::Playing);
        }
        let mut dur_48k_ms = 0u64;
        if let Some((ref name, ref asset_48k)) = audio_48k_asset {
            let src48 = SoundSource {
                category: Category::Se,
                asset: Some(asset_48k.clone()),
            };
            for m in [&mut headless_mixer, &mut live_mixer] {
                m.create(id_48k, &src48)?;
                m.set_loop(id_48k, true);
                m.set_playback(id_48k, Playback::Playing);
            }
            dur_48k_ms = headless_mixer.duration_ms(id_48k);
            eprintln!("  Found 48 kHz Vorbis asset: {name} (dur={dur_48k_ms} ms)");
        }

        // Advance 600,000 ms (10 minutes) in alternating 16/17 ms ticks (~36,363 ticks).
        let total_ms = 600_000u64;
        let mut t = 0u64;
        let mut tick = 0u64;
        let mut max_loop_drift_ms = 0i64;
        let mut max_freq_drift_ms = 0i64;
        let mut max_48k_drift_ms = 0i64;
        let mut live_frames_mixed = 0u64;
        let mut mix_buf = vec![0.0f32; 2048 * 2];

        while t < total_ms {
            let dt = if tick.is_multiple_of(3) { 17 } else { 16 };
            t = (t + dt).min(total_ms);
            tick += 1;
            headless_mixer.advance_to(t);

            // Mix exact corresponding output frames on `live_mixer` up to 30,000 ms
            // (1.323M samples, fast in release) to cross-check `mix_into` vs `advance_to`.
            let t_live = t.min(30_000);
            let target_frames = ((u128::from(t_live) * 44_100) / 1000) as u64;
            while live_frames_mixed < target_frames {
                let chunk = ((target_frames - live_frames_mixed) as usize).min(2048);
                live_mixer.mix_into(&mut mix_buf[..chunk * 2]);
                live_frames_mixed += chunk as u64;
            }

            if tick.is_multiple_of(300) || t == total_ms {
                let expected_loop = if t < 35_000 {
                    t
                } else {
                    10_000 + ((t - 35_000) % 25_000)
                };
                let got_loop = headless_mixer.position_ms(id_loop);
                let drift_loop = (got_loop as i64 - expected_loop as i64).abs();
                max_loop_drift_ms = max_loop_drift_ms.max(drift_loop);

                let scaled_t = ((u128::from(t) * 1137) / 1000) as u64;
                let expected_freq = if scaled_t < 25_000 {
                    scaled_t
                } else {
                    5_000 + ((scaled_t - 25_000) % 20_000)
                };
                let got_freq = headless_mixer.position_ms(id_freq);
                let drift_freq = (got_freq as i64 - expected_freq as i64).abs();
                max_freq_drift_ms = max_freq_drift_ms.max(drift_freq);

                if dur_48k_ms > 0 {
                    let expected_48k = t % dur_48k_ms;
                    let got_48k = headless_mixer.position_ms(id_48k);
                    let d = (got_48k as i64 - expected_48k as i64).abs();
                    let wrap_d = d.min((dur_48k_ms as i64 - d).abs());
                    max_48k_drift_ms = max_48k_drift_ms.max(wrap_d);
                }
            }
        }
        let live_vs_headless_loop_ms = (live_mixer.position_ms(id_loop) as i64 - 30_000i64).abs();
        let live_vs_headless_freq_expected = 5_000 + ((30_000u64 * 1137 / 1000) - 25_000);
        let live_vs_headless_freq_ms =
            (live_mixer.position_ms(id_freq) as i64 - live_vs_headless_freq_expected as i64).abs();
        let live_vs_headless_48k_ms = if dur_48k_ms > 0 {
            let exp = 30_000 % dur_48k_ms;
            let got = live_mixer.position_ms(id_48k);
            let d = (got as i64 - exp as i64).abs();
            d.min((dur_48k_ms as i64 - d).abs())
        } else {
            0
        };
        eprintln!(
            "  [audio:600s_headless] loop_44.1k max_drift={max_loop_drift_ms}ms | freq_1137 max_drift={max_freq_drift_ms}ms | resamp_48k max_drift={max_48k_drift_ms}ms"
        );
        eprintln!(
            "  [audio:30s_mix_into]  loop_44.1k drift={live_vs_headless_loop_ms}ms | freq_1137 drift={live_vs_headless_freq_ms}ms | resamp_48k drift={live_vs_headless_48k_ms}ms"
        );
        assert!(
            max_loop_drift_ms <= 2,
            "600s loop drift {max_loop_drift_ms}ms"
        );
        assert!(
            max_freq_drift_ms <= 2,
            "600s freq drift {max_freq_drift_ms}ms"
        );
        assert!(max_48k_drift_ms <= 2, "600s 48k drift {max_48k_drift_ms}ms");
        assert!(live_vs_headless_loop_ms <= 2);
        assert!(live_vs_headless_freq_ms <= 2);
        assert!(live_vs_headless_48k_ms <= 2);

        // 3b. Foreground movies (AVI PCM mvINTER01 + MPEG-PS MP2 mvOP): video PTS vs audio pos vs guest clock.
        for (movie_name, max_sim_ms) in
            [("dx/mvINTER01.ngs", 30_000u64), ("dx/mvOP.ngs", 30_000u64)]
        {
            let path = root.join(movie_name);
            let mut vdec = MovieDecoder::open(&path, false)?
                .with_context(|| format!("opening {movie_name}"))?;
            let mut mixer = SoftwareAudio::new();
            let sid = SoundId::next();
            let has_a = mixer.create_movie_audio(sid, &path)?;
            assert!(has_a, "{movie_name} must have audio");
            mixer.set_playback(sid, Playback::Playing);
            let a_dur = mixer.duration_ms(sid);
            let v_dur = vdec.duration_ms().unwrap_or(0);
            let mut mt = 0u64;
            let mut max_a_drift = 0i64;
            let mut max_v_drift = 0i64;
            let mut last_sample = 0u64;
            while mt < max_sim_ms && !vdec.finished() {
                mt += 16;
                if mt - last_sample >= 32 {
                    vdec.sample(mt, false)?;
                    last_sample = mt;
                }
                mixer.advance_to(mt);
                if !vdec.finished() && mixer.is_playing(sid) {
                    let apos = mixer.position_ms(sid);
                    let vpts = vdec.frame_pts_us() / 1000;
                    max_a_drift = max_a_drift.max((apos as i64 - mt as i64).abs());
                    // Video updates at 32 ms cadence + frame duration (~33-42 ms).
                    max_v_drift = max_v_drift.max((vpts as i64 - mt as i64).abs());
                }
            }
            eprintln!(
                "  [audio:fg_movie:{movie_name}] v_dur={v_dur}ms a_dur={a_dur}ms sim={mt}ms | max_audio_clock_drift={max_a_drift}ms | max_video_pts_lag={max_v_drift}ms"
            );
            assert!(
                max_a_drift <= 2,
                "{movie_name} audio clock drift {max_a_drift}ms"
            );
            assert!(
                max_v_drift <= 70,
                "{movie_name} video PTS lag {max_v_drift}ms"
            );
        }

        // 3c. Looping scene movies (`dx/mv砂嵐.ngs` & `dx/mv雨01.ngs`) driven through real `Scene`
        //     across 60 seconds (~12–45 loops) to verify loop-wrap audio re-sync prevents drift.
        for movie_name in ["dx/mv砂嵐.ngs", "dx/mv雨01.ngs"] {
            let mut scene = Scene::new(Arc::clone(&vfs));
            let mut mixer = SoftwareAudio::new();
            let guest_movie_path = encode_cp932(movie_name);
            scene.execute_command_in(
                SceneScope::ROOT,
                b"CreateMovie",
                &[
                    b"loop_mv".to_vec(),
                    b"100".to_vec(),
                    b"0".to_vec(),
                    b"0".to_vec(),
                    b"true".to_vec(),
                    b"false".to_vec(),
                    guest_movie_path,
                ],
                &mut mixer,
            )?;
            let sid = scene
                .movie(b"loop_mv")
                .with_context(|| format!("missing scene movie for {movie_name}"))?
                .sound_id();
            let a_dur = mixer.duration_ms(sid);
            let mut mt = 0u64;
            let mut max_mid_loop_delta = 0i64;
            while mt < 60_000 {
                mt += 16;
                // Drive audio solely through `Scene::advance_to_with` (no manual pre-advance) so
                // loop-wrap re-sync ordering matches live gameplay execution.
                scene.advance_to_with(mt, &mut mixer)?;
                let mv = scene.movie(b"loop_mv").unwrap();
                let v_pts = mv.frame_pts_us() / 1000;
                let a_pos = mixer.position_ms(sid);
                // Measure A/V alignment whenever audio is actively playing (outside any <25ms
                // silent tail between shorter audio EOF and video wrap).
                if mixer.is_playing(sid) && v_pts >= 64 && a_pos >= 64 {
                    max_mid_loop_delta =
                        max_mid_loop_delta.max((a_pos as i64 - v_pts as i64).abs());
                }
            }
            let mv = scene.movie(b"loop_mv").unwrap();
            let v_dur = mv.duration_ms().unwrap_or(0);
            let v_pts_ms = mv.frame_pts_us() / 1000;
            let a_pos_ms = mixer.position_ms(sid);
            let final_delta = (a_pos_ms as i64 - v_pts_ms as i64).abs();
            eprintln!(
                "  [audio:loop_movie:{movie_name}] after 60s: v_dur={v_dur}ms a_dur={a_dur}ms | v_pts={v_pts_ms}ms a_pos={a_pos_ms}ms | final_delta={final_delta}ms | max_mid_loop_delta={max_mid_loop_delta}ms"
            );
            assert!(
                final_delta <= 45 && max_mid_loop_delta <= 65,
                "looping movie {movie_name} drifted over 60s (final={final_delta}ms, max_mid={max_mid_loop_delta}ms)"
            );
        }

        // 3d. Check video_dur vs audio_dur mismatch across ALL 51 dx/ movies!
        let mut max_va_dur_diff = (String::new(), 0u64, 0u64, 0i64);
        let mut mismatched_movies = 0usize;
        for ent in fs::read_dir(root.join("dx"))?.flatten() {
            let p = ent.path();
            if !p.is_file() {
                continue;
            }
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if let (Ok(Some(vdec)), Ok(Some(adec))) =
                (MovieDecoder::open(&p, false), MovieAudioDecoder::open(&p))
            {
                let v_dur = vdec.duration_ms().unwrap_or(0);
                let a_dur = ((u128::from(adec.total_frames()) * 1000)
                    / u128::from(adec.sample_rate())) as u64;
                let diff = (v_dur as i64 - a_dur as i64).abs();
                if diff > 100 {
                    mismatched_movies += 1;
                }
                if diff > max_va_dur_diff.3 {
                    max_va_dur_diff = (name, v_dur, a_dur, diff);
                }
            }
        }
        eprintln!(
            "  [audio:51_movies_dur] >100ms v/a diff count={mismatched_movies}, worst={} (v={}ms, a={}ms, diff={}ms)",
            max_va_dur_diff.0, max_va_dur_diff.1, max_va_dur_diff.2, max_va_dur_diff.3
        );

        // 3e. Overlay suspend/resume audio clock isolation across 20 open/close cycles:
        //     BGM keeps tracking total host clock while suspended SE & Movie track gameplay clock.
        let tmp_ov = tempfile::tempdir()?;
        std::os::unix::fs::symlink(root.join("dx"), tmp_ov.path().join("dx"))?;
        std::os::unix::fs::symlink(root.join("sound"), tmp_ov.path().join("sound"))?;
        let mut main_script = b"\nchapter main {\n\
                CreateSound(\"bgm\", BGM, \"sound/bgm/CH00\");\n\
                SetLoop(\"bgm\", true);\n\
                Request(\"bgm\", Play);\n\
                CreateSound(\"se\", SE, \"sound/bgm/CH00\");\n\
                SetLoop(\"se\", true);\n\
                Request(\"se\", Play);\n\
                CreateMovie(\"mv\", 10, 0, 0, true, false, \""
            .to_vec();
        main_script.extend_from_slice(&encode_cp932("dx/mv雨01.ngs"));
        main_script.extend_from_slice(b"\");\nWaitKey();\n}\n");
        fs::write(tmp_ov.path().join("main.nss"), &main_script)?;
        fs::write(
            tmp_ov.path().join("ov.nss"),
            b"\nchapter main {\n\
                Wait(300);\n\
            }\n",
        )?;
        let ov_vfs = Vfs::mount(tmp_ov.path())?;
        let ov_ctx = ScriptContext::load(&ov_vfs, b"main.nss", b"main")?;
        let mut ov_vm = Vm::with_host(
            &ov_ctx,
            Arc::clone(&ov_vfs),
            Box::new(HeadlessHost::with_software_audio()),
        );
        while ov_vm.step()?.is_some() {}
        let mut host_ms = 0u64;
        let mut gameplay_ms = 0u64;
        for _ in 0..20 {
            for _ in 0..25 {
                let next = ov_vm.guest_time_ms().saturating_add(20);
                ov_vm.advance_to(next)?;
                host_ms += 20;
                gameplay_ms += 20;
                while ov_vm.step()?.is_some() {}
            }
            assert!(ov_vm.open_overlay(b"ov.nss", true)?);
            while ov_vm.step()?.is_some() {}
            for _ in 0..20 {
                if !ov_vm.is_overlay_active() {
                    break;
                }
                let next = ov_vm.guest_time_ms().saturating_add(20);
                ov_vm.advance_to(next)?;
                host_ms += 20;
                while ov_vm.step()?.is_some() {}
            }
            assert!(!ov_vm.is_overlay_active());
        }
        assert_eq!(gameplay_ms, 10_000);
        assert_eq!(ov_vm.guest_time_ms(), host_ms);
        assert!(
            host_ms > gameplay_ms,
            "overlay time must advance host clock while freezing gameplay"
        );
        let bgm_id = ov_vm
            .active_scene()
            .unwrap()
            .sound_id(SceneScope::ROOT, b"bgm")
            .unwrap();
        let se_id = ov_vm
            .active_scene()
            .unwrap()
            .sound_id(SceneScope::ROOT, b"se")
            .unwrap();
        let mv = ov_vm.active_scene().unwrap().movie(b"mv").unwrap();
        let mv_sid = mv.sound_id();
        let mv_pos = mv.position_ms(gameplay_ms);
        let bgm_pos = ov_vm.host().audio().position_ms(bgm_id);
        let se_pos = ov_vm.host().audio().position_ms(se_id);
        let mv_aud_pos = ov_vm.host().audio().position_ms(mv_sid);
        let bgm_drift = (bgm_pos as i64 - host_ms as i64).abs();
        let se_drift = (se_pos as i64 - gameplay_ms as i64).abs();
        let mv_drift = (mv_aud_pos as i64 - mv_pos as i64).abs();
        eprintln!(
            "  [audio:overlay_20_cycles] host={host_ms}ms gameplay={gameplay_ms}ms | bgm_drift={bgm_drift}ms se_drift={se_drift}ms mv_drift={mv_drift}ms"
        );
        assert!(
            bgm_drift <= 2,
            "BGM drifted across 20 overlays: {bgm_drift}ms"
        );
        assert!(
            se_drift <= 2,
            "suspended SE drifted across 20 overlays: {se_drift}ms"
        );
        assert!(
            mv_drift <= 10,
            "suspended looping Movie drifted across 20 overlays: {mv_drift}ms"
        );
    }

    // =========================================================================
    // PART 4: Memory & Cache Soak Across Save/Load, Overlays, and Reset() Cycles
    // =========================================================================
    eprintln!("=== Memory & Cache Soak: Save/Load + Overlay Cycles ===");
    let base_snap = vm.save_snapshot()?;
    let base_snap_json = base_snap.to_json_bytes()?;
    let before_sl = vm.memory_stats();
    log_mem_stats("save_load_before", &before_sl, gpu.as_ref());
    // Verify ScriptFile Arc deduplication across loaded chapters/overlays.
    assert!(
        before_sl.unique_script_files < before_sl.script_slots,
        "expected Arc<ScriptFile> deduplication across chapters (uniq={} slots={})",
        before_sl.unique_script_files,
        before_sl.script_slots
    );

    let mut sl_cycle_5: Option<(VmMemoryStats, u64)> = None;
    let mut sl_steady_rss = 0u64;
    let mut sl_last_rss = 0u64;
    for cycle in 1..=35 {
        let parsed = Snapshot::from_json_bytes(&base_snap_json)?;
        vm.restore_snapshot(&parsed)?;
        let target_t = vm.guest_time_ms().saturating_add(200);
        vm.advance_to(target_t)?;
        for _ in 0..64 {
            if vm.step()?.is_none() {
                break;
            }
        }
        if let Some(g) = gpu.as_mut() {
            if let Some(scene) = vm.active_scene() {
                let layers = scene.layers();
                let _ = g.compose(FRAME_CLEAR, &layers)?;
            }
        }
        // Every 5th cycle, also open & close sys_menu overlay!
        if cycle % 5 == 0 {
            assert!(
                vm.open_overlay(b"nss/sys_menu.nss", true)?,
                "sys_menu overlay failed to open on Save/Load cycle {cycle}"
            );
            for _ in 0..30 {
                let t = vm.guest_time_ms().saturating_add(16);
                vm.advance_to(t)?;
                while vm.step()?.is_some() {}
                if vm.waiting_for_choice() {
                    break;
                }
            }
            if let Some(g) = gpu.as_mut() {
                if let Some(scene) = vm.active_scene() {
                    let layers = scene.layers();
                    let _ = g.compose(FRAME_CLEAR, &layers)?;
                }
            }
            vm.right_click()?;
            for _ in 0..60 {
                let t = vm.guest_time_ms().saturating_add(16);
                vm.advance_to(t)?;
                while vm.step()?.is_some() {}
                if !vm.is_overlay_active() {
                    break;
                }
            }
            assert!(
                !vm.is_overlay_active(),
                "sys_menu overlay failed to close on Save/Load cycle {cycle}"
            );
            let st = vm.memory_stats();
            let vk_cap = gpu.as_ref().map_or(0, Vulkan::surface_pool_capacity_bytes);
            let rss = current_rss_kib().unwrap_or(0);
            log_mem_stats(&format!("save_load_cycle_{cycle}"), &st, gpu.as_ref());
            if cycle == 5 {
                sl_cycle_5 = Some((st, vk_cap));
            } else if cycle == 20 {
                sl_steady_rss = rss;
            } else if cycle == 35 {
                sl_last_rss = rss;
            }
        }
    }
    let after_sl = vm.memory_stats();
    let (sl5, _) = sl_cycle_5.expect("cycle 5 stats captured");
    assert_eq!(after_sl.script_slots, sl5.script_slots);
    assert_eq!(after_sl.unique_script_files, sl5.unique_script_files);
    assert_eq!(after_sl.extra_slot_chapters, sl5.extra_slot_chapters);
    assert_eq!(after_sl.audio_tracks, sl5.audio_tracks);
    assert_eq!(after_sl.gameplay_processes, sl5.gameplay_processes);
    assert_eq!(after_sl.gameplay_locals, sl5.gameplay_locals);
    assert_eq!(after_sl.gameplay_scene, sl5.gameplay_scene);
    assert_eq!(after_sl.backlog_code_units, sl5.backlog_code_units);
    assert!(after_sl.backlog_code_units <= MAX_BACKLOG_CODE_UNITS);
    assert!(after_sl.font_cache.cached_glyphs <= after_sl.font_cache.max_glyphs);
    assert!(after_sl.font_cache.cached_bytes <= after_sl.font_cache.max_bytes);
    assert!(after_sl.font_cache.loaded_faces <= 4);
    if let Some(g) = gpu.as_ref() {
        assert!(g.surface_pool_capacity_bytes() <= g.surface_pool_max_bytes());
        assert!(g.cube_cached_faces() <= 18);
    }
    if sl_steady_rss > 0 && sl_last_rss > 0 {
        let sl_rss_growth_kib = sl_last_rss.saturating_sub(sl_steady_rss);
        assert!(
            sl_rss_growth_kib <= 8 * 1024,
            "RSS grew by {sl_rss_growth_kib} KiB across steady-state Save/Load cycles 20..35"
        );
    }

    eprintln!("=== Memory & Cache Soak: Reset() Cycles ===");
    let mut reset_1: Option<(VmMemoryStats, u64)> = None;
    let mut reset_2_rss = 0u64;
    let mut reset_last_rss = 0u64;
    let mut reset_last: Option<(VmMemoryStats, u64)> = None;
    for reset_cycle in 1..=8 {
        vm.restart_entry(&boot_ctx)?;
        if let Some(g) = gpu.as_mut() {
            // Mirrors `play()` clearing stale GPU surface/cube caches on `FrameStatus::Reset`.
            g.clear_caches();
            assert_eq!(g.upload_stats().resident_surfaces, 0);
            assert_eq!(g.cube_cached_faces(), 0);
        }
        vm.variables
            .set(b"$SYSTEM_skip_absolute", Value::Number(1.0))?;
        run_until_title_select(&mut vm)?;
        let start_pt = find_opaque_choice_point(&vm, &encode_cp932("タイトル開始"))
            .context("missing Start after Reset")?;
        vm.click(Some(start_pt));
        // Advance into ch01_002 (cube + 18 Russian texts) and render a frame with Vulkan!
        let ch01_002 = encode_cp932("ch01_002_西條拓巳");
        let mut reached_cube = false;
        for _ in 0..80_000 {
            if !vm.waiting_for_choice() && !vm.waiting_for_movie() {
                vm.set_skip(true);
            }
            while vm.step()?.is_some() {}
            if vm.waiting_for_movie() {
                if let Some(d) = vm.next_deadline() {
                    vm.advance_to(d.max(vm.guest_time_ms().saturating_add(1)))?;
                }
                vm.confirm();
                continue;
            }
            if vm
                .position()
                .is_some_and(|(f, _)| vm.frame(f).name == ch01_002)
                && vm
                    .active_scene()
                    .is_some_and(|s| s.cubes().iter().any(|c| c.opacity > 0))
            {
                if let Some(g) = gpu.as_mut() {
                    let layers = vm.active_scene().unwrap().layers();
                    assert!(
                        !layers.is_empty(),
                        "ch01_002 cube frame must have visible layers"
                    );
                    let _ = g.compose(FRAME_CLEAR, &layers)?;
                    if g.has_graphics_cube_pass() {
                        assert_eq!(g.cube_cached_faces(), 6);
                    }
                }
                reached_cube = true;
                break;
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
            reached_cube,
            "Reset cycle {reset_cycle} did not reach ch01_002 3D cube"
        );
        let st = vm.memory_stats();
        let vk_cap = gpu.as_ref().map_or(0, Vulkan::surface_pool_capacity_bytes);
        let rss = current_rss_kib().unwrap_or(0);
        log_mem_stats(&format!("reset_cycle_{reset_cycle}"), &st, gpu.as_ref());
        if reset_cycle == 1 {
            reset_1 = Some((st, vk_cap));
        } else if reset_cycle == 2 {
            reset_2_rss = rss;
        }
        if reset_cycle == 8 {
            reset_last = Some((st, vk_cap));
            reset_last_rss = rss;
        }
    }

    let (r1, r1_vk_cap) = reset_1.expect("reset cycle 1 captured");
    let (r8, r8_vk_cap) = reset_last.expect("reset cycle 8 captured");
    assert_eq!(r8.script_slots, r1.script_slots);
    assert_eq!(r8.unique_script_files, r1.unique_script_files);
    assert_eq!(r8.audio_tracks, r1.audio_tracks);
    assert_eq!(r8.gameplay_processes, r1.gameplay_processes);
    assert_eq!(r8.gameplay_locals, r1.gameplay_locals);
    assert_eq!(r8.gameplay_scene, r1.gameplay_scene);
    assert_eq!(r8.font_cache.loaded_faces, r1.font_cache.loaded_faces);
    assert!(r8.font_cache.cached_glyphs <= r8.font_cache.max_glyphs);
    assert!(r8.font_cache.cached_bytes <= r8.font_cache.max_bytes);
    assert_eq!(
        r8_vk_cap, r1_vk_cap,
        "Vulkan SurfacePool capacity must stay flat across Reset() cycles"
    );
    if reset_2_rss > 0 && reset_last_rss > 0 {
        let rss_growth_kib = reset_last_rss.saturating_sub(reset_2_rss);
        assert!(
            rss_growth_kib <= 8 * 1024,
            "RSS grew by {rss_growth_kib} KiB across Reset() cycles 2..8"
        );
    }
    Ok(())
}
