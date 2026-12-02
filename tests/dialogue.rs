use anyhow::{bail, Result};
use encoding_rs::SHIFT_JIS;
use nss_emulator::render::{compose_cpu, FRAME_BYTES, FRAME_CLEAR, FRAME_WIDTH};
use nss_emulator::save::Snapshot;
use nss_emulator::script::vm::{Value, Vm};
use nss_emulator::script::ScriptContext;
use nss_emulator::sound::Playback;
use nss_emulator::vfs::Vfs;
use nss_emulator::HeadlessHost;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn cp932(s: &str) -> Vec<u8> {
    let (bytes, _, had_errors) = SHIFT_JIS.encode(s);
    assert!(!had_errors, "failed to CP932-encode {s:?}");
    bytes.into_owned()
}

/// Build a tiny valid 16-bit mono PCM WAV with a constant loud amplitude so `SoundAmplitude`
/// reports a deterministic non-zero reading while playing.
fn make_tone_wav(sample_rate: u32, duration_ms: u32, amp: i16) -> Vec<u8> {
    let num_samples = (sample_rate as u64 * duration_ms as u64 / 1000) as usize;
    let data_bytes = (num_samples * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..num_samples {
        let s = if i % 2 == 0 { amp } else { -amp };
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Write a tiny 4x4 opaque red PNG so animated icon frames load cleanly in tempdir tests.
fn write_tiny_png(path: &Path) -> Result<()> {
    // Minimal 1x1 opaque RGBA red PNG.
    const PNG_1X1_RED: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, PNG_1X1_RED)?;
    Ok(())
}

fn write_system_ini(root: &Path) -> Result<()> {
    let sys = root.join("system");
    fs::create_dir_all(&sys)?;
    write_tiny_png(&sys.join("icon/line01.png"))?;
    write_tiny_png(&sys.join("icon/page01.png"))?;
    let ini = cp932(concat!(
        "[テキスト]\r\n",
        "margin_line=0\r\n",
        "margin_row=28\r\n",
        "bad_start=。、」』!?\r\n",
        "bad_end=「『(\r\n",
        "ruby_rate=50\r\n",
        "[アイコン]\r\n",
        "icon_line=system/icon/line%02d.png#1\r\n",
        "icon_page=system/icon/page%02d.png#1\r\n",
        "[ボイス]\r\n",
        "path=voice/\r\n",
        "all_name=タクミ,リミ\r\n",
    ));
    fs::write(sys.join("System.ini"), ini)?;
    Ok(())
}

fn run_until_blocked(vm: &mut Vm, max_steps: usize) -> Result<()> {
    for _ in 0..max_steps {
        if vm.step()?.is_none() {
            return Ok(());
        }
    }
    bail!("VM did not become idle within {max_steps} steps")
}

fn run_to_completion(vm: &mut Vm, max_loops: usize) -> Result<()> {
    for _ in 0..max_loops {
        run_until_blocked(vm, 2000)?;
        if vm.position().is_none() {
            return Ok(());
        }
        if vm.waiting_for_text_input() {
            vm.confirm();
            continue;
        }
        if let Some(deadline) = vm.next_deadline() {
            vm.advance_to(deadline)?;
            continue;
        }
        bail!("VM stalled at {:?}", vm.position());
    }
    bail!("VM did not finish within {max_loops} loops")
}

#[test]
fn set_font_create_text_auto_sizing_and_cyrillic_rendering() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 20, #FFFFFF, #112233, 700, LIGHTDOWN, \"extra_ignored\");\r\n",
        "    CreateText(\"t1\", 100, 10, 20, Auto, Auto, \"Я не вижу&. Раз&, два\");\r\n",
        "    $len = Strlen(\"t1\");\r\n",
        "    Request(\"t1\", PushText);\r\n",
        "    $w = ImageHorizon(\"t1\");\r\n",
        "    $h = ImageVertical(\"t1\");\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    run_to_completion(&mut vm, 50)?;

    let scene = vm.scene().unwrap();
    let font = scene.active_font();
    assert_eq!(font.size, 20);
    assert_eq!(font.fill_rgb, 0x00FF_FFFF);
    assert_eq!(font.outline_rgb, 0x0011_2233);
    assert_eq!(font.weight, 700);
    // Unknown direction like LIGHTDOWN maps to 0 (no outline) matching native `0x4698D0`.
    assert_eq!(font.direction, 0);

    let text = scene.text(b"t1").expect("CreateText object exists");
    assert!(
        text.finished,
        "PushText should synchronously reveal all slots"
    );
    // `Я не вижу. Раз, два` = 19 characters (`&.` and `&,` collapse to `.` and `,`).
    assert_eq!(vm.variables.get(b"$len"), Some(&Value::Number(19.0)));
    assert_eq!(text.glyph_count, 19);
    // Auto sizing adds +32 px padding (`0x409830`).
    assert!(text.surface.width > 32);
    assert!(text.surface.height >= 20 + 32);
    assert_eq!(
        vm.variables.get(b"$w"),
        Some(&Value::Number(f64::from(text.surface.width)))
    );
    assert_eq!(
        vm.variables.get(b"$h"),
        Some(&Value::Number(f64::from(text.surface.height)))
    );
    let non_zero_alpha = text
        .surface
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[3] > 0)
        .count();
    assert!(non_zero_alpha > 50, "expected rasterized Cyrillic glyphs");
    Ok(())
}

