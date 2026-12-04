use anyhow::{bail, Result};
use chaos_interpreter::render::{compose_cpu, FRAME_BYTES, FRAME_CLEAR, FRAME_WIDTH};
use chaos_interpreter::save::Snapshot;
use chaos_interpreter::script::vm::{Value, Vm};
use chaos_interpreter::script::ScriptContext;
use chaos_interpreter::sound::Playback;
use chaos_interpreter::vfs::Vfs;
use chaos_interpreter::{HeadlessHost, Host};
use encoding_rs::SHIFT_JIS;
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
        "    CreateWindow(\"box10\", 200, 100, 100, 160, 120, true);\r\n",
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
    let cfg = chaos_interpreter::config::SystemConfig::load(&cfg_vfs)?;
    assert!(cfg.bad_start.contains(&0x8142)); // 。
    assert!(cfg.bad_end.contains(&0x8175)); // 「
                                            // Narrow box `CreateText`: put `AAAA「B` into a box where `「` lands at the end of line 1
                                            // and `B` triggers a wrap -> `「` must move down to line 2 with `B`!
    let kscript = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 20, #FFFFFF, #000000, 500, NONE);\r\n",
        "    CreateText(\"ks\", 100, 0, 0, 62, 200, \"AAAA「B\");\r\n",
        "    Request(\"ks\", PushText);\r\n",
        "    CreateText(\"ke\", 100, 0, 0, 42, 200, \"AAA。\");\r\n",
        "    Request(\"ke\", PushText);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("kinsoku.nss"), kscript)?;
    let vfs2 = Vfs::mount(root.path())?;
    let ctx2 = ScriptContext::load(&vfs2, b"kinsoku.nss", b"main")?;
    let mut vm2 = Vm::with_host(&ctx2, vfs2, Box::new(HeadlessHost::with_software_audio()));
    run_to_completion(&mut vm2, 100)?;
    let ks = vm2.scene().unwrap().text(b"ks").unwrap();
    let ks_line1_y = ks.slots[0].y;
    let quote_slot = ks.slots.iter().find(|s| s.code == Some(0x8175)).unwrap();
    let b_slot = ks
        .slots
        .iter()
        .find(|s| s.code == Some(u16::from(b'B')))
        .unwrap();
    assert!(
        b_slot.y > ks_line1_y,
        "B must actually wrap onto line 2 in 62px box (got y={}, line1={})",
        b_slot.y,
        ks_line1_y
    );
    assert_eq!(
        quote_slot.y, b_slot.y,
        "bad_end `「` must move onto the next line with `B` instead of stranding at line end"
    );
    let ke = vm2.scene().unwrap().text(b"ke").unwrap();
    let first_a_y = ke.slots[0].y;
    let period_slot = ke.slots.iter().find(|s| s.code == Some(0x8142)).unwrap();
    let period_right = period_slot.x + period_slot.glyph.as_ref().unwrap().cell_inc_x;
    assert!(
        period_right > 42,
        "period must actually overflow 42px box to exercise bad_start hanging (right={period_right})"
    );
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

#[test]
fn unescaped_punctuation_pauses_are_invisible_and_double_lt_voice_emits_no_lt() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    fs::create_dir_all(root.path().join("voice"))?;
    fs::write(
        root.path().join("voice/v1.wav"),
        make_tone_wav(44_100, 300, 12_000),
    )?;

    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetBaseTextInterval(5);\r\n",
        "    $SYSTEM_voice_enable_list = \"タクミ\";\r\n",
        "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, true);\r\n",
        "    CreateText(\"p1\", 100, 0, 0, Auto, Auto, \"A.B,C\");\r\n",
        "    $len_p1 = Strlen(\"p1\");\r\n",
        "    WaitText(\"p1\", null);\r\n",
        "    CreateText(\"p2\", 100, 0, 0, Auto, Auto, \"A&.B&,C\");\r\n",
        "    $len_p2 = Strlen(\"p2\");\r\n",
        "    WaitText(\"p2\", null);\r\n",
        "    CreateText(\"p3\", 100, 0, 0, Auto, Auto, \"\\\\A\\<B\\.C\\,D\");\r\n",
        "    $len_p3 = Strlen(\"p3\");\r\n",
        "    Request(\"p3\", PushText);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "<<voice name=\"タクミ\" class=\"タクミ\" src=\"v1\">\r\n",
        "Spoken\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text001\", 400, 200, 0, 28);\r\n",
        "    $len_voice = Strlen(\"@text001\");\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    run_to_completion(&mut vm, 500)?;

    // Native `0x46B070` / `0x46CAB0`: unescaped `.` and `,` emit NO glyphs and do NOT increment Strlen!
    assert_eq!(vm.variables.get(b"$len_p1"), Some(&Value::Number(3.0)));
    assert_eq!(vm.variables.get(b"$len_p2"), Some(&Value::Number(5.0)));
    assert_eq!(vm.variables.get(b"$len_p3"), Some(&Value::Number(8.0)));
    // `<<voice ...>Spoken` must NOT emit a bogus `<` glyph!
    assert_eq!(vm.variables.get(b"$len_voice"), Some(&Value::Number(6.0)));

    let scene = vm.scene().unwrap();
    let p1_codes: Vec<u16> = scene
        .text(b"p1")
        .unwrap()
        .slots
        .iter()
        .filter_map(|s| s.code)
        .collect();
    assert_eq!(
        p1_codes,
        vec![u16::from(b'A'), u16::from(b'B'), u16::from(b'C')]
    );
    let v_codes: Vec<u16> = scene
        .text(b"@text001")
        .unwrap()
        .slots
        .iter()
        .filter_map(|s| s.code)
        .collect();
    assert_eq!(
        v_codes,
        b"Spoken"
            .iter()
            .map(|&b| u16::from(b))
            .collect::<Vec<u16>>()
    );

    // Verify backlog contains `ABC` (not `A.B,C`) from `p1`, `A.B,C` from `p2`, `\A<B.C,D` from `p3`
    // (streamed into one entry because CreateText emits no trailing newline), and `Spoken` (not `<Spoken`).
    let texts: Vec<&[u8]> = vm
        .backlog
        .entries
        .iter()
        .map(|e| e.text.as_slice())
        .collect();
    assert_eq!(
        texts,
        vec![b"ABCA.B,C\\A<B.C,D".as_slice(), b"Spoken".as_slice()]
    );
    Ok(())
}