#[test]
fn pre_dispatch_markup_tags_window_clipping_and_kinsoku() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    $hero = \"拓巳\";\r\n",
        "    CreateWindow(\"box10\", 200, 100, 100, 160, 120, false);\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 20, #FFFFFF, #000000, 500, AROUND);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "<FONT incolor=\"#FF0000\" outcolor=\"#00FF00\"><I><U><S>A</S></U></I></FONT><FONTincolor=\"#0000FF\">B</FONT>\r\n",
        "<RUBY text=\"ふり\">漢字</RUBY><VALUE name=\"$hero\"><PRE><BR></PRE><WAIT time=\"40\"><INTERVAL time=\"10\">CD</INTERVAL>\\<E<k>\r\n",
        "<!>\r\n",
        "<CENTER><MIDDLE>F</MIDDLE></CENTER>\r\n",
        "\r\n",
        "PageTwo\r\n",
        "</PRE>\r\n",
        "    SetText();\r\n",
        "}\r\n",
        "function SetText() {\r\n",
        "    $seen_pre = $SYSTEM_present_preprocess;\r\n",
        "    $seen_text = $SYSTEM_present_text;\r\n",
        "    LoadText(\"main\", \"box10\", $SYSTEM_present_text, 160, 120, 0, 28);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    // Run until the `<k>` prompt (first input wait).
    for _ in 0..500 {
        run_until_blocked(&mut vm, 500)?;
        if vm.waiting_for_text_input() {
            break;
        }
        let d = vm.next_deadline().expect("expected text deadline");
        vm.advance_to(d)?;
    }
    assert_eq!(
        vm.variables.get(b"$seen_pre"),
        Some(&Value::Text(b"box10".to_vec()))
    );
    assert_eq!(
        vm.variables.get(b"$seen_text"),
        Some(&Value::Text(b"@text001".to_vec()))
    );

    // At `<k>`, line icon (kind 1) is active, and `box10/text001` inherits priority 200 and (100,100).
    let scene = vm.scene().unwrap();
    let text = scene.text(b"@text001").expect("@text001 alias exists");
    assert_eq!((text.priority, text.x, text.y), (200, 100, 100));
    let icon = scene.text_icon().expect("line icon active at <k>");
    assert_eq!(icon.kind, 1);

    // Verify `CreateWindow` clipping via `compose_cpu`: force a wider text surface or verify
    // nothing paints outside `[100..260, 100..220]` (other than the icon).
    let layers = scene.layers();
    let text_layer = layers
        .iter()
        .find(|l| l.destination.x == 100 && l.destination.y == 100)
        .expect("text layer present");
    let clip = text_layer.clip.expect("CreateWindow supplies Layer::clip");
    assert_eq!(
        (clip.x, clip.y, clip.width, clip.height),
        (100, 100, 160, 120)
    );

    // Composite ONLY the clipped text layer and verify no pixel outside the window clip is modified.
    let mut frame = vec![0u8; FRAME_BYTES];
    compose_cpu(FRAME_CLEAR, &[*text_layer], &mut frame)?;
    let mut inside_painted = 0usize;
    let mut outside_painted = 0usize;
    for y in 0..600u32 {
        for x in 0..800u32 {
            let off = (y * FRAME_WIDTH + x) as usize * 4;
            let px = u32::from_le_bytes(frame[off..off + 4].try_into().unwrap());
            if px != FRAME_CLEAR {
                if (100..260).contains(&x) && (100..220).contains(&y) {
                    inside_painted += 1;
                } else {
                    outside_painted += 1;
                }
            }
        }
    }
    assert!(
        inside_painted > 20,
        "expected visible glyphs inside window clip"
    );
    assert_eq!(
        outside_painted, 0,
        "CreateWindow clip must prevent painting outside bounds"
    );

    // Advance past `<k>`, then reach the blank-line page prompt (kind 2).
    vm.confirm();
    for _ in 0..500 {
        run_until_blocked(&mut vm, 500)?;
        if vm.waiting_for_text_input() {
            break;
        }
        let d = vm.next_deadline().expect("expected page-break deadline");
        vm.advance_to(d)?;
    }
    let page_icon = vm
        .scene()
        .unwrap()
        .text_icon()
        .expect("page icon active at blank line");
    assert_eq!(page_icon.kind, 2);

    // Advance past page break -> clears surface and reveals `PageTwo`.
    vm.confirm();
    run_to_completion(&mut vm, 500)?;
    assert!(vm.scene().unwrap().text(b"@text001").unwrap().finished);
    assert!(vm.scene().unwrap().text_icon().is_none());

    // Direct kinsoku verification (`bad_start` hangs punctuation; `bad_end` pulls `「` to next line).
    let cfg_vfs = Vfs::mount(root.path())?;
    let cfg = nss_emulator::config::SystemConfig::load(&cfg_vfs)?;
    assert!(cfg.bad_start.contains(&0x8142)); // 。
    assert!(cfg.bad_end.contains(&0x8175)); // 「
                                            // Narrow box `CreateText`: put `AAAA「B` into a box where `「` lands at the end of line 1
                                            // and `B` triggers a wrap -> `「` must move down to line 2 with `B`!
    let kscript = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 20, #FFFFFF, #000000, 500, NONE);\r\n",
        "    CreateText(\"ks\", 100, 0, 0, 72, 200, \"AAAA「B\");\r\n",
        "    Request(\"ks\", PushText);\r\n",
        "    CreateText(\"ke\", 100, 0, 0, 52, 200, \"AAA。\");\r\n",
        "    Request(\"ke\", PushText);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("kinsoku.nss"), kscript)?;
    let vfs2 = Vfs::mount(root.path())?;
    let ctx2 = ScriptContext::load(&vfs2, b"kinsoku.nss", b"main")?;
    let mut vm2 = Vm::with_host(&ctx2, vfs2, Box::new(HeadlessHost::with_software_audio()));
    run_to_completion(&mut vm2, 100)?;
    let ks = vm2.scene().unwrap().text(b"ks").unwrap();
    let quote_slot = ks.slots.iter().find(|s| s.code == Some(0x8175)).unwrap();
    let b_slot = ks
        .slots
        .iter()
        .find(|s| s.code == Some(u16::from(b'B')))
        .unwrap();
    assert_eq!(
        quote_slot.y, b_slot.y,
        "bad_end `「` must move onto the next line with `B` instead of stranding at line end"
    );
    let ke = vm2.scene().unwrap().text(b"ke").unwrap();
    let first_a_y = ke.slots[0].y;
    let period_slot = ke.slots.iter().find(|s| s.code == Some(0x8142)).unwrap();
    assert_eq!(
        period_slot.y, first_a_y,
        "bad_start `。` should hang on line 1 instead of wrapping to start of line 2"
    );
    Ok(())
}

#[test]
fn voiced_dialogue_class_filtering_sound_amplitude_and_request_flags() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    fs::create_dir_all(root.path().join("voice"))?;
    fs::write(
        root.path().join("voice/v1.wav"),
        make_tone_wav(44_100, 400, 12_000),
    )?;
    fs::write(
        root.path().join("voice/v2.wav"),
        make_tone_wav(44_100, 400, 12_000),
    )?;

    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    $SYSTEM_voice_enable_list = \"タクミ\";\r\n",
        "    $SYSTEM_voice_enable_another = 0;\r\n",
        "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, false);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "<voice name=\"タクミ\" class=\"タクミ_通常\" src=\"v1\">\r\n",
        "Hi{\r\n",
        "    Wait(60);\r\n",
        "    $amp_match = SoundAmplitude(\"@text001\", \"タクミ\");\r\n",
        "    $amp_miss = SoundAmplitude(\"@text001\", \"リミ\");\r\n",
        "    $amp_null = SoundAmplitude(\"@text001\", \"NULL\");\r\n",
        "}<k>\r\n",
        "<voice name=\"リミ\" class=\"リミ_通常\" src=\"v2\">\r\n",
        "Muted{\r\n",
        "    Wait(60);\r\n",
        "    $amp_disabled = SoundAmplitude(\"@text001\", \"リミ\");\r\n",
        "}\r\n",
        "</PRE>\r\n",
        "    SetText();\r\n",
        "    CreateText(\"quiet\", 100, 0, 0, Auto, Auto, \"NoLogHere<k>\");\r\n",
        "    Request(\"quiet\", NoLog);\r\n",
        "    Request(\"quiet\", NoIcon);\r\n",
        "    WaitText(\"quiet\", null);\r\n",
        "}\r\n",
        "function SetText() {\r\n",
        "    LoadText(\"main\", \"box10\", $SYSTEM_present_text, 400, 200, 0, 28);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    // Step until `quiet` sits at `<k>` and verify `NoIcon` suppressed the icon.
    let mut checked_no_icon = false;
    for _ in 0..1000 {
        run_until_blocked(&mut vm, 500)?;
        if vm.position().is_none() {
            break;
        }
        if vm.waiting_for_text_input() {
            if vm.scene().unwrap().text(b"quiet").is_some() {
                assert!(
                    vm.scene().unwrap().text_icon().is_none(),
                    "NoIcon must suppress text_icon"
                );
                checked_no_icon = true;
            }
            vm.confirm();
            continue;
        }
        let d = vm.next_deadline().expect("expected deadline");
        vm.advance_to(d)?;
    }

    assert!(checked_no_icon);
    let amp_match = match vm.variables.get(b"$amp_match") {
        Some(Value::Number(v)) => *v,
        other => bail!("unexpected $amp_match: {other:?}"),
    };
    let amp_null = match vm.variables.get(b"$amp_null") {
        Some(Value::Number(v)) => *v,
        other => bail!("unexpected $amp_null: {other:?}"),
    };
    assert!(
        amp_match > 0.0,
        "matching voice class should report live amplitude"
    );
    assert!(
        amp_null > 0.0,
        "NULL class filter should report live amplitude"
    );
    assert_eq!(vm.variables.get(b"$amp_miss"), Some(&Value::Number(0.0)));
    // `リミ` is index 1 in `キャラ名リスト`, disabled by `$SYSTEM_voice_enable_list = "10"`.
    assert_eq!(
        vm.variables.get(b"$amp_disabled"),
        Some(&Value::Number(0.0))
    );

    // Backlog should contain `Hi` + `Muted` and NOT `NoLogHere`.
    let joined: Vec<u8> = vm
        .backlog
        .entries
        .iter()
        .flat_map(|e| e.text.iter().copied())
        .collect();
    assert!(joined.windows(2).any(|w| w == b"Hi"));
    assert!(joined.windows(5).any(|w| w == b"Muted"));
    assert!(!joined.windows(9).any(|w| w == b"NoLogHere"));
    assert!(vm
        .backlog
        .entries
        .iter()
        .any(|e| e.voice_path.as_deref() == Some(b"voice/v1".as_slice())));
    Ok(())
}