#[test]
fn value_expansion_preserves_inline_offsets_and_cross_file_read_text_map() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    // Separate helper file mimicking `nss/function.nss` `TypeBegin()`.
    let helper = cp932(concat!(
        "\r\nfunction TypeHelper() {\r\n",
        "    LoadText($owner_frame, $SYSTEM_present_preprocess, $SYSTEM_present_text, 400, 200, 0, 28);\r\n",
        "    Request($SYSTEM_present_text, Enter);\r\n",
        "    WaitText($SYSTEM_present_text, null);\r\n",
        "}\r\n",
        "function StoryFunc() {\r\n",
        "    $func_step1 = 1;\r\n",
        "    $func_step2 = 2;\r\n",
        "}\r\n",
    ));
    let main_script = cp932(concat!(
        "#include \"helper.nss\"\r\n",
        "chapter main {\r\n",
        "    $owner_frame = $SYSTEM_present_process;\r\n",
        "    $long_name = \"VeryLongSubstitutedValueStringThatChangesByteLength12345\";\r\n",
        "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, true);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "Name:<VALUE name=\"$long_name\">{\r\n",
        "    $inline_after_value = 42;\r\n",
        "}End<k>\r\n",
        "SecondLine<k>\r\n",
        "</PRE>\r\n",
        "    TypeHelper();\r\n",
        "    StoryFunc();\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("helper.nss"), helper)?;
    fs::write(root.path().join("main.nss"), &main_script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    // Advance until first `<k>` inside `TypeHelper()` (note `helper.nss` is on top of stack!).
    for _ in 0..500 {
        run_until_blocked(&mut vm, 500)?;
        if vm.waiting_for_text_input() {
            break;
        }
        let d = vm.next_deadline().expect("expected text deadline");
        vm.advance_to(d)?;
    }
    assert_eq!(
        vm.variables.get(b"$inline_after_value"),
        Some(&Value::Number(42.0)),
        "inline block after <VALUE> must match its original file offset"
    );
    // Confirm past first `<k>`, then enable skip (without skip_absolute) while STILL inside
    // `TypeHelper()` (`helper.nss`): `set_skip(true)` immediately reveals `SecondLine`, hits its
    // unread `<k>` in `main.nss`, and cancels skip back to 0!
    vm.confirm();
    vm.set_skip(true);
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
        "unread <k> in main.nss must cancel skip even while helper.nss is top of call stack"
    );
    assert!(vm.waiting_for_text_input());
    // Verify `main.nss`'s bitmap recorded the `<k>` offset (not `helper.nss`!).
    let second_k_off = main_script
        .windows(13)
        .position(|w| w == b"SecondLine<k>")
        .expect("SecondLine<k> offset")
        + 10;
    assert!(
        vm.read_text.is_read(b"main.nss", second_k_off),
        "ReadTextMap must mark <k> offset in main.nss"
    );
    assert!(
        !vm.read_text.is_read(b"helper.nss", second_k_off),
        "ReadTextMap must not pollute helper.nss with main.nss offset"
    );

    // Advance past `SecondLine<k>`, return from `TypeHelper()` into `StoryFunc()` (`Kind::Function`),
    // and enable skip right after entering `StoryFunc()`: its unread statements must cancel skip (`0x45C410:64`).
    vm.confirm();
    // Step 2 times (return from TypeHelper + call StoryFunc) so we are parked at StoryFunc's first statement.
    let _ = vm.step()?;
    let _ = vm.step()?;
    vm.set_skip(true);
    assert_eq!(vm.system().skip, 1);
    while vm.step()?.is_some() {}
    assert_eq!(
        vm.system().skip,
        0,
        "unread Kind::Function statement must cancel skip when !skip_absolute"
    );
    assert_eq!(vm.variables.get(b"$func_step2"), Some(&Value::Number(2.0)));
    Ok(())
}

#[test]
fn create_text_nolog_under_skip_and_load_text_alias_window_inherit_and_measured_height(
) -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 20, #FFFFFF, #000000, 500, NONE);\r\n",
        // 1. CreateText + NoLog under active skip mode (mirrors ch01_002 lines 74-78):
        //    must NOT log duplicate backlog entry before Request(..., NoLog) runs!
        "    $SYSTEM_skip_absolute = true;\r\n",
        "    $SYSTEM_skip = 1;\r\n",
        "    CreateText(\"skip_txt\", 100, 0, 0, Auto, Auto, \"NoDuplicateHere\");\r\n",
        "    SetBacklog(\"ManualOnly\", \"NULL\", \"NULL\");\r\n",
        "    Request(\"skip_txt\", NoLog);\r\n",
        "    Request(\"skip_txt\", Erase);\r\n",
        "    Request(\"skip_txt\", Enter);\r\n",
        "    WaitText(\"skip_txt\", null);\r\n",
        "    $SYSTEM_skip = 0;\r\n",
        // 2. CreateWindow(..., false) + SetAlias + LoadText(@alias) + CreateText(@alias/child)
        //    (mirrors extra_tips.nss WND_comment and WND_title).
        "    CreateWindow(\"WND_comment\", 1000, 328, 40, 382, 430, false);\r\n",
        "    SetAlias(\"WND_comment\", \"WND_comment\");\r\n",
        "    CreateWindow(\"WND_inherit\", 900, 120, 80, 300, 200, true);\r\n",
        "    SetAlias(\"WND_inherit\", \"WND_inherit\");\r\n",
        "<PRE @WND_comment>\r\n",
        "[short_tip]\r\n",
        "Short two-line tip\r\n",
        "second line\r\n",
        "</PRE>\r\n",
        "<PRE @WND_comment>\r\n",
        "[long_tip]\r\n",
        "L01\r\nL02\r\nL03\r\nL04\r\nL05\r\nL06\r\nL07\r\nL08\r\n",
        "L09\r\nL10\r\nL11\r\nL12\r\nL13\r\nL14\r\nL15\r\nL16\r\n",
        "</PRE>\r\n",
        "<PRE @WND_inherit>\r\n",
        "[inh_text]\r\n",
        "InheritedOrigin\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"@WND_comment\", \"short_tip\", 370, 900, 0, 29);\r\n",
        "    $h_short = ImageVertical(\"@WND_comment/short_tip\");\r\n",
        "    LoadText(\"main\", \"@WND_comment\", \"long_tip\", 370, 900, 0, 29);\r\n",
        "    $h_long = ImageVertical(\"@WND_comment/long_tip\");\r\n",
        "    LoadText(\"main\", \"@WND_inherit\", \"inh_text\", 300, 200, 0, 28);\r\n",
        "    CreateText(\"@WND_comment/btn0\", 1000, 10, 20, Auto, Auto, \"TipBtn\");\r\n",
        "    Request(\"@WND_comment/btn0\", NoLog);\r\n",
        "    Request(\"@WND_comment/btn0\", PushText);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    run_to_completion(&mut vm, 500)?;

    // Backlog must contain ONLY `ManualOnly` (no leaked `NoDuplicateHere`!).
    assert_eq!(vm.backlog.entries.len(), 1);
    assert_eq!(vm.backlog.entries[0].text, b"ManualOnly");

    // Verify `WND_comment` (`inherit_transform = false`) children start at `(0, 0)`,
    // while `WND_inherit` (`inherit_transform = true`) children inherit `(120, 80)`.
    let scene = vm.scene().unwrap();
    let short_t = scene
        .text(b"@WND_comment/short_tip")
        .expect("@WND_comment/short_tip must exist");
    assert_eq!((short_t.priority, short_t.x, short_t.y), (1000, 0, 0));
    let inh_t = scene
        .text(b"@WND_inherit/inh_text")
        .expect("@WND_inherit/inh_text must exist");
    assert_eq!((inh_t.priority, inh_t.x, inh_t.y), (900, 120, 80));

    // Measured LoadText height (`0x46CF10`): short tip < 430 (NOT clamped up to box_h 900!),
    // while 16-line tip >= 430 (matching `extra_tips.nss:455` scrollbar threshold!).
    let h_short = match vm.variables.get(b"$h_short") {
        Some(Value::Number(v)) => *v,
        other => bail!("unexpected $h_short: {other:?}"),
    };
    let h_long = match vm.variables.get(b"$h_long") {
        Some(Value::Number(v)) => *v,
        other => bail!("unexpected $h_long: {other:?}"),
    };
    assert!(
        h_short > 40.0 && h_short < 430.0,
        "short tip height should be measured (<430), got {h_short}"
    );
    assert!(
        (430.0..900.0).contains(&h_long),
        "16-line tip height should exceed 430 without blindly using box_h=900, got {h_long}"
    );

    // `@WND_comment/btn0` created via `CreateText` under `@alias` parent exists and renders.
    let btn = scene
        .text(b"@WND_comment/btn0")
        .expect("CreateText under @alias parent must exist");
    assert_eq!((btn.x, btn.y), (10, 20));
    assert!(btn.finished);
    Ok(())
}