#[test]
fn inline_frames_merged_blocks_wait_key_and_delete_cleanup() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, false);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "A{\r\n",
        "    $step1 = 1;\r\n",
        "    WaitKey();\r\n",
        "    $step2 = 2;\r\n",
        "}\r\n",
        "{\r\n",
        "    $merged = 3;\r\n",
        "}B\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text001\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
        "<PRE box10>\r\n",
        "[text002]\r\n",
        "X{\r\n",
        "    $started_second = 1;\r\n",
        "    Wait(5000);\r\n",
        "    $should_never_run = 99;\r\n",
        "}Y\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text002\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text002\", Enter);\r\n",
        "    Wait(200);\r\n",
        "    Delete(\"@text002\");\r\n",
        "    Wait(6000);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    // Advance until inline `WaitKey()` blocks with `$step1 == 1` and `$step2 == None`.
    for _ in 0..500 {
        run_until_blocked(&mut vm, 500)?;
        if vm.variables.get(b"$step1") == Some(&Value::Number(1.0)) && vm.next_deadline().is_none()
        {
            break;
        }
        let d = vm
            .next_deadline()
            .expect("expected deadline before WaitKey");
        vm.advance_to(d)?;
    }
    assert_eq!(vm.variables.get(b"$step1"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$step2"), None);
    assert_eq!(vm.variables.get(b"$merged"), None);

    // Press key to wake `WaitKey()` inside inline block; merged `{ $merged = 3; }` runs too!
    vm.key_pressed();
    run_to_completion(&mut vm, 500)?;

    assert_eq!(vm.variables.get(b"$step2"), Some(&Value::Number(2.0)));
    assert_eq!(vm.variables.get(b"$merged"), Some(&Value::Number(3.0)));
    assert_eq!(
        vm.variables.get(b"$started_second"),
        Some(&Value::Number(1.0))
    );
    // Deleting `@text002` must cancel its inline worker before `$should_never_run` executes!
    assert_eq!(vm.variables.get(b"$should_never_run"), None);
    Ok(())
}

#[test]
fn click_flush_auto_mode_skip_unread_cancel_and_hideable_toggle() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    fs::create_dir_all(root.path().join("voice"))?;
    fs::write(
        root.path().join("voice/v1.wav"),
        make_tone_wav(44_100, 300, 8_000),
    )?;

    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    $SYSTEM_text_interval = 100;\r\n",
        "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, false);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "ABCDEF<k>\r\n",
        "<voice name=\"タクミ\" class=\"タクミ\" src=\"v1\">\r\n",
        "AutoLine<k>\r\n",
        "ThirdLine<k>\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text001\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text001\", Hideable);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
        "    $SYSTEM_skip_absolute = true;\r\n",
        "<PRE box10>\r\n",
        "[text002]\r\n",
        "SkipAbsoluteOne<k>\r\n",
        "SkipAbsoluteTwo<k>\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text002\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text002\", Enter);\r\n",
        "    WaitText(\"@text002\", null);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    // 1. Partial reveal -> click flushes entire first line up to `<k>` immediately.
    run_until_blocked(&mut vm, 500)?;
    vm.advance_to(100)?;
    assert!(!vm.waiting_for_text_input());
    assert!(
        vm.scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .revealed_chars
            < 6
    );
    vm.confirm(); // click-to-flush!
    run_until_blocked(&mut vm, 500)?;
    assert!(
        vm.waiting_for_text_input(),
        "click-to-flush should stop at <k>"
    );
    assert_eq!(
        vm.scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .revealed_chars,
        6
    );

    // 2. Hideable + `$SYSTEM_text_erase` hides text & icon; clicking restores visibility without advancing!
    assert!(!vm.scene().unwrap().layers().is_empty());
    vm.toggle_text_erase();
    assert!(vm.system().text_erase);
    assert!(
        vm.scene().unwrap().layers().is_empty(),
        "Hideable text + icon must be hidden when text_erase is active"
    );
    vm.key_pressed(); // unhide!
    assert!(!vm.system().text_erase);
    assert!(
        vm.waiting_for_text_input(),
        "unhiding click must not accidentally advance past <k>"
    );
    assert!(!vm.scene().unwrap().layers().is_empty());

    // 3. Turn on Auto mode (with `auto_text_break_voice = false`) and advance into `AutoLine` with 300ms voice.
    vm.confirm(); // advance past first `<k>`
    vm.toggle_auto();
    assert!(vm.system().text_auto);
    let t_before_auto = vm.guest_time_ms();
    // Advance until `AutoLine` advances on its own after voice + auto delay.
    let mut reached_third = false;
    for _ in 0..500 {
        run_until_blocked(&mut vm, 500)?;
        if vm
            .scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .revealed_chars
            >= 15
        {
            reached_third = true;
            break;
        }
        let d = vm
            .next_deadline()
            .expect("auto mode must provide finite deadline");
        assert!(d >= vm.guest_time_ms());
        vm.advance_to(d)?;
    }
    assert!(
        reached_third,
        "auto mode should advance past voiced <k> automatically"
    );
    assert!(
        vm.guest_time_ms() >= t_before_auto + 300,
        "auto mode must wait for voice EOF before advancing"
    );

    // 4. Turn off Auto mode, turn on Skip mode WITHOUT `skip_absolute`: unread `ThirdLine` cancels skip!
    vm.toggle_auto();
    vm.set_skip(true);
    // Step/advance so `ThirdLine`'s `<k>` unread checkpoint runs and cancels skip.
    for _ in 0..200 {
        run_until_blocked(&mut vm, 500)?;
        if vm.waiting_for_text_input() {
            break;
        }
        if let Some(d) = vm.next_deadline() {
            vm.advance_to(d)?;
        }
    }
    assert_eq!(
        vm.system().skip,
        0,
        "unread line must cancel skip when !skip_absolute"
    );
    assert!(vm.waiting_for_text_input());

    // Advance past `ThirdLine` -> script sets `$SYSTEM_skip_absolute = true`.
    vm.confirm();
    // Enable skip once `@text002` starts and verify it finishes both `<k>` prompts WITHOUT clicks!
    for _ in 0..200 {
        run_until_blocked(&mut vm, 500)?;
        if vm.system().skip_absolute {
            vm.set_skip(true);
        }
        if vm.position().is_none() {
            break;
        }
        assert!(
            !vm.waiting_for_text_input() || !vm.system().skip_absolute,
            "skip_absolute must bypass unread prompts"
        );
        if let Some(d) = vm.next_deadline() {
            vm.advance_to(d)?;
        }
    }
    assert!(vm.position().is_none());
    Ok(())
}

#[test]
fn set_volume_zero_stops_looping_and_non_looping_sounds_and_wakes_wait_action() -> Result<()> {
    let root = tempdir()?;
    fs::create_dir_all(root.path().join("bgm"))?;
    fs::write(
        root.path().join("bgm/loop.wav"),
        make_tone_wav(44_100, 2000, 10_000),
    )?;

    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    CreateSound(\"bg1\", BGM, \"bgm/loop\");\r\n",
        "    SetLoop(\"bg1\", true);\r\n",
        "    Request(\"bg1\", Play);\r\n",
        "    Wait(100);\r\n",
        "    SetVolume(\"bg1\", 300, 0, NULL);\r\n",
        "    WaitAction(\"bg1\", null);\r\n",
        "    $t_loop_stopped = PassageTime(\"bg1\");\r\n",
        "    CreateSound(\"bg2\", BGM, \"bgm/loop\");\r\n",
        "    Request(\"bg2\", Play);\r\n",
        "    SetVolume(\"bg2\", 250, 0, NULL);\r\n",
        "    WaitAction(\"bg2\", null);\r\n",
        "    CreateSound(\"bg3\", BGM, \"bgm/loop\");\r\n",
        "    SetLoop(\"bg3\", true);\r\n",
        "    Request(\"bg3\", Play);\r\n",
        "    SetVolume(\"bg3\", 0, 0, NULL);\r\n",
        "    WaitAction(\"bg3\", null);\r\n",
        "    $done = 1;\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    run_to_completion(&mut vm, 100)?;

    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    // Exact timing: 100 (Wait) + 300 (bg1 fade) + 250 (bg2 fade, waking before 2000ms EOF!) + 0 (bg3 instant).
    assert_eq!(vm.guest_time_ms(), 650);
    for name in [b"bg1".as_slice(), b"bg2", b"bg3"] {
        let s = vm.scene().unwrap().sounds().get(name).unwrap();
        assert_eq!(s.playback, Playback::Stopped);
        assert_eq!(s.volume, 0);
    }
    Ok(())
}

#[test]
fn string_intrinsic_and_wait_text_bounded_timeout() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetBaseTextInterval(100);\r\n",
        "    $n = 7;\r\n",
        "    $s1 = String($n);\r\n",
        "    $s2 = String(\"%03d\", $n);\r\n",
        "    CreateText(\"t1\", 100, 0, 0, Auto, Auto, \"HelloWorld\");\r\n",
        "    WaitText(\"t1\", 150);\r\n",
        "    $after_bounded = 1;\r\n",
        "    WaitText(\"t1\", null);\r\n",
        "    $after_unbounded = 1;\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    // Step until `$after_bounded` is set and verify `t1` is still revealing!
    for _ in 0..200 {
        run_until_blocked(&mut vm, 500)?;
        if vm.variables.get(b"$after_bounded") == Some(&Value::Number(1.0)) {
            break;
        }
        let d = vm
            .next_deadline()
            .expect("expected bounded WaitText deadline");
        vm.advance_to(d)?;
    }
    assert_eq!(vm.guest_time_ms(), 150);
    assert!(!vm.scene().unwrap().text(b"t1").unwrap().finished);

    // Finish unbounded `WaitText`.
    run_to_completion(&mut vm, 200)?;
    assert_eq!(vm.variables.get(b"$s1"), Some(&Value::Text(b"7".to_vec())));
    assert_eq!(
        vm.variables.get(b"$s2"),
        Some(&Value::Text(b"007".to_vec()))
    );
    assert_eq!(vm.variables.get(b"$n"), Some(&Value::Text(b"7".to_vec())));
    assert_eq!(
        vm.variables.get(b"$after_unbounded"),
        Some(&Value::Number(1.0))
    );
    assert!(vm.scene().unwrap().text(b"t1").unwrap().finished);
    Ok(())
}