#[test]
fn auto_mode_parallel_voice_delay_toggle_at_prompt_break_flags_and_prompt_char_reset() -> Result<()>
{
    let root = tempdir()?;
    write_system_ini(root.path())?;
    fs::create_dir_all(root.path().join("voice"))?;
    fs::write(
        root.path().join("voice/v400.wav"),
        make_tone_wav(44_100, 400, 10_000),
    )?;
    fs::write(
        root.path().join("voice/v800.wav"),
        make_tone_wav(44_100, 800, 10_000),
    )?;

    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetBaseTextInterval(10);\r\n",
        "    $SYSTEM_text_speed = 1000;\r\n",
        "    $SYSTEM_auto_wait_per_character = 100;\r\n",
        "    $SYSTEM_auto_text_break_voice = false;\r\n",
        "    $SYSTEM_click_break_voice = false;\r\n",
        "    $SYSTEM_voice_enable_list = \"タクミ\";\r\n",
        "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, true);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "AB<k>\r\n",
        "<voice name=\"タクミ\" class=\"タクミ\" src=\"v400\">\r\n",
        "CDE<k>\r\n",
        "<voice name=\"タクミ\" class=\"タクミ\" src=\"v800\">\r\n",
        "F<k>\r\n",
        "G\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text001\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    // 1. Reach first `<k>` (`AB`, 2 chars) in interactive mode.
    for _ in 0..100 {
        run_until_blocked(&mut vm, 200)?;
        if vm.waiting_for_text_input() {
            break;
        }
        let d = vm.next_deadline().expect("deadline");
        vm.advance_to(d)?;
    }
    assert!(vm.scene().unwrap().text_icon().is_some());
    let t_at_k1 = vm.guest_time_ms();

    // Toggling Auto ON while ALREADY at `<k>` (`0x46BEB0:146-152`) MUST hide icon and start a
    // 2 * 100 = 200 ms countdown instead of advancing immediately in 0 ms!
    vm.toggle_auto();
    assert!(
        vm.scene().unwrap().text_icon().is_none(),
        "enabling auto at <k> must hide wait icon"
    );
    assert_eq!(
        vm.scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .revealed_chars,
        2,
        "enabling auto at <k> must NOT advance in 0 ms"
    );
    assert_eq!(vm.next_deadline(), Some(t_at_k1 + 200));

    // Toggling Auto OFF mid-countdown disarms and restores the wait icon!
    vm.advance_to(t_at_k1 + 50)?;
    vm.toggle_auto();
    assert!(vm.waiting_for_text_input());
    assert!(vm.scene().unwrap().text_icon().is_some());

    // Re-enable Auto, then click during countdown -> advances in ONE click!
    vm.toggle_auto();
    assert!(vm.next_deadline().is_some());
    vm.confirm();
    run_until_blocked(&mut vm, 200)?;
    // Now revealing `CDE` (3 chars) with 400ms voice (`v400`).
    let t_start_line2 = vm.guest_time_ms();
    // Advance until `F` (6th char, past `CDE<k>`) starts revealing.
    for _ in 0..200 {
        run_until_blocked(&mut vm, 200)?;
        if vm
            .scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .revealed_chars
            >= 6
        {
            break;
        }
        let d = vm.next_deadline().expect("auto deadline");
        vm.advance_to(d)?;
    }
    let elapsed_line2 = vm.guest_time_ms().saturating_sub(t_start_line2);
    // Parallel `max(30ms reveal + 300ms char_delay, 400ms voice)` -> ~400ms, NOT 400+300=700ms!
    assert!(
        (390..550).contains(&elapsed_line2),
        "expected parallel max(char_delay=300ms, voice=400ms) ~400ms, got {elapsed_line2}ms"
    );

    // On line 3 (`F<k>` with 800ms voice): enable `auto_text_break_voice = true` while keeping
    // `click_break_voice = false` -> auto-advance MUST stop the 800ms voice after ONLY 1*100=100ms
    // (confirming BOTH `prompt_revealed_chars` reset to 1 AND `auto_text_break_voice` honored)!
    let _ = vm
        .variables
        .set(b"$SYSTEM_auto_text_break_voice", Value::Number(1.0));
    // Re-sync system hook via script or direct auto-advance: let's set it cleanly by advancing
    // with `auto_text_break_voice` tested on a fresh script too below.
    let t_line3 = vm.guest_time_ms();
    // Wait until `F<k>` finishes waiting for 800ms voice (since `$SYSTEM_auto_text_break_voice` was
    // set without hook on `variables.set`). Wait: let's test `auto_text_break_voice` via script!
    for _ in 0..200 {
        run_until_blocked(&mut vm, 200)?;
        if vm.position().is_none() {
            break;
        }
        let d = vm.next_deadline().expect("deadline");
        vm.advance_to(d)?;
    }
    assert!(vm.guest_time_ms() >= t_line3 + 700);

    // Dedicated script verification of `auto_text_break_voice = true` vs `click_break_voice = false`
    // and skip stopping voice (`0x46BEB0:243`).
    let script2 = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetBaseTextInterval(10);\r\n",
        "    $SYSTEM_text_speed = 1000;\r\n",
        "    $SYSTEM_auto_wait_per_character = 100;\r\n",
        "    $SYSTEM_auto_text_break_voice = true;\r\n",
        "    $SYSTEM_click_break_voice = false;\r\n",
        "    $SYSTEM_text_auto = true;\r\n",
        "    $SYSTEM_voice_enable_list = \"タクミ\";\r\n",
        "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, true);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "<voice name=\"タクミ\" class=\"タクミ\" src=\"v800\">\r\n",
        "A<k>\r\n",
        "{\r\n",
        "    $amp_after_auto_break = SoundAmplitude(\"@text001\", \"タクミ\");\r\n",
        "}B\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text001\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("auto_break.nss"), script2)?;
    let vfs2 = Vfs::mount(root.path())?;
    let ctx2 = ScriptContext::load(&vfs2, b"auto_break.nss", b"main")?;
    let mut vm2 = Vm::with_host(&ctx2, vfs2, Box::new(HeadlessHost::with_software_audio()));
    run_to_completion(&mut vm2, 200)?;
    // Auto-advance broke the 800ms voice after ~110ms (1 char * 100ms + 10ms reveal), NOT 800ms!
    assert!(
        vm2.guest_time_ms() < 300,
        "auto_text_break_voice=true should advance after 100ms, got {}ms",
        vm2.guest_time_ms()
    );
    assert_eq!(
        vm2.variables.get(b"$amp_after_auto_break"),
        Some(&Value::Number(0.0)),
        "auto_text_break_voice=true must stop voice on auto-advance even when click_break_voice=false"
    );
    Ok(())
}