#[test]
fn mid_dialogue_snapshot_preserves_text_pixels_voice_font_and_read_map() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    fs::create_dir_all(root.path().join("voice"))?;
    fs::write(
        root.path().join("voice/v1.wav"),
        make_tone_wav(44_100, 1000, 15_000),
    )?;

    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 22, #FFEECC, #112233, 600, AROUND);\r\n",
        "    CreateWindow(\"box10\", 100, 20, 30, 400, 200, false);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "<voice name=\"タクミ\" class=\"タクミ\" src=\"v1\">\r\n",
        "Hello<k>\r\n",
        "AfterSave\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text001\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
        "    $done = 1;\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        vfs.clone(),
        Box::new(HeadlessHost::with_software_audio()),
    );

    // Advance until `<k>` prompt with active voice + revealed `Hello` + line icon.
    for _ in 0..200 {
        run_until_blocked(&mut vm, 500)?;
        if vm.waiting_for_text_input() {
            break;
        }
        let d = vm.next_deadline().expect("expected text deadline");
        vm.advance_to(d)?;
    }
    let before_pixels = vm
        .scene()
        .unwrap()
        .text(b"@text001")
        .unwrap()
        .surface
        .pixels
        .clone();
    let before_font = vm.scene().unwrap().active_font().clone();
    let before_icon = vm.scene().unwrap().text_icon();
    assert!(before_icon.is_some());

    // Save portable JSON snapshot and restore into a brand new VM + SoftwareAudio.
    let snap = vm.save_snapshot()?;
    let json = snap.to_json_bytes()?;
    let parsed = Snapshot::from_json_bytes(&json)?;

    let mut vm2 = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    vm2.restore_snapshot(&parsed)?;

    assert_eq!(vm2.scene().unwrap().active_font(), &before_font);
    assert_eq!(vm2.scene().unwrap().text_icon(), before_icon);
    assert_eq!(
        vm2.scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .surface
            .pixels,
        before_pixels,
        "restored Text surface pixels must match pre-save pixels byte-for-byte"
    );
    assert!(vm2.waiting_for_text_input());
    assert!(
        vm2.scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .voice_audio_active,
        "active dialogue voice must resume after Snapshot restore"
    );

    // Continue from `<k>` to completion.
    vm2.confirm();
    run_to_completion(&mut vm2, 200)?;
    assert_eq!(vm2.variables.get(b"$done"), Some(&Value::Number(1.0)));
    Ok(())
}

#[test]
fn voice_mode_off_double_lt_typo_question_tag_and_punctuation_pauses() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    fs::create_dir_all(root.path().join("voice"))?;
    fs::write(
        root.path().join("voice/v1.wav"),
        make_tone_wav(44_100, 400, 12_000),
    )?;

    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetBaseTextInterval(10);\r\n",
        "    $SYSTEM_voice_enable_list = \"タクミ\";\r\n",
        "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, false);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "<voice name=\"タクミ\" class=\"タクミ\" src=\"v1\" mode=\"off\">\r\n",
        "Silent{\r\n",
        "    Wait(30);\r\n",
        "    $amp_off = SoundAmplitude(\"@text001\", \"タクミ\");\r\n",
        "}\r\n",
        "<<voice name=\"タクミ\" class=\"タクミ\" src=\"v1\">\r\n",
        "Spoken{\r\n",
        "    Wait(30);\r\n",
        "    $amp_on = SoundAmplitude(\"@text001\", \"タクミ\");\r\n",
        "}<?>\r\n",
        "\r\n",
        "KeptPage\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text001\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
        "    CreateText(\"p1\", 100, 0, 0, Auto, Auto, \"A.B,C\");\r\n",
        "    WaitText(\"p1\", null);\r\n",
        "    CreateText(\"p2\", 100, 0, 0, Auto, Auto, \"A&.B&,C\");\r\n",
        "    WaitText(\"p2\", null);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    // Advance through `<PRE>` up to the `<?>` blank-line prompt, record painted pixels, then confirm.
    let mut checked_kept_page = false;
    let mut t_before_p1 = 0u64;
    let mut t_after_p1 = 0u64;
    let mut t_after_p2 = 0u64;
    for _ in 0..1000 {
        run_until_blocked(&mut vm, 500)?;
        if vm.position().is_none() {
            t_after_p2 = vm.guest_time_ms();
            break;
        }
        if vm.scene().unwrap().text(b"p1").is_some() && t_before_p1 == 0 {
            t_before_p1 = vm.guest_time_ms();
        }
        if vm.scene().unwrap().text(b"p2").is_some() && t_after_p1 == 0 {
            t_after_p1 = vm.guest_time_ms();
        }
        if vm.waiting_for_text_input() {
            let before_count = vm
                .scene()
                .unwrap()
                .text(b"@text001")
                .unwrap()
                .surface
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[3] > 0)
                .count();
            vm.confirm();
            run_until_blocked(&mut vm, 500)?;
            // `<?>` suppresses page_clear on the blank-line advance, so previously painted glyphs stay!
            let after_count = vm
                .scene()
                .unwrap()
                .text(b"@text001")
                .unwrap()
                .surface
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[3] > 0)
                .count();
            assert!(
                after_count >= before_count && before_count > 0,
                "<?> must suppress page clear on blank-line advance"
            );
            checked_kept_page = true;
            continue;
        }
        let d = vm.next_deadline().expect("expected deadline");
        vm.advance_to(d)?;
    }

    assert!(checked_kept_page);
    // `mode="off"` must NOT play audio, while `<<voice ...>` still triggers audio playback!
    assert_eq!(vm.variables.get(b"$amp_off"), Some(&Value::Number(0.0)));
    let amp_on = match vm.variables.get(b"$amp_on") {
        Some(Value::Number(v)) => *v,
        other => bail!("unexpected $amp_on: {other:?}"),
    };
    assert!(
        amp_on > 0.0,
        "<<voice> typo tolerance should still play voice"
    );

    // `A.B,C` incurs +100ms (`.`) and +500ms (`,`) pauses = >= 600ms longer than `A&.B&,C`!
    let p1_dur = t_after_p1.saturating_sub(t_before_p1);
    let p2_dur = t_after_p2.saturating_sub(t_after_p1);
    assert!(
        p1_dur >= p2_dur + 550,
        "expected unescaped `.`/`,` ({p1_dur}ms) to pause ~600ms longer than `&.`/`&,` ({p2_dur}ms)"
    );
    Ok(())
}