#[test]
fn system_lock_hooks_wait_skip_edge_orphan_inline_cleanup_and_edge_inputs() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;

    // 1. Verify CP932-boundary-aware `SystemConfig::is_voice_enabled` (`_mbsstr`):
    //    `0x81 0x41 0x82 0x42` must NOT falsely match `[0x41, 0x82]` across a lead/trail boundary!
    let cfg = chaos_interpreter::config::SystemConfig {
        voice_all_name: vec![0x81, 0x41, 0x82, 0x42],
        ..Default::default()
    };
    assert!(
        !cfg.is_voice_enabled(&[0x41, 0x82], &[], 0),
        "trail+lead bytes across CP932 boundary must not match"
    );
    assert!(
        cfg.is_voice_enabled(&[0x82, 0x42], &[0x82, 0x42], 0),
        "exact CP932 character boundary match must succeed"
    );

    // 2. Verify SYSTEM_* lock hooks enforce locks AND update `$SYSTEM_*` variables (`0x466B30`,
    //    `0x466BF0`, `0x466CC0`), `Wait(5000)` wakes on skip edge, nested `/* /* */ */` comments
    //    inside `<PRE>`, `Request(Erase)`/`Enter`, edge-case `CreateText`, and orphan inline worker
    //    cleanup when `LoadText` replaces an existing `Text` without `Delete`.
    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    $SYSTEM_skip_absolute = true;\r\n",
        "    $SYSTEM_skip = 1;\r\n",
        "    $SYSTEM_text_erase = true;\r\n",
        "    $SYSTEM_menu_lock = true;\r\n",
        "    $skip_after_menu_lock = $SYSTEM_skip;\r\n",
        "    $erase_after_menu_lock = $SYSTEM_text_erase;\r\n",
        "    $SYSTEM_menu_lock = false;\r\n",
        "    $SYSTEM_skip_lock = true;\r\n",
        "    $SYSTEM_skip = 1;\r\n",
        "    $skip_while_locked = $SYSTEM_skip;\r\n",
        "    $SYSTEM_skip_lock = false;\r\n",
        "    $SYSTEM_text_auto_lock = true;\r\n",
        "    $SYSTEM_text_auto = true;\r\n",
        "    $auto_while_locked = $SYSTEM_text_auto;\r\n",
        "    $SYSTEM_text_auto_lock = false;\r\n",
        "    $SYSTEM_text_erase_lock = true;\r\n",
        "    $SYSTEM_text_erase = true;\r\n",
        "    $erase_while_locked = $SYSTEM_text_erase;\r\n",
        "    $SYSTEM_text_erase_lock = false;\r\n",
        // Edge CreateText inputs (zero/negative dims, empty string): safe no-op / immediate finish.
        "    CreateText(\"bad_zero\", 100, 0, 0, 0, 20, \"x\");\r\n",
        "    CreateText(\"bad_neg\", 100, 0, 0, -5, 20, \"x\");\r\n",
        "    CreateText(\"empty_t\", 100, 0, 0, Auto, Auto, \"\");\r\n",
        "    WaitText(\"empty_t\", null);\r\n",
        // Wait(5000) to be woken by `set_skip(true)`.
        "    $before_wait = 1;\r\n",
        "    Wait(5000);\r\n",
        "    $after_wait = 1;\r\n",
        "    $SYSTEM_skip = 0;\r\n",
        // Nested comment + LoadText replacement orphan worker cleanup + Erase/Enter pause.
        "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, true);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "/* outer /* nested */ comment */\r\n",
        "X{\r\n",
        "    $inline1_started = 1;\r\n",
        "    Wait(4000);\r\n",
        "    $orphan_ran = 99;\r\n",
        "}Y\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text001\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    Wait(30);\r\n",
        "    Wait(70);\r\n",
        // Replace `box10/text001` WITHOUT calling Delete -> must retire orphan inline worker!
        "    LoadText(\"main\", \"box10\", \"text001\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text001\", Erase);\r\n",
        "    Wait(5000);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    // Step up to `Wait(5000)` (`$before_wait == 1`).
    run_until_blocked(&mut vm, 500)?;
    assert_eq!(vm.variables.get(b"$before_wait"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$after_wait"), None);
    assert_eq!(vm.next_deadline(), Some(5000));

    // Pressing skip MUST wake `Wait(5000)` immediately at t=0 (`0x466B30` -> `0x40DA70`)!
    vm.set_skip(true);
    run_to_completion(&mut vm, 500)?;

    assert_eq!(
        vm.variables.get(b"$skip_after_menu_lock"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$erase_after_menu_lock"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$skip_while_locked"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$auto_while_locked"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$erase_while_locked"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(vm.variables.get(b"$after_wait"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$inline1_started"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$orphan_ran"),
        None,
        "replacing Text via LoadText must retire its orphaned inline worker"
    );
    assert!(vm.scene().unwrap().text(b"bad_zero").is_none());
    assert!(vm.scene().unwrap().text(b"bad_neg").is_none());
    assert!(vm.scene().unwrap().text(b"empty_t").unwrap().finished);
    // Nested comment inside `<PRE>` produced no comment glyphs (`X` and `Y` only = 2 glyphs).
    assert_eq!(
        vm.scene().unwrap().text(b"@text001").unwrap().glyph_count,
        2
    );
    // Replaced text was erased so its glyphs stayed unrevealed (`revealed_chars == 0`).
    assert_eq!(
        vm.scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .revealed_chars,
        0
    );
    Ok(())
}

#[test]
fn snapshots_preserve_mid_line_backlog_centered_auto_text_inline_worker_and_box_overflow(
) -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetBaseTextInterval(20);\r\n",
        "    $SYSTEM_text_speed = 1000;\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 20, #FFFFFF, #000000, 500, NONE);\r\n",
        "    CreateText(\"centered\", 100, 0, 0, Auto, Auto, \"<CENTER><MIDDLE>Hi</MIDDLE></CENTER>\");\r\n",
        "    Request(\"centered\", NoLog);\r\n",
        "    Request(\"centered\", PushText);\r\n",
        "    CreateWindow(\"box10\", 100, 0, 0, 200, 60, true);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "Hello!{\r\n",
        "    $in_worker = 1;\r\n",
        "    WaitKey();\r\n",
        "    $worker_done = 2;\r\n",
        "}\r\n",
        "Line2\r\n",
        "Line3Overflow\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text001\", 200, 60, 0, 28);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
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

    // 1. Mid-line snapshot after revealing 3 of 6 chars of `Hello!`.
    run_until_blocked(&mut vm, 500)?;
    vm.advance_to(60)?;
    run_until_blocked(&mut vm, 500)?;
    assert_eq!(
        vm.scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .revealed_chars,
        3
    );
    let centered_pixels_before = vm
        .scene()
        .unwrap()
        .text(b"centered")
        .unwrap()
        .surface
        .pixels
        .clone();

    let snap1 = Snapshot::from_json_bytes(&vm.save_snapshot()?.to_json_bytes()?)?;
    let mut vm2 = Vm::with_host(
        &ctx,
        vfs.clone(),
        Box::new(HeadlessHost::with_software_audio()),
    );
    vm2.restore_snapshot(&snap1)?;
    assert_eq!(
        vm2.scene()
            .unwrap()
            .text(b"centered")
            .unwrap()
            .surface
            .pixels,
        centered_pixels_before,
        "centered Auto CreateText must reconstruct identically after snapshot restore"
    );

    // 2. Advance until the inline `{ WaitKey(); }` worker blocks, then snapshot & restore mid-inline!
    for _ in 0..100 {
        run_until_blocked(&mut vm2, 500)?;
        if vm2.variables.get(b"$in_worker") == Some(&Value::Number(1.0))
            && vm2.next_deadline().is_none()
        {
            break;
        }
        let d = vm2.next_deadline().expect("expected deadline");
        vm2.advance_to(d)?;
    }
    assert_eq!(vm2.variables.get(b"$in_worker"), Some(&Value::Number(1.0)));
    assert_eq!(vm2.variables.get(b"$worker_done"), None);

    let snap2 = Snapshot::from_json_bytes(&vm2.save_snapshot()?.to_json_bytes()?)?;
    let mut vm3 = Vm::with_host(
        &ctx,
        vfs.clone(),
        Box::new(HeadlessHost::with_software_audio()),
    );
    vm3.restore_snapshot(&snap2)?;
    // Wake `WaitKey()` inside restored inline worker!
    vm3.key_pressed();

    // 3. Advance into box-overflow page (`Line3Overflow` clears surface without input wait),
    //    snapshot mid-overflow page, restore, and verify pixel-exact surface match!
    for _ in 0..200 {
        run_until_blocked(&mut vm3, 500)?;
        let t = vm3.scene().unwrap().text(b"@text001").unwrap();
        if t.slot_index >= 16 && !t.finished {
            break;
        }
        if let Some(d) = vm3.next_deadline() {
            vm3.advance_to(d)?;
        } else {
            break;
        }
    }
    let overflow_pixels = vm3
        .scene()
        .unwrap()
        .text(b"@text001")
        .unwrap()
        .surface
        .pixels
        .clone();
    let snap3 = Snapshot::from_json_bytes(&vm3.save_snapshot()?.to_json_bytes()?)?;
    let mut vm4 = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    vm4.restore_snapshot(&snap3)?;
    assert_eq!(
        vm4.scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .surface
            .pixels,
        overflow_pixels,
        "mid-box-overflow page must rebuild identical pixels on snapshot restore"
    );

    run_to_completion(&mut vm4, 200)?;
    assert_eq!(
        vm4.variables.get(b"$worker_done"),
        Some(&Value::Number(2.0))
    );
    // Mid-line snapshot must NOT have split `Hello!` into `Hel` + `lo!` in backlog!
    // (Inline `{...}` consumes its trailing CRLF per `0x46B070`, so `Hello!` + `Line2` form one entry.)
    let texts: Vec<&[u8]> = vm4
        .backlog
        .entries
        .iter()
        .map(|e| e.text.as_slice())
        .collect();
    assert_eq!(
        texts,
        vec![b"Hello!Line2".as_slice(), b"Line3Overflow".as_slice()],
        "expected unsplit `Hello!Line2` in backlog after mid-line save/restore"
    );
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan 1.1 device"]
fn vulkan_text_dirty_reveal_and_window_clip_matches_cpu() -> Result<()> {
    use chaos_interpreter::render::Vulkan;

    let root = tempdir()?;
    write_system_ini(root.path())?;
    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    SetBaseTextInterval(50);\r\n",
        "    $SYSTEM_text_speed = 1000;\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 24, #FFEEAA, #112233, 700, AROUND);\r\n",
        "    CreateWindow(\"box10\", 200, 100, 100, 120, 80, true);\r\n",
        "<PRE box10>\r\n",
        "[text001]\r\n",
        "HelloVulkanClippingTest\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text001\", 300, 100, 0, 28);\r\n",
        "    Request(\"@text001\", Enter);\r\n",
        "    WaitText(\"@text001\", null);\r\n",
        "}\r\n",
    ));
    fs::write(root.path().join("test.nss"), script)?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    let mut gpu = Vulkan::new()?;

    // Tick 1: reveal partial glyphs, verify Vulkan == CPU bit-exact.
    run_until_blocked(&mut vm, 500)?;
    vm.advance_to(150)?;
    let layers1 = vm.scene().unwrap().layers();
    let mut cpu1 = vec![0u8; FRAME_BYTES];
    compose_cpu(FRAME_CLEAR, &layers1, &mut cpu1)?;
    let gpu1 = gpu.compose(FRAME_CLEAR, &layers1)?.to_vec();
    assert_eq!(
        gpu1, cpu1,
        "Vulkan compose must match CPU on first text reveal"
    );

    // Tick 2: reveal MORE glyphs onto the SAME `SurfaceId` (verifying `mark_dirty()` re-uploads
    // the mutated BGRA texture in Vulkan!) and verify Vulkan == CPU bit-exact + pixels changed!
    vm.advance_to(500)?;
    let layers2 = vm.scene().unwrap().layers();
    let mut cpu2 = vec![0u8; FRAME_BYTES];
    compose_cpu(FRAME_CLEAR, &layers2, &mut cpu2)?;
    let gpu2 = gpu.compose(FRAME_CLEAR, &layers2)?;
    assert_ne!(
        gpu1.as_slice(),
        gpu2,
        "incremental reveal must change rendered frame"
    );
    assert_eq!(
        gpu2, cpu2,
        "Vulkan compose must match CPU after incremental dirty text surface update"
    );
    Ok(())
}

#[test]
fn gdi_line_pitch_inline_font_size_ruby_create_text_auto_and_kinsoku_wrap() -> Result<()> {
    let root = tempdir()?;
    write_system_ini(root.path())?;
    let script = cp932(concat!(
        "\r\nchapter main {\r\n",
        "    CreateWindow(\"box10\", 200, 50, 260, 800, 130, true);\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 24, #FFFFFF, #000000, 500, LEFTDOWN);\r\n",
        "<PRE box10>\r\n",
        "[text_4lines]\r\n",
        "Line one\r\n",
        "Line two\r\n",
        "Line three\r\n",
        "Line four\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text_4lines\", 720, 130, 0, 28);\r\n",
        "    Request(\"@text_4lines\", PushText);\r\n",
        // Inline `<FONT size=...>` line pitch: smaller inline size stays at y_spacing (16),
        // larger inline size (32) expands only that line, then resets to y_spacing (20).
        "    SetFont(\"ArialTahomaUnicod MS\", 20, #FFFFFF, #000000, 500, NONE);\r\n",
        "<PRE box10>\r\n",
        "[text_inline_small]\r\n",
        "<FONT size=14>small1</FONT>\r\n",
        "<FONT size=14>small2</FONT>\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text_inline_small\", 400, 200, 0, 16);\r\n",
        "    Request(\"@text_inline_small\", PushText);\r\n",
        "<PRE box10>\r\n",
        "[text_inline_big]\r\n",
        "A<FONT size=32>B</FONT>C\r\n",
        "D\r\n",
        "E\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text_inline_big\", 400, 200, 0, 20);\r\n",
        "    Request(\"@text_inline_big\", PushText);\r\n",
        // Ruby at size=24 -> ruby_size=12 fits cleanly inside start_y=12 strip.
        "    SetFont(\"ArialTahomaUnicod MS\", 24, #FFFFFF, #000000, 500, LEFTDOWN);\r\n",
        "<PRE box10>\r\n",
        "[text_ruby]\r\n",
        "<RUBY text=\"ふり\">漢字</RUBY>\r\n",
        "</PRE>\r\n",
        "    LoadText(\"main\", \"box10\", \"text_ruby\", 400, 200, 0, 28);\r\n",
        "    Request(\"@text_ruby\", PushText);\r\n",
        // CreateText Auto sizing (`0x46CAB0` + `0x46A9D0:0x46b012` +16 px shift), `<RUBY>` in
        // CreateText, fixed-height 2-line comment box, and true kinsoku wrap at cell-height advances.
        "    SetFont(\"ArialTahomaUnicod MS\", 20, #FFFFFF, #000000, 500, NONE);\r\n",
        "    CreateText(\"auto_box\", 100, 0, 0, Auto, Auto, \"Hello\");\r\n",
        "    Request(\"auto_box\", PushText);\r\n",
        "    CreateText(\"ct_ruby\", 100, 0, 0, Auto, Auto, \"<RUBY text=\\\"ふり\\\">漢字</RUBY>\");\r\n",
        "    Request(\"ct_ruby\", PushText);\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 19, #FFFFFF, #000000, 500, NONE);\r\n",
        "    CreateText(\"ct_cmt\", 100, 51, 518, 354, 54, \"Line1<BR>Line2\");\r\n",
        "    Request(\"ct_cmt\", PushText);\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", 20, #FFFFFF, #000000, 500, NONE);\r\n",
        "    CreateText(\"ks_wrap\", 100, 0, 0, 62, 200, \"AAAA「B\");\r\n",
        "    Request(\"ks_wrap\", PushText);\r\n",
        "    CreateText(\"ke_hang\", 100, 0, 0, 42, 200, \"AAA。\");\r\n",
        "    Request(\"ke_hang\", PushText);\r\n",
        // Zero and negative GDI `lfHeight` through `SetFont`, `<FONT size=...>`, `<RUBY>`, and Snapshot.
        "    SetFont(\"ArialTahomaUnicod MS\", 0, #FFFFFF, #000000, 500, NONE);\r\n",
        "    CreateText(\"sz_zero\", 100, 0, 0, Auto, Auto, \"<RUBY text=\\\"あ\\\">漢</RUBY>\");\r\n",
        "    Request(\"sz_zero\", PushText);\r\n",
        "    SetFont(\"ArialTahomaUnicod MS\", -24, #FFFFFF, #000000, 500, NONE);\r\n",
        "    CreateText(\"sz_neg\", 100, 0, 0, Auto, Auto, \"<RUBY text=\\\"あ\\\">漢</RUBY><FONT size=24>C</FONT>\");\r\n",
        "    Request(\"sz_neg\", PushText);\r\n",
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
    run_to_completion(&mut vm, 200)?;

    let scene = vm.scene().unwrap();

    // 1. 4 lines at size=24 with y_spacing=28 have exact 28 px pitch and fit inside box_h=130.
    let t4 = scene.text(b"@text_4lines").unwrap();
    let mut line_ys: Vec<i32> = t4
        .slots
        .iter()
        .filter(|s| s.glyph.is_some())
        .map(|s| s.y)
        .collect();
    line_ys.dedup();
    assert_eq!(line_ys, vec![12, 40, 68, 96]);
    assert!(
        t4.surface.height <= 130,
        "4 lines at 28px pitch must fit inside box_h=130, got {}",
        t4.surface.height
    );

    // 2. `<FONT size=14>` with y_spacing=16 must NOT inflate pitch to outer size=20.
    let t_small = scene.text(b"@text_inline_small").unwrap();
    let mut small_ys: Vec<i32> = t_small
        .slots
        .iter()
        .filter(|s| s.glyph.is_some())
        .map(|s| s.y)
        .collect();
    small_ys.dedup();
    assert_eq!(small_ys.len(), 2);
    assert_eq!(
        small_ys[1] - small_ys[0],
        16,
        "<FONT size=14> line with y_spacing=16 must step by 16 px, not outer size 20"
    );

    // 3. `<FONT size=32>` expands only the line it appears on, then resets to y_spacing=20.
    let t_big = scene.text(b"@text_inline_big").unwrap();
    let mut big_ys: Vec<i32> = t_big
        .slots
        .iter()
        .filter(|s| s.glyph.is_some())
        .map(|s| s.y)
        .collect();
    big_ys.dedup();
    assert_eq!(big_ys.len(), 3);
    assert!(
        big_ys[1] - big_ys[0] >= 30,
        "line with <FONT size=32> must grow past y_spacing=20, got {}",
        big_ys[1] - big_ys[0]
    );
    assert_eq!(
        big_ys[2] - big_ys[1],
        20,
        "following normal size=20 line must reset pitch to y_spacing=20"
    );

    // 4. Ruby at size=24 (ruby_rate=50% -> size=12) sits cleanly at ry=0 above start_y=12.
    let t_ruby = scene.text(b"@text_ruby").unwrap();
    let ruby_anchor = t_ruby.slots.iter().find(|s| !s.ruby.is_empty()).unwrap();
    assert_eq!(ruby_anchor.y, 12);
    for r in &ruby_anchor.ruby {
        assert_eq!(r.style.size, 12);
        assert_eq!(r.y, 0);
        assert!(
            r.glyph.line_height <= 13,
            "ruby cell height at size=12 should be ~12 px, got {}",
            r.glyph.line_height
        );
    }

    // 5. CreateText Auto sizing includes native `0x46CAB0` ruby_h + 32 px padding and `0x46b012` +16 px shift.
    let auto_box = scene.text(b"auto_box").unwrap();
    let last_slot = auto_box
        .slots
        .iter()
        .rev()
        .find(|s| s.glyph.is_some())
        .unwrap();
    assert_eq!(
        last_slot.y, 16,
        "CreateText glyphs must include native +16 px shift"
    );
    let content_w = last_slot.x + last_slot.glyph.as_ref().unwrap().cell_inc_x;
    assert!(auto_box.surface.width >= content_w + 32);
    assert!(auto_box.surface.height >= 10 + 20 + 32);

    let ct_ruby = scene.text(b"ct_ruby").unwrap();
    let ct_ruby_anchor = ct_ruby.slots.iter().find(|s| !s.ruby.is_empty()).unwrap();
    assert_eq!(ct_ruby_anchor.y, 16);
    assert_eq!(ct_ruby_anchor.ruby[0].style.size, 10);
    assert_eq!(
        ct_ruby_anchor.ruby[0].y, 6,
        "CreateText ruby at size=20 (ruby_size=10) sits at 16 - 10 = 6 inside the +16 top strip"
    );

    let ct_cmt = scene.text(b"ct_cmt").unwrap();
    let mut cmt_ys: Vec<i32> = ct_cmt
        .slots
        .iter()
        .filter(|s| s.glyph.is_some())
        .map(|s| s.y)
        .collect();
    cmt_ys.dedup();
    assert_eq!(cmt_ys.len(), 2);
    assert_eq!(cmt_ys[0], 16);
    assert!(
        cmt_ys[1] + 19 <= 54,
        "2-line size=19 CreateText comment fits inside 54px height (line2 y={})",
        cmt_ys[1]
    );

    // 6. Real kinsoku wrap verification (not vacuous at cell-height advances).
    let ks = scene.text(b"ks_wrap").unwrap();
    let first_a_y = ks.slots[0].y;
    let quote_slot = ks.slots.iter().find(|s| s.code == Some(0x8175)).unwrap();
    let b_slot = ks
        .slots
        .iter()
        .find(|s| s.code == Some(u16::from(b'B')))
        .unwrap();
    assert!(
        b_slot.y > first_a_y,
        "B must actually wrap to line 2 in 62px box (got y={}, line1={})",
        b_slot.y,
        first_a_y
    );
    assert_eq!(
        quote_slot.y, b_slot.y,
        "bad_end `「` must pull onto line 2 with `B`"
    );

    let ke = scene.text(b"ke_hang").unwrap();
    let ke_line1_y = ke.slots[0].y;
    let period_slot = ke.slots.iter().find(|s| s.code == Some(0x8142)).unwrap();
    let period_right = period_slot.x + period_slot.glyph.as_ref().unwrap().cell_inc_x;
    assert!(
        period_right > 42,
        "period must actually overflow 42px box to exercise bad_start hanging (right={period_right})"
    );
    assert_eq!(
        period_slot.y, ke_line1_y,
        "bad_start `。` must hang on line 1 instead of wrapping"
    );

    // 7. Zero and negative GDI `lfHeight` preserved in SetFont, <FONT size=...>, <RUBY>, and Snapshot.
    assert_eq!(scene.active_font().size, -24);
    let sz_zero = scene.text(b"sz_zero").unwrap();
    let sz_zero_anchor = sz_zero.slots.iter().find(|s| !s.ruby.is_empty()).unwrap();
    assert_eq!(
        sz_zero_anchor.ruby[0].style.size, 8,
        "size=0 defaults to GDI 16 -> ruby size 8 (not 1)"
    );
    let sz_neg = scene.text(b"sz_neg").unwrap();
    let neg_anchor = sz_neg.slots.iter().find(|s| !s.ruby.is_empty()).unwrap();
    assert_eq!(
        neg_anchor.ruby[0].style.size, 12,
        "size=-24 ruby size must be 12 (not 1)"
    );
    let neg_c = sz_neg
        .slots
        .iter()
        .find(|s| s.code == Some(u16::from(b'C')))
        .unwrap();
    assert!(
        neg_anchor.glyph.as_ref().unwrap().line_height > neg_c.glyph.as_ref().unwrap().line_height,
        "EM=-24 glyph must be taller than positive cell-height 24 glyph"
    );

    // Snapshot round-trip preserves negative lfHeight and exact CreateText pixels.
    let neg_pixels_before = sz_neg.surface.pixels.clone();
    let snap = vm.save_snapshot()?;
    let json = snap.to_json_bytes()?;
    let parsed = Snapshot::from_json_bytes(&json)?;
    let mut vm2 = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    vm2.restore_snapshot(&parsed)?;
    assert_eq!(vm2.scene().unwrap().active_font().size, -24);
    assert_eq!(
        vm2.scene().unwrap().text(b"sz_neg").unwrap().surface.pixels,
        neg_pixels_before,
        "Snapshot restore must preserve negative lfHeight and +16 CreateText pixels byte-for-byte"
    );
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn installed_create_text_vertical_alignment_in_tips_save_and_ch01_002() -> Result<()> {
    use std::path::PathBuf;

    let game_dir = std::env::var_os("NSS_GAME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".."));
    let vfs = Vfs::mount(&game_dir)?;

    // 1. `nss/extra_tips.nss`: Item #1 (`$y = 46`, `$txt_y = $y - 16 = 30`) inside `WND_title`
    //    clip rect `[90..290, 46..473]` must render visible white pixels inside `y = 46..61`
    //    (matching its hitbox `CreateColor` at `y = 46..60`), NOT clipped above `y = 46`!
    {
        let ctx = ScriptContext::load(&vfs, b"nss/extra_tips.nss", b"main")?;
        let mut vm = Vm::with_host(
            &ctx,
            vfs.clone(),
            Box::new(HeadlessHost::with_software_audio()),
        );
        vm.variables
            .set(&cp932("#TIPS_ＭＭＯＲＰＧ"), Value::Number(1.0))?;
        vm.variables
            .set(&cp932("#TIPS_ＲＭＴ"), Value::Number(1.0))?;
        let mut now_ms = 0u64;
        for _ in 0..10_000 {
            if vm.step()?.is_none() {
                if vm.waiting_for_choice() {
                    break;
                }
                now_ms = vm
                    .next_deadline()
                    .map_or(now_ms + 50, |d| d.max(now_ms + 1));
                vm.advance_to(now_ms)?;
            }
        }
        let scene = vm.scene().unwrap();
        let item1 = scene
            .text(b"WND_title/tps_ITEM_title1")
            .expect("extra_tips.nss must create Item #1 CreateText");
        assert_eq!((item1.x, item1.y), (90, 30), "$x=90, $txt_y=$y-16=30");
        assert_eq!(
            item1.slots.iter().find(|s| s.glyph.is_some()).unwrap().y,
            16,
            "native 0x46b012 +16 px shift aligns Item #1 to screen y = 30 + 16 = 46"
        );
        let layers = scene.layers();
        let mut frame = vec![0u8; FRAME_BYTES];
        compose_cpu(FRAME_CLEAR, &layers, &mut frame)?;
        let mut item1_bright = 0usize;
        for y in 46usize..61 {
            for x in 90usize..180 {
                let i = (y * FRAME_WIDTH as usize + x) * 4;
                if frame[i] > 200 && frame[i + 1] > 200 && frame[i + 2] > 200 {
                    item1_bright += 1;
                }
            }
        }
        assert!(
            item1_bright > 30,
            "extra_tips.nss Item #1 must render unclipped at screen y=46..60 (got {item1_bright} bright px)"
        );
    }

    // 2. `nss/sys_save.nss`: Save slot #1 `CreateText` labels (`no`, `date`, `tm`, `cmt`) must
    //    shift by +16 px into the graphical boxes in `セーブロード上帯.png` (`[16..39]`) and
    //    `セーブロード下帯.png` (`[500..523]` and `▶` arrow `[536..551]`).
    {
        let ctx = ScriptContext::load(&vfs, b"nss/sys_save.nss", b"main")?;
        let mut host = HeadlessHost::with_software_audio();
        host.write_save(1, b"{}")?;
        host.write_user_file(b"save/0001/date.npf", b"2026/12/03")?;
        host.write_user_file(b"save/0001/time.npf", b"01:23:45")?;
        host.write_user_file(b"save/0001/cmt.npf", &cp932("Save comment"))?;
        let mut vm = Vm::with_host(&ctx, vfs.clone(), Box::new(host));
        let mut now_ms = 0u64;
        for _ in 0..20_000 {
            if vm.step()?.is_none() {
                if vm.waiting_for_choice() {
                    break;
                }
                now_ms = vm
                    .next_deadline()
                    .map_or(now_ms + 50, |d| d.max(now_ms + 1));
                vm.advance_to(now_ms)?;
            }
        }
        let scene = vm.scene().unwrap();
        let no = scene.text(b"savenum_1/MouseOver/no").unwrap();
        let date = scene.text(b"savenum_1/MouseOver/date").unwrap();
        let tm = scene.text(b"savenum_1/MouseOver/tm").unwrap();
        let cmt = scene.text(b"savenum_1/MouseOver/cmt").unwrap();
        let first_y = |t: &chaos_interpreter::scene::Text| {
            t.y + t.slots.iter().find(|s| s.glyph.is_some()).unwrap().y
        };
        assert_eq!(
            first_y(no),
            504,
            "NO.01 sits at 488+16=504 inside [500..523]"
        );
        assert_eq!(
            first_y(date),
            504,
            "Date sits at 488+16=504 inside [500..523]"
        );
        assert_eq!(first_y(tm), 20, "Time sits at 4+16=20 inside [16..39]");
        assert_eq!(
            first_y(cmt),
            534,
            "Comment sits at 518+16=534 aligned to ▶ [536..551]"
        );
    }

    // 3. `nss/ch01_002_西條拓巳.nss`: First Cyrillic `CreateText(..., center, Middle, Auto, Auto, ...)`
    //    monologue uses native `0x46CAB0` height (`10 + 20 + 32 = 62`) and `+16 px` glyph shift
    //    (placing text at screen `y = (600 - 62)/2 + 16 = 285`, centered vertically on 600 px).
    {
        let ctx = ScriptContext::load(&vfs, &cp932("nss/boot_第一章.nss"), b"main")?;
        let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
        vm.variables.set(b"$GameStart", Value::Number(1.0))?;
        vm.variables
            .set(b"$GameName", Value::Text(cp932("ch01_002_西條拓巳")))?;
        let t1_name = cp932("SelectStoryMode01/テキスト１");
        let mut now_ms = 0u64;
        let mut found = false;
        for _ in 0..20_000 {
            if vm.step()?.is_none() {
                if vm.scene().and_then(|s| s.text(&t1_name)).is_some() {
                    found = true;
                    break;
                }
                now_ms = vm
                    .next_deadline()
                    .map_or(now_ms + 50, |d| d.max(now_ms + 1));
                vm.advance_to(now_ms)?;
            } else if vm.scene().and_then(|s| s.text(&t1_name)).is_some() {
                found = true;
                break;
            }
        }
        assert!(found, "ch01_002 must create テキスト１ monologue");
        let t1 = vm.scene().unwrap().text(&t1_name).unwrap();
        assert_eq!(
            t1.surface.height, 62,
            "0x46CAB0 Auto height = 10 + 20 + 32 = 62"
        );
        assert_eq!(t1.y, 269, "Middle placement = (600 - 62) / 2 = 269");
        let slot_y = t1.slots.iter().find(|s| s.glyph.is_some()).unwrap().y;
        assert_eq!(
            slot_y, 16,
            "native +16 px shift centers text at screen y = 285"
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn installed_ch00_001_text004_backlog_and_dialogue_match_wine_parity() -> Result<()> {
    use std::path::PathBuf;

    let game_dir = std::env::var_os("NSS_GAME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".."));
    let vfs = Vfs::mount(&game_dir)?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    // Boot through the real logos & title screen, click NEW GAME (`タイトル開始`), then advance
    // through `ch00_001_インターミッション０１` until `@text004` has all 4 lines revealed.
    let mut now_ms = 0u64;
    let mut clicked_start = false;
    let mut revealed_text004 = false;
    for _ in 0..200_000 {
        match vm.step()? {
            Some(_) => {}
            None => {
                if !clicked_start && vm.waiting_for_choice() {
                    // Wait 1200ms after entering TitleSelect before clicking Start (110, 88).
                    now_ms += 1200;
                    vm.advance_to(now_ms)?;
                    vm.click(Some((110, 88)));
                    clicked_start = true;
                    continue;
                }
                if let Some(scene) = vm.scene() {
                    if let Some(t4) = scene.text(b"@text004") {
                        let glyph_slots = t4.slots.iter().filter(|s| s.glyph.is_some()).count();
                        let revealed_glyphs = t4.slots[..t4.slot_index.min(t4.slots.len())]
                            .iter()
                            .filter(|s| s.glyph.is_some())
                            .count();
                        if revealed_glyphs == glyph_slots && glyph_slots > 0 {
                            revealed_text004 = true;
                            break;
                        }
                    }
                }
                if let Some(next) = vm.next_deadline() {
                    now_ms = next.max(now_ms + 1);
                } else {
                    now_ms += 100;
                }
                vm.advance_to(now_ms)?;
                if clicked_start {
                    vm.confirm();
                }
            }
        }
    }
    assert!(
        revealed_text004,
        "failed to reach fully revealed ch00_001 @text004"
    );

    // 1. Verify `@text004` layout, box10 clip fit, and exact Wine screenshot pixel parity.
    let scene = vm.scene().unwrap();
    let t4 = scene.text(b"@text004").unwrap();
    assert_eq!((t4.x, t4.y), (90, 260), "box10 (50,260) + Move(@40,@0)");
    assert!(
        t4.surface.height <= 130,
        "all 4 lines of @text004 must fit inside box10 height=130 without clipping, got {}",
        t4.surface.height
    );

    let mut slot_ys: Vec<i32> = t4
        .slots
        .iter()
        .filter(|s| s.glyph.is_some())
        .map(|s| s.y)
        .collect();
    slot_ys.dedup();
    assert_eq!(
        slot_ys,
        vec![12, 40, 68, 96],
        "ch00_001 [text004] 4 lines must have exact 28 px vertical pitch"
    );

    // Measure solid white fill spans directly on `@text004.surface` per 28-px line band,
    // plus the initial `'Т'` (`x in 0..12`) cap top & cap height on each of the 4 lines.
    let mut line_widths = Vec::new();
    let mut cap_tops = Vec::new();
    let mut cap_heights = Vec::new();
    let mut line1_min_y = i32::MAX;
    for (idx, &band_y0) in [12i32, 40, 68, 96].iter().enumerate() {
        let (mut min_x, mut max_x) = (i32::MAX, i32::MIN);
        let (mut t_min_y, mut t_max_y) = (i32::MAX, i32::MIN);
        for y in band_y0..(band_y0 + 28).min(t4.surface.height) {
            for x in 0..t4.surface.width {
                let i = y as usize * t4.surface.stride + x as usize * 4;
                if t4.surface.pixels[i] == 255
                    && t4.surface.pixels[i + 1] == 255
                    && t4.surface.pixels[i + 2] == 255
                    && t4.surface.pixels[i + 3] >= 200
                {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    if idx == 0 {
                        line1_min_y = line1_min_y.min(y);
                    }
                    if x < 12 {
                        t_min_y = t_min_y.min(y);
                        t_max_y = t_max_y.max(y);
                    }
                }
            }
        }
        line_widths.push(max_x - min_x + 1);
        cap_tops.push(t_min_y);
        cap_heights.push(t_max_y - t_min_y + 1);
    }

    // Exact Wine screenshot measurements:
    // Line 1 ("Там разрушенный город...") width = 213 px, cap top = pen_y(12) + 6 = 18 (screen y=278 -> +24 titlebar = 302; 'й' breve reaches y=17)
    // Line 2 ("Там отчаяние...") width = 126 px, cap top = pen_y(40) + 6 = 46 (screen y=306 -> +24 titlebar = 330), pitch = 28 px, cap height = 13 px
    assert_eq!(line_widths[0], 213, "Line 1 width must match Wine 213 px");
    assert_eq!(line_widths[1], 126, "Line 2 width must match Wine 126 px");
    assert_eq!(
        line1_min_y, 17,
        "Line 1 'й' breve accent sits 1 px above cap top"
    );
    assert_eq!(
        cap_tops,
        vec![18, 46, 74, 102],
        "All 4 lines' 'Т' cap tops must sit at exact 28 px pitch (screen y = 278, 306, 334, 362)"
    );
    assert_eq!(
        cap_heights,
        vec![13, 13, 13, 13],
        "All 4 lines' 'Т' cap heights must match Wine 13 px"
    );

    // Compose full 800x600 CPU frame and verify line 4 ("Там пустота...") is visible unclipped.
    let layers = scene.layers();
    let mut frame = vec![0u8; FRAME_BYTES];
    compose_cpu(FRAME_CLEAR, &layers, &mut frame)?;
    let mut line4_bright_pixels = 0usize;
    for y in 360usize..378 {
        for x in 90usize..220 {
            let i = (y * FRAME_WIDTH as usize + x) * 4;
            if frame[i] > 200 && frame[i + 1] > 200 && frame[i + 2] > 200 {
                line4_bright_pixels += 1;
            }
        }
    }
    assert!(
        line4_bright_pixels > 50,
        "Line 4 of @text004 must render unclipped inside box10 at screen y=360..378"
    );

    // 2. Open sys_backlog.nss overlay from live gameplay and verify size=20 GDI backlog rendering.
    vm.mouse_wheel(1)?;
    for _ in 0..5_000 {
        if vm.step()?.is_none() {
            if vm
                .scene()
                .and_then(|s| s.backlog_view(b"backlog"))
                .is_some()
            {
                break;
            }
            if let Some(next) = vm.next_deadline() {
                now_ms = next.max(now_ms + 1);
                vm.advance_to(now_ms)?;
            } else {
                break;
            }
        }
    }
    let bv = vm
        .scene()
        .and_then(|s| s.backlog_view(b"backlog"))
        .expect("sys_backlog.nss must create BacklogView");
    assert_eq!(bv.font_style.size, 20);
    assert!(bv.visible_row_count >= 4);
    assert!(
        bv.surface
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] > 0),
        "BacklogView must paint visible Cyrillic glyphs at size=20"
    );
    Ok(())
}
