use anyhow::Result;
use chaos_interpreter::host::{HeadlessHost, Host, HostRequest};
use chaos_interpreter::image::decode_npsi;
use chaos_interpreter::save::{CommonSnapshot, Snapshot};
use chaos_interpreter::script::vm::{Value, Vm};
use chaos_interpreter::script::ScriptContext;
use chaos_interpreter::vfs::Vfs;
use std::cell::RefCell;
use std::fs;
use std::rc::Rc;
use std::sync::Arc;
use tempfile::tempdir;

fn run_until_idle(vm: &mut Vm) -> Result<()> {
    for _ in 0..4000 {
        if vm.step()?.is_none() {
            return Ok(());
        }
    }
    anyhow::bail!("VM did not reach idle within 4000 steps");
}

fn wav_1s_mono() -> Vec<u8> {
    let sample_rate: u32 = 8000;
    let num_samples: u32 = sample_rate;
    let data_bytes = num_samples * 2;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..num_samples {
        let sample: i16 = if (i / 16) % 2 == 0 { 4000 } else { -4000 };
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

#[test]
fn dual_context_overlay_freezes_gameplay_preserves_bgm_captures_video_saves_npsi_and_suppresses_backlog(
) -> Result<()> {
    let root = tempdir()?;
    let wav = wav_1s_mono();
    fs::write(root.path().join("bgm.wav"), &wav)?;
    fs::write(root.path().join("se.wav"), &wav)?;
    fs::write(root.path().join("voice.wav"), &wav)?;
    fs::write(root.path().join("menu_se.wav"), &wav)?;

    fs::write(
        root.path().join("main.nss"),
        br#"
chapter main {
    $SYSTEM_script_menu = "menu.nss";
    CreateColor("gp_bg", 10, 0, 0, 800, 600, #FF2244);
    CreateColor("gp_box", 20, 0, 0, 100, 100, WHITE);
    Fade("gp_box", 200, 0, null, false);
    Move("gp_box", 200, 200, 0, null, false);
    CreateSound("bgm", BGM, "bgm");
    CreateSound("se", SE, "se");
    CreateSound("vo", VOICE, "voice");
    Request("bgm", Play);
    Request("se", Play);
    Request("vo", Play);
    SetBacklog("GameplayLine", null, null);
    Wait(500);
    $after_wait = 1;
}
"#,
    )?;

    fs::write(
        root.path().join("menu.nss"),
        br#"
chapter main {
    CreateColor("ov_panel", 10, 0, 0, 800, 600, #1133CC);
    CreateTexture("ov_screen", 15, 0, 0, SCREEN);
    CreateTexture("ov_video", 20, 0, 0, VIDEO);
    CreateColor("ov_fade", 40, 0, 0, 20, 20, WHITE);
    Fade("ov_fade", 300, 0, null, false);
    CreateSound("ov_se", SE, "menu_se");
    Request("ov_se", Play);
    SetBacklog("OverlaySuppressed", null, null);
    // Wait(300) in overlay mode runs at native dbl_566C90 = 1.5x -> 200ms wall time.
    Wait(300);
    $ov_waited = 1;
    Save(1);
    Save(9999);
    $thumb_path = #SYSTEM_save_path + "/0001/thum.npf";
    LoadImage("thumb_img", $thumb_path);
    CreateTexture("thumb_tex", 50, 0, 0, $thumb_path);
    $SYSTEM_menu_enable = true;
    while ($SYSTEM_menu_enable) {
        select {
            if (!$SYSTEM_menu_enable) { break; }
        }
    }
    $menu_exited = 1;
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );

    // Run gameplay to Wait(500), advance to t=100ms (halfway through 200ms Fade & Move).
    run_until_idle(&mut vm)?;
    vm.advance_to(100)?;
    assert_eq!(vm.guest_time_ms(), 100);
    assert_eq!(vm.gameplay_clock_ms(), 100);
    assert_eq!(vm.backlog.rows(), 1);
    assert_eq!(
        vm.variables.get(b"$SYSTEM_last_text"),
        Some(&Value::Text(b"GameplayLine".to_vec()))
    );
    let bgm_id = vm
        .gameplay_scene()
        .unwrap()
        .sounds()
        .get(b"bgm")
        .unwrap()
        .sound_id();
    let se_id = vm
        .gameplay_scene()
        .unwrap()
        .sounds()
        .get(b"se")
        .unwrap()
        .sound_id();
    let vo_id = vm
        .gameplay_scene()
        .unwrap()
        .sounds()
        .get(b"vo")
        .unwrap()
        .sound_id();
    assert!(vm.host().audio().is_playing(bgm_id));
    assert!(vm.host().audio().is_playing(se_id));
    assert!(vm.host().audio().is_playing(vo_id));

    let gp_box_opacity_before = vm
        .gameplay_scene()
        .unwrap()
        .rectangle(b"gp_box")
        .unwrap()
        .opacity;
    let gp_box_x_before = vm.gameplay_scene().unwrap().rectangle(b"gp_box").unwrap().x;
    assert!(gp_box_opacity_before > 0 && gp_box_opacity_before < 255);
    assert_eq!(gp_box_x_before, 100);

    // Right-click opens overlay menu.nss.
    vm.right_click()?;
    assert!(vm.is_overlay_active());
    assert_eq!(
        vm.variables.get(b"$SYSTEM_intrude"),
        Some(&Value::Number(1.0))
    );
    // Gameplay BGM remains playing; SE and Voice are suspended (`0x43A640`).
    assert!(vm.host().audio().is_playing(bgm_id));
    assert!(!vm.host().audio().is_playing(se_id));
    assert!(!vm.host().audio().is_playing(vo_id));
    let se_pos_paused = vm.host().audio().position_ms(se_id);

    // Step overlay until Wait(300).
    run_until_idle(&mut vm)?;
    assert_eq!(vm.variables.get(b"$ov_waited"), None);
    // Active scene renders ONLY overlay objects (no gameplay `gp_bg`).
    assert!(vm.active_scene().unwrap().rectangle(b"ov_panel").is_some());
    assert!(vm.active_scene().unwrap().rectangle(b"gp_bg").is_none());

    // Overlay `SoundId` is globally unique and never collides with gameplay sounds.
    let ov_se_id = vm
        .active_scene()
        .unwrap()
        .sounds()
        .get(b"ov_se")
        .unwrap()
        .sound_id();
    assert_ne!(ov_se_id, bgm_id);
    assert_ne!(ov_se_id, se_id);
    assert_ne!(ov_se_id, vo_id);
    assert!(vm.host().audio().is_playing(ov_se_id));

    // Overlay `SCREEN` captured overlay blue panel (#1133CC -> BGRA 0xCC, 0x33, 0x11, 0xFF),
    // while overlay `VIDEO` captured frozen gameplay red background (#FF2244 -> BGRA 0x44, 0x22, 0xFF, 0xFF)!
    let ov_screen = vm.active_scene().unwrap().texture(b"ov_screen").unwrap();
    let sidx = 500 * ov_screen.surface.stride + 700 * 4;
    assert_eq!(
        &ov_screen.surface.pixels[sidx..sidx + 4],
        &[0xCC, 0x33, 0x11, 0xFF]
    );
    let ov_video = vm.active_scene().unwrap().texture(b"ov_video").unwrap();
    let vidx = 500 * ov_video.surface.stride + 700 * 4;
    assert_eq!(
        &ov_video.surface.pixels[vidx..vidx + 4],
        &[0x44, 0x22, 0xFF, 0xFF]
    );

    // Overlay suppressed SetBacklog and $SYSTEM_last_text.
    assert_eq!(vm.backlog.rows(), 1);
    assert_eq!(
        vm.variables.get(b"$SYSTEM_last_text"),
        Some(&Value::Text(b"GameplayLine".to_vec()))
    );

    // Overlay Wait(300) scales by native 1.5x -> deadline is host_time 100 + 200 = 300ms.
    assert_eq!(vm.next_deadline(), Some(300));
    vm.advance_to(300)?;
    run_until_idle(&mut vm)?;
    assert_eq!(vm.variables.get(b"$ov_waited"), Some(&Value::Number(1.0)));
    // Overlay 300ms Fade also completed in 200ms wall time under 1.5x scaling.
    assert_eq!(
        vm.active_scene()
            .unwrap()
            .rectangle(b"ov_fade")
            .unwrap()
            .opacity,
        0
    );

    // Gameplay logical clock and tweens stayed completely frozen during the entire overlay!
    assert_eq!(vm.gameplay_clock_ms(), 100);
    assert_eq!(
        vm.gameplay_scene()
            .unwrap()
            .rectangle(b"gp_box")
            .unwrap()
            .opacity,
        gp_box_opacity_before
    );
    assert_eq!(
        vm.gameplay_scene().unwrap().rectangle(b"gp_box").unwrap().x,
        gp_box_x_before
    );
    // Gameplay BGM kept advancing while paused gameplay SE stayed frozen at its suspended cursor!
    assert!(vm.host().audio().position_ms(bgm_id) >= 290);
    assert_eq!(vm.host().audio().position_ms(se_id), se_pos_paused);

    // Save(1) generated a valid 100x75 NPSI `thum.npf`, whereas Save(9999) skipped thumbnail creation.
    let thum_bytes = vm
        .host()
        .read_user_file(b"save/0001/thum.npf")?
        .expect("Save(1) must generate thum.npf");
    let decoded = decode_npsi(&thum_bytes)?;
    assert_eq!((decoded.width, decoded.height), (100, 75));
    // Pixel (87, 62) in 100x75 maps to (696, 496) in 800x600 -> frozen gameplay #FF2244!
    let tidx = 62 * decoded.stride + 87 * 4;
    assert_eq!(&decoded.pixels[tidx..tidx + 4], &[0x44, 0x22, 0xFF, 0xFF]);
    assert!(vm.host().read_user_file(b"save/9999/thum.npf")?.is_none());

    // LoadImage & CreateTexture loaded `thum.npf` via `#SYSTEM_save_path` -> `Host::read_user_file`.
    let thumb_tex = vm.active_scene().unwrap().texture(b"thumb_tex").unwrap();
    assert_eq!(
        (thumb_tex.surface.width, thumb_tex.surface.height),
        (100, 75)
    );
    assert_eq!(decoded.pixels, thumb_tex.surface.pixels);

    // Overlay parked in `select`; second right-click clears `$SYSTEM_menu_enable` and exits overlay!
    assert!(vm.waiting_for_choice());
    vm.right_click()?;
    run_until_idle(&mut vm)?;
    assert!(!vm.is_overlay_active());
    assert_eq!(vm.variables.get(b"$menu_exited"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$SYSTEM_intrude"),
        Some(&Value::Number(0.0))
    );

    // Overlay sound was removed, and gameplay SE & Voice resumed (`0x43A720`) while BGM kept playing!
    assert!(!vm.host().audio().is_playing(ov_se_id));
    assert!(vm.host().audio().is_playing(bgm_id));
    assert!(vm.host().audio().is_playing(se_id));
    assert!(vm.host().audio().is_playing(vo_id));

    // Advancing host clock +100ms (300 -> 400) advances gameplay clock 100 -> 200, completing Fade & Move!
    vm.advance_to(400)?;
    assert_eq!(vm.gameplay_clock_ms(), 200);
    assert_eq!(
        vm.gameplay_scene()
            .unwrap()
            .rectangle(b"gp_box")
            .unwrap()
            .opacity,
        0
    );
    assert_eq!(
        vm.gameplay_scene().unwrap().rectangle(b"gp_box").unwrap().x,
        200
    );
    Ok(())
}

#[test]
fn load_from_overlay_tears_down_both_contexts_resets_10_flags_and_rolls_back_on_error() -> Result<()>
{
    let root = tempdir()?;
    let wav = wav_1s_mono();
    fs::write(root.path().join("bgm.wav"), &wav)?;
    fs::write(root.path().join("ov.wav"), &wav)?;

    fs::write(
        root.path().join("main.nss"),
        br#"
chapter main {
    $SYSTEM_script_menu = "load_menu.nss";
    CreateSound("bgm", BGM, "bgm");
    Request("bgm", Play);
    $SYSTEM_menu_enable = 1;
    $SYSTEM_backlog_enable = 1;
    $SYSTEM_menu_back_select = 1;
    $SYSTEM_menu_load_enable = 1;
    $SYSTEM_menu_save_enable = 1;
    // Intentionally omit $SYSTEM_menu_config_enable to prove absent flags are NOT created.
    $SYSTEM_menu_close_enable = 1;
    $SYSTEM_menu_reset_enable = 1;
    $SYSTEM_save_lock = 1;
    $SYSTEM_load_lock = 1;
    $checkpoint = 1;
    Save(1);
    $checkpoint = 2;
    WaitKey();
}
"#,
    )?;

    fs::write(
        root.path().join("load_menu.nss"),
        br#"
chapter main {
    CreateSound("ov_sfx", SE, "ov");
    Request("ov_sfx", Play);
    $ov_started = 1;
    WaitKey();
    Load(1, false);
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );

    run_until_idle(&mut vm)?;
    assert_eq!(vm.variables.get(b"$checkpoint"), Some(&Value::Number(2.0)));
    assert!(vm.system().save_lock);
    assert!(vm.system().load_lock);

    // Write corrupt slot 2 to verify failed Load from overlay leaves overlay intact.
    vm.host_mut().write_save(2, b"{not valid json")?;

    // First right-click closes `$SYSTEM_backlog_enable` (native `0x459DB0` -> `0x402530(516)`),
    // and second right-click opens the `load_menu.nss` overlay (`0x45BA50`).
    vm.right_click()?;
    assert!(!vm.is_overlay_active());
    assert_eq!(
        vm.variables.get(b"$SYSTEM_backlog_enable"),
        Some(&Value::Number(0.0))
    );
    vm.right_click()?;
    run_until_idle(&mut vm)?;
    assert!(vm.is_overlay_active());
    let ov_sfx_id = vm
        .active_scene()
        .unwrap()
        .sounds()
        .get(b"ov_sfx")
        .unwrap()
        .sound_id();
    assert!(vm.host().audio().is_playing(ov_sfx_id));

    // Corrupt load fails cleanly without tearing down the live overlay or audio.
    assert!(vm.load_save(2, false).is_err());
    assert!(vm.is_overlay_active());
    assert!(vm.host().audio().is_playing(ov_sfx_id));

    // Wake overlay WaitKey -> executes Load(1, false) from overlay!
    vm.key_pressed();
    run_until_idle(&mut vm)?;
    assert!(!vm.is_overlay_active());
    assert_eq!(
        vm.variables.get(b"$SYSTEM_intrude"),
        Some(&Value::Number(0.0))
    );
    // Overlay audio was torn down cleanly.
    assert!(!vm.host().audio().is_playing(ov_sfx_id));
    // Present 9 of 10 post-load flags were reset to 0.0; absent 10th was NOT created!
    for flag in [
        b"$SYSTEM_menu_enable".as_slice(),
        b"$SYSTEM_backlog_enable",
        b"$SYSTEM_menu_back_select",
        b"$SYSTEM_menu_load_enable",
        b"$SYSTEM_menu_save_enable",
        b"$SYSTEM_menu_close_enable",
        b"$SYSTEM_menu_reset_enable",
        b"$SYSTEM_save_lock",
        b"$SYSTEM_load_lock",
    ] {
        assert_eq!(
            vm.variables.get(flag),
            Some(&Value::Number(0.0)),
            "expected post-load reset for {:?}",
            std::str::from_utf8(flag)
        );
    }
    assert!(vm.variables.get(b"$SYSTEM_menu_config_enable").is_none());
    assert!(!vm.system().save_lock);
    assert!(!vm.system().load_lock);
    Ok(())
}

#[test]
fn play_speed_scales_wait_and_all_scene_and_audio_actions_consistently() -> Result<()> {
    let root = tempdir()?;
    fs::write(root.path().join("bgm.wav"), wav_1s_mono())?;
    fs::write(
        root.path().join("mask.jpg"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    fs::write(
        root.path().join("main.nss"),
        br#"
chapter main {
    // PLAY_SPEED_TABLE[4] (`#SYSTEM_play_speed = 5`) = 2.0x
    #SYSTEM_play_speed = 5;
    CreateColor("box", 10, 0, 0, 100, 100, WHITE);
    CreateSound("bgm", BGM, "bgm");
    Request("bgm", Play);

    Fade("box", 200, 0, null, false);
    Move("box", 200, 100, 50, null, false);
    Zoom("box", 200, 2000, 2000, null, false);
    Rotate("box", 200, 0, 0, 90, null, false);
    Shake("box", 200, 10, 10, 0, 0, 500, null, false);
    DrawTransition("box", 200, 0, 1000, 100, null, "mask.jpg", false);
    SetVolume("bgm", 200, 500, null);
    Wait(200);
    $wait_done = 1;
    WaitAction("box", null);
    $actions_done = 1;

    BezierMove("box", 200, (100, 50)(150, 100)(200, 150)(250, 200), null, true);
    $bezier_done = 1;
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );

    run_until_idle(&mut vm)?;
    // Under 2.0x speed, Wait(200) takes 100ms!
    assert_eq!(vm.next_deadline(), Some(100));
    vm.advance_to(50)?;
    run_until_idle(&mut vm)?;
    assert_eq!(vm.variables.get(b"$wait_done"), None);
    assert_eq!(vm.scene().unwrap().rectangle(b"box").unwrap().x, 50);

    vm.advance_to(100)?;
    run_until_idle(&mut vm)?;
    assert_eq!(vm.variables.get(b"$wait_done"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$actions_done"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.scene().unwrap().rectangle(b"box").unwrap().opacity, 0);
    assert_eq!(vm.scene().unwrap().rectangle(b"box").unwrap().x, 100);
    assert_eq!(
        vm.scene().unwrap().sounds().get(b"bgm").unwrap().volume,
        500
    );

    // BezierMove(200) started at t=100 under 2.0x -> finishes at t=200!
    assert_eq!(vm.next_deadline(), Some(200));
    vm.advance_to(200)?;
    run_until_idle(&mut vm)?;
    assert_eq!(vm.variables.get(b"$bezier_done"), Some(&Value::Number(1.0)));
    assert_eq!(vm.scene().unwrap().rectangle(b"box").unwrap().x, 250);
    assert_eq!(vm.scene().unwrap().rectangle(b"box").unwrap().y, 200);
    Ok(())
}

#[test]
fn persistence_reset_read_text_last_text_system_sync_and_clear_score_fidelity() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("main.nss"),
        br#"
chapter main {
    $Logo = 1;
    $SYSTEM_window_full = true;
    $SYSTEM_show_cursor = true;
    $SYSTEM_break_play_movie = false;
    $SYSTEM_video_aspect_fixed = 2;
    $SYSTEM_text_speed = 500;
    #user_flag = 42;
    SetBacklog("ShortLine", null, null);
    Save(1);
    ClearScore(ALL);
    Save(2);
    Reset();
}
"#,
    )?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let requests = Rc::new(RefCell::new(Vec::<HostRequest>::new()));

    struct RecordingHost {
        inner: HeadlessHost,
        requests: Rc<RefCell<Vec<HostRequest>>>,
    }
    impl Host for RecordingHost {
        fn wall_datetime(&self) -> chaos_interpreter::host::WallDateTime {
            self.inner.wall_datetime()
        }
        fn unix_time_secs(&self) -> i64 {
            self.inner.unix_time_secs()
        }
        fn milli_time_ms(&self) -> u64 {
            self.inner.milli_time_ms()
        }
        fn set_guest_time_ms(&mut self, ms: u64) {
            self.inner.set_guest_time_ms(ms);
        }
        fn audio(&self) -> &dyn chaos_interpreter::sound::AudioBackend {
            self.inner.audio()
        }
        fn audio_mut(&mut self) -> &mut dyn chaos_interpreter::sound::AudioBackend {
            self.inner.audio_mut()
        }
        fn save_exists(&self, slot: u32) -> bool {
            self.inner.save_exists(slot)
        }
        fn write_save(&mut self, slot: u32, bytes: &[u8]) -> Result<()> {
            self.inner.write_save(slot, bytes)
        }
        fn read_save(&self, slot: u32) -> Result<Option<Vec<u8>>> {
            self.inner.read_save(slot)
        }
        fn delete_save(&mut self, slot: u32) -> Result<()> {
            self.inner.delete_save(slot)
        }
        fn write_common(&mut self, bytes: &[u8]) -> Result<()> {
            self.inner.write_common(bytes)
        }
        fn read_common(&self) -> Result<Option<Vec<u8>>> {
            self.inner.read_common()
        }
        fn read_user_file(&self, path: &[u8]) -> Result<Option<Vec<u8>>> {
            self.inner.read_user_file(path)
        }
        fn write_user_file(&mut self, path: &[u8], bytes: &[u8]) -> Result<()> {
            self.inner.write_user_file(path, bytes)
        }
        fn on_request(&mut self, request: HostRequest) {
            self.requests.borrow_mut().push(request.clone());
            self.inner.on_request(request);
        }
    }

    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(RecordingHost {
            inner: HeadlessHost::new(),
            requests: Rc::clone(&requests),
        }),
    );

    // 1. `#SYSTEM_*` defaults/host properties are seeded on boot and survive `load_common()`.
    assert_eq!(
        vm.variables.get(b"#SYSTEM_save_path"),
        Some(&Value::Text(b"save".to_vec()))
    );
    assert_eq!(
        vm.variables.get(b"#SYSTEM_play_speed"),
        Some(&Value::Number(3.0))
    );
    assert_eq!(
        vm.variables.get(b"#SYSTEM_max_texture_size"),
        Some(&Value::Number(2048.0))
    );
    let empty_common = CommonSnapshot {
        schema_version: chaos_interpreter::save::SCHEMA_VERSION,
        common: Vec::new(),
        read_text: Vec::new(),
    };
    vm.host_mut().write_common(&empty_common.to_json_bytes()?)?;
    assert!(vm.load_common()?);
    assert_eq!(
        vm.variables.get(b"#SYSTEM_save_path"),
        Some(&Value::Text(b"save".to_vec()))
    );
    assert_eq!(
        vm.variables.get(b"#SYSTEM_play_speed"),
        Some(&Value::Number(3.0))
    );

    // 2. VM -> Variable sync works unconditionally even when `$SYSTEM_*` vars were never set before!
    assert!(vm.variables.get(b"$SYSTEM_text_auto").is_none());
    assert!(vm.variables.get(b"$SYSTEM_text_erase").is_none());
    assert!(vm.variables.get(b"$SYSTEM_skip").is_none());
    vm.toggle_auto();
    vm.toggle_text_erase();
    vm.set_skip(true);
    assert_eq!(
        vm.variables.get(b"$SYSTEM_text_auto"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$SYSTEM_text_erase"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.variables.get(b"$SYSTEM_skip"), Some(&Value::Number(1.0)));
    vm.set_skip(false);
    vm.toggle_text_erase();
    vm.toggle_auto();

    // 3. Run script through Save(1), ClearScore(ALL), Save(2), Reset().
    run_until_idle(&mut vm)?;
    assert!(requests.borrow().contains(&HostRequest::Reset));
    let snap2 = Snapshot::from_json_bytes(&vm.host().read_save(2)?.unwrap())?;
    let snap1 = Snapshot::from_json_bytes(&vm.host().read_save(1)?.unwrap())?;

    // 4. `ClearScore(ALL)` + `Save(2)` preserved live `SystemState` fidelity!
    let mut restored_after_clear = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    restored_after_clear.restore_snapshot(&snap2)?;
    assert!(restored_after_clear.system().window_full);
    assert!(restored_after_clear.system().show_cursor);
    assert!(!restored_after_clear.system().break_play_movie);
    assert_eq!(restored_after_clear.system().video_aspect_fixed, 2);
    assert_eq!(restored_after_clear.system().text_speed, 0.5);

    // 5. Global `ReadTextMap` persists in `CommonSnapshot` and is NOT overwritten backwards by Load!
    let mut vm_rt = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    vm_rt.read_text.visit(b"chapter99.nss", b"hello world", 5);
    assert!(vm_rt.read_text.is_read(b"chapter99.nss", 5));
    vm_rt.save_common()?;
    // Loading older slot 1 must preserve `chapter99.nss` read progress!
    vm_rt.restore_snapshot(&snap1)?;
    assert!(vm_rt.read_text.is_read(b"chapter99.nss", 5));
    // And a fresh VM loading common.json recovers `chapter99.nss`!
    let common_bytes = vm_rt.host().read_common()?.unwrap();
    let mut vm_fresh = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    vm_fresh.host_mut().write_common(&common_bytes)?;
    vm_fresh.load_common()?;
    assert!(vm_fresh.read_text.is_read(b"chapter99.nss", 5));

    // 6. `Reset()` preserves `$Logo = 1` + common vars + `ReadTextMap`, clears backlog, re-seeds `#SYSTEM_*`!
    let reset_ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm_reset = Vm::with_vfs(&reset_ctx, Arc::clone(&vfs));
    vm_reset.variables.set(b"$Logo", Value::Number(1.0))?;
    vm_reset.variables.set(b"#keep_me", Value::Number(99.0))?;
    vm_reset.read_text.visit(b"epilogue.nss", b"abcdef", 2);
    vm_reset.backlog.push(b"old entry", None, None);
    vm_reset.save_common()?;
    vm_reset.restart_entry(&reset_ctx)?;
    assert_eq!(vm_reset.variables.get(b"$Logo"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm_reset.variables.get(b"#keep_me"),
        Some(&Value::Number(99.0))
    );
    assert_eq!(
        vm_reset.variables.get(b"#SYSTEM_save_path"),
        Some(&Value::Text(b"save".to_vec()))
    );
    assert!(vm_reset.read_text.is_read(b"epilogue.nss", 2));
    assert_eq!(vm_reset.backlog.rows(), 0);

    // 7. `$SYSTEM_last_text` enforces native 120-byte CP932 cap (`0x45A480`).
    let long_ctx_script = format!(
        "\nchapter main {{\n    SetBacklog(\"{}\", null, null);\n}}\n",
        "A".repeat(200)
    );
    fs::write(root.path().join("long.nss"), long_ctx_script.as_bytes())?;
    let long_ctx = ScriptContext::load(&vfs, b"long.nss", b"main")?;
    let mut vm_long = Vm::with_vfs(&long_ctx, Arc::clone(&vfs));
    run_until_idle(&mut vm_long)?;
    match vm_long.variables.get(b"$SYSTEM_last_text") {
        Some(Value::Text(bytes)) => assert_eq!(bytes.len(), 120),
        other => anyhow::bail!("expected 120-byte $SYSTEM_last_text, got {other:?}"),
    }
    Ok(())
}

#[test]
fn select_colonless_alias_window_clip_hit_and_no_stray_key_pressed() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("main.nss"),
        br#"
chapter main {
    CreateWindow("win", 10, 100, 100, 50, 50, false);
    CreateChoice("win/btn");
    SetAlias("win/btn", "my_btn");
    // Hit box covers (0..200, 0..200), but parent window clips hit testing to (100..150, 100..150)!
    CreateColor("win/btn/MouseUsual/hit", 10, 0, 0, 200, 200, WHITE);

    CreateProcess("watcher", 0, 0, 0, "WaitForKey");
    Request("watcher", Start);

    $SYSTEM_r_button_down = false;
    select {
        if ($SYSTEM_r_button_down) {
            $saw_rclick += 1;
            $SYSTEM_r_button_down = false;
        }
        // Trailing unmatched `)` in condition (`sys_backlog.nss:65`)
        if (!$saw_rclick || $saw_rclick < 0)) {
            $branch_ok = 1;
        }
        case @my_btn {
            $picked_alias = 1;
        }
    }

    Delete("win");
    CreateChoice("c2");
    CreateColor("c2/MouseUsual/hit", 10, 10, 10, 30, 30, WHITE);
    SetNextFocus("c2/MouseUsual/hit", "c2/MouseUsual/hit", DOWN);
    select {
        case c2 {
            $picked_colonless = 1;
        }
    }
}
function WaitForKey() {
    WaitKey();
    $key_woke = 1;
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));

    run_until_idle(&mut vm)?;
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.variables.get(b"$branch_ok"), Some(&Value::Number(1.0)));

    // Right-click wakes select without picking a case, re-runs pre-case check, and re-blocks at `}`.
    vm.right_click()?;
    run_until_idle(&mut vm)?;
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.variables.get(b"$saw_rclick"), Some(&Value::Number(1.0)));

    // Pointer outside the parent CreateWindow clip (50, 50) must NOT hit `win/btn`!
    vm.pointer(Some((50, 50)));
    assert_eq!(vm.scene().unwrap().focused_choice(), None);

    // Pointer inside the CreateWindow clip (120, 120) hits `win/btn`, and confirm matches `case @my_btn`
    // WITHOUT firing a stray `key_pressed()` to the `WaitForKey` worker!
    vm.pointer(Some((120, 120)));
    assert_eq!(
        vm.scene().unwrap().focused_choice(),
        Some(b"win/btn".as_slice())
    );
    vm.confirm();
    run_until_idle(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$picked_alias"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$key_woke"),
        None,
        "Vm::confirm must NOT fire key_pressed when confirming a choice"
    );

    // Keyboard navigation in the second `select` must NOT fire stray `key_pressed()` either!
    assert!(vm.waiting_for_choice());
    assert!(vm.navigate(b"DOWN").is_some());
    run_until_idle(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$key_woke"),
        None,
        "Vm::navigate must NOT fire key_pressed"
    );
    vm.confirm();
    run_until_idle(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$picked_colonless"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.variables.get(b"$key_woke"), None);
    Ok(())
}

#[test]
fn expressions_alias_subpath_reconcile_inline_workers_and_lazy_spans() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("pic.jpg"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    // Includes CP932 em-dash `――` (\x81\x5C\x81\x5C) read-only statement matching extra_gallery.nss:82!
    let mut script = Vec::new();
    script.extend_from_slice(
        br#"
chapter main {
    $a = 10;
    ($a += 5);
    +$a;
    -$a;
    ++$a;
    $a++;
    --$a;
    $a--;
    $a -= 3;
    $a *= 2;
    $a /= 4;
    $a %= 4;
    $s = "hi";
    $s += "!";
    $s .= "?";
    $page"#,
    );
    script.extend_from_slice(&[0x81, 0x5C, 0x81, 0x5C]); // CP932 ―― (extra_gallery.nss:82)
    script.extend_from_slice(
        br#";

    // Multi-level `@alias/MouseUsual/icon` target resolution (`sys_save.nss:461-470`).
    CreateChoice("slot_1");
    SetAlias("slot_1", "savenum_1");
    CreateColor("@savenum_1/MouseUsual/icon", 10, 5, 6, 12, 12, WHITE);
    CreateTexture("@savenum_1/MouseOver/pic", 11, 7, 8, "pic.jpg");

    // Zero-zoom scaled sprite must produce empty spans (never fall back to unscaled image!).
    CreateTexture("zero_zoom", 12, 0, 0, "pic.jpg");
    Zoom("zero_zoom", 0, 0, 0, null, true);

    // Inline worker reconciliation when CreateColor replaces an active Text object.
    call_scene @->InlineScene;
    $scene_returned = 1;
}
scene InlineScene {
    CreateText("dlg", 10, 0, 0, 200, 100, "A{Wait(500); $orphan_ran = 1;}B");
    Request("dlg", Enter);
    // Advance via Wait(20) so inline worker starts, then replace `dlg` with CreateColor!
    Wait(20);
    CreateColor("dlg", 10, 0, 0, 10, 10, BLACK);
}
"#,
    );
    fs::write(root.path().join("main.nss"), &script)?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));

    run_until_idle(&mut vm)?;
    // Advance past Wait(20) in InlineScene so inline worker is spawned, replaced, and reconciled!
    vm.advance_to(25)?;
    run_until_idle(&mut vm)?;
    // Advance well past the 500ms inline Wait — orphaned worker must have been retired!
    vm.advance_to(1000)?;
    run_until_idle(&mut vm)?;

    // Arithmetic checks: 10 -> +5=15 -> ++16 -> ++17 -> --16 -> --15 -> -3=12 -> *2=24 -> /4=6 -> %4=2.
    assert_eq!(vm.variables.get(b"$a"), Some(&Value::Number(2.0)));
    assert_eq!(
        vm.variables.get(b"$s"),
        Some(&Value::Text(b"hi!?".to_vec()))
    );
    assert_eq!(
        vm.variables.get(b"$scene_returned"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$orphan_ran"),
        None,
        "replacing Text with CreateColor must retire its inline worker"
    );

    // Multi-level `@alias/MouseUsual/icon` resolved under `slot_1`!
    let scene = vm.scene().unwrap();
    let icon = scene
        .rectangle(b"slot_1/MouseUsual/icon")
        .expect("@savenum_1/MouseUsual/icon must resolve to slot_1/MouseUsual/icon");
    assert_eq!((icon.x, icon.y), (5, 6));
    let pic = scene
        .texture(b"slot_1/MouseOver/pic")
        .expect("@savenum_1/MouseOver/pic must resolve to slot_1/MouseOver/pic");
    assert_eq!((pic.x, pic.y), (7, 8));

    // Zero-zoom sprite must NOT emit an unscaled fallback layer!
    let layers = scene.layers();
    let zero_zoom_surface = &scene.texture(b"zero_zoom").unwrap().surface;
    assert!(
        !layers.iter().any(|l| match &l.surface {
            chaos_interpreter::render::Surface::Bgra { pixels, .. }
            | chaos_interpreter::render::Surface::SubRect { pixels, .. }
            | chaos_interpreter::render::Surface::Spans {
                source: chaos_interpreter::render::SpanSource::Bgra { pixels, .. },
                ..
            } => std::ptr::eq(pixels.as_ptr(), zero_zoom_surface.pixels.as_ptr()),
            _ => false,
        }),
        "zero-zoom sprite must not fall through to unscaled image layer"
    );
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn installed_sys_menu_and_sys_close_overlays_round_trip() -> Result<()> {
    use std::path::{Path, PathBuf};

    let root = std::env::var_os("NSS_GAME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."));
    let vfs = Vfs::mount(&root)?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );

    // Advance boot briefly until `$SYSTEM_script_menu` and `$SYSTEM_script_close` are populated,
    // or directly configure them over boot gameplay and unlock menus.
    for _ in 0..50 {
        if vm.step()?.is_none() {
            break;
        }
    }
    vm.variables.set(
        b"$SYSTEM_script_menu",
        Value::Text(b"nss/sys_menu.nss".to_vec()),
    )?;
    vm.variables.set(
        b"$SYSTEM_script_close",
        Value::Text(b"nss/sys_close.nss".to_vec()),
    )?;
    // Open real shipped `nss/sys_menu.nss` in overlay mode!
    assert!(vm.open_overlay(b"nss/sys_menu.nss", true)?);
    assert!(vm.is_overlay_active());
    let mut t = vm.guest_time_ms();
    for _ in 0..100 {
        run_until_idle(&mut vm)?;
        if vm.waiting_for_choice() || !vm.is_overlay_active() {
            break;
        }
        let Some(next) = vm.next_deadline() else {
            break;
        };
        t = next.max(t + 1);
        vm.advance_to(t)?;
    }
    assert!(
        vm.is_overlay_active() && vm.waiting_for_choice(),
        "real sys_menu.nss must animate in and park in its select loop"
    );
    assert_eq!(
        vm.variables.get(b"$SYSTEM_menu_enable"),
        Some(&Value::Number(1.0))
    );

    // Right-click inside real `sys_menu.nss` clears `$SYSTEM_menu_enable` and closes the overlay!
    vm.right_click()?;
    for _ in 0..100 {
        run_until_idle(&mut vm)?;
        if !vm.is_overlay_active() {
            break;
        }
        let Some(next) = vm.next_deadline() else {
            break;
        };
        t = next.max(t + 1);
        vm.advance_to(t)?;
    }
    assert!(
        !vm.is_overlay_active(),
        "real sys_menu.nss must fade out and return cleanly to gameplay"
    );
    assert_eq!(
        vm.variables.get(b"$SYSTEM_menu_enable"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$SYSTEM_intrude"),
        Some(&Value::Number(0.0))
    );

    // Trigger real shipped `nss/sys_close.nss` via `open_overlay`, then cancel via right-click!
    assert!(vm.open_overlay(b"nss/sys_close.nss", true)?);
    assert!(vm.is_overlay_active());
    for _ in 0..100 {
        run_until_idle(&mut vm)?;
        if vm.waiting_for_choice() || !vm.is_overlay_active() {
            break;
        }
        let Some(next) = vm.next_deadline() else {
            break;
        };
        t = next.max(t + 1);
        vm.advance_to(t)?;
    }
    assert!(
        vm.is_overlay_active() && vm.waiting_for_choice(),
        "real sys_close.nss must park in its confirmation select loop"
    );
    vm.right_click()?;
    for _ in 0..100 {
        run_until_idle(&mut vm)?;
        if !vm.is_overlay_active() {
            break;
        }
        let Some(next) = vm.next_deadline() else {
            break;
        };
        t = next.max(t + 1);
        vm.advance_to(t)?;
    }
    assert!(
        !vm.is_overlay_active(),
        "right-click must cancel real sys_close.nss via $SYSTEM_r_button_down and return to gameplay"
    );
    Ok(())
}

#[test]
fn close_requested_during_skip_and_movie_does_not_exit_and_overlay_right_click_respects_menu_lock(
) -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("clip.nut"),
        include_bytes!("../fixtures/movie_timestamps.nut"),
    )?;
    fs::write(
        root.path().join("close.nss"),
        br#"
chapter main {
    $close_overlay_entered = 1;
    $SYSTEM_menu_close_enable = 1;
    select {
        if (!$SYSTEM_menu_close_enable || $SYSTEM_r_button_down) { break; }
    }
}
"#,
    )?;
    fs::write(
        root.path().join("menu.nss"),
        br#"
chapter main {
    $SYSTEM_menu_enable = 1;
    $SYSTEM_menu_lock = 1;
    select {
        if ($unlock_now) { $SYSTEM_menu_lock = 0; $unlock_now = 0; }
        if (!$SYSTEM_menu_enable) { break; }
    }
}
"#,
    )?;
    fs::write(
        root.path().join("main.nss"),
        br#"
chapter main {
    $SYSTEM_script_close = "close.nss";
    $SYSTEM_script_menu = "menu.nss";
    WaitKey(-1);
    MoviePlay("clip.nut", true);
    WaitKey(-1);
    $SYSTEM_script_close = "";
    WaitKey(-1);
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, Arc::clone(&vfs), Box::new(HeadlessHost::new()));
    run_until_idle(&mut vm)?;

    // 1. CloseRequested while `$SYSTEM_skip != 0` must cancel skip and return `Ok(true)` (handled),
    //    NEVER `Ok(false)` (which would exit the emulator).
    vm.variables.set(b"$SYSTEM_skip", Value::Number(1.0))?;
    vm.set_skip(true);
    assert_eq!(vm.system().skip, 1);
    assert!(
        vm.close_requested()?,
        "CloseRequested during active skip with script_close configured must NOT exit"
    );
    assert_eq!(vm.system().skip, 0);
    assert!(!vm.is_overlay_active());

    // 2. Advance into `MoviePlay`: CloseRequested during foreground MoviePlay must NOT exit!
    vm.key_pressed();
    run_until_idle(&mut vm)?;
    assert!(vm.waiting_for_movie());
    assert!(
        vm.close_requested()?,
        "CloseRequested during foreground MoviePlay with script_close configured must NOT exit"
    );
    assert!(!vm.is_overlay_active());
    // Interrupt movie and park at second WaitKey.
    vm.key_pressed();
    run_until_idle(&mut vm)?;
    assert!(!vm.waiting_for_movie());

    // 3. Open menu overlay with `$SYSTEM_menu_lock = 1`: right-click must NOT clear `$SYSTEM_menu_enable`
    //    while locked (native `0x459DB0` -> `0x45BA50` -> `0x466EC0`).
    assert!(vm.open_overlay(b"menu.nss", false)?);
    run_until_idle(&mut vm)?;
    assert!(vm.is_overlay_active() && vm.waiting_for_choice());
    assert!(vm.system().menu_lock);
    vm.right_click()?;
    run_until_idle(&mut vm)?;
    assert!(
        vm.is_overlay_active(),
        "right-click in overlay must not clear $SYSTEM_menu_enable while $SYSTEM_menu_lock is set"
    );
    assert_eq!(
        vm.variables.get(b"$SYSTEM_menu_enable"),
        Some(&Value::Number(1.0))
    );

    // 4. Native `0x466CC0`: `$SYSTEM_text_erase` / `toggle_text_erase()` is gated only by
    //    `$SYSTEM_text_erase_lock`, NOT `$SYSTEM_menu_lock`!
    vm.toggle_text_erase();
    assert!(vm.system().text_erase);
    vm.toggle_text_erase();
    assert!(!vm.system().text_erase);

    // 5. Unlock `$SYSTEM_menu_lock = 0` via guest script: now right-click clears `$SYSTEM_menu_enable` and closes overlay.
    vm.variables.set(b"$unlock_now", Value::Number(1.0))?;
    // First right-click wakes select while still locked -> script unlocks `$SYSTEM_menu_lock = 0`.
    vm.right_click()?;
    run_until_idle(&mut vm)?;
    assert!(vm.is_overlay_active());
    assert!(!vm.system().menu_lock);
    // Second right-click while unlocked clears `$SYSTEM_menu_enable` and closes the overlay.
    vm.right_click()?;
    run_until_idle(&mut vm)?;
    assert!(!vm.is_overlay_active());

    // 6. Advance gameplay to `$SYSTEM_script_close = ""`: `close_requested()` returns `Ok(false)` to exit.
    vm.key_pressed();
    run_until_idle(&mut vm)?;
    assert!(!vm.close_requested()?);
    Ok(())
}

#[test]
fn stale_video_capture_cleared_on_overlay_close_and_save_thumbnail_propagates_io_errors(
) -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("menu.nss"),
        br#"
chapter main {
    $menu_ran = 1;
}
"#,
    )?;
    fs::write(
        root.path().join("main.nss"),
        br#"
chapter main {
    $SYSTEM_script_menu = "menu.nss";
    CreateColor("bg", 10, 0, 0, 800, 600, #FF0000);
    WaitKey(-1);
    CreateColor("bg", 10, 0, 0, 800, 600, #0000FF);
    Save(1);
    CreateTexture("vid_tex", 20, 0, 0, VIDEO);
    WaitKey(-1);
    DeleteSaveFile(1);
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, Arc::clone(&vfs), Box::new(HeadlessHost::new()));
    run_until_idle(&mut vm)?;

    // Open and close overlay while background is RED (captures RED into `VIDEO`).
    assert!(vm.open_overlay(b"menu.nss", false)?);
    run_until_idle(&mut vm)?;
    assert!(!vm.is_overlay_active());
    assert_eq!(vm.variables.get(b"$menu_ran"), Some(&Value::Number(1.0)));

    // Resume gameplay: background changes to BLUE, then Save(1) and CreateTexture("VIDEO") run!
    vm.key_pressed();
    run_until_idle(&mut vm)?;

    // Thumbnail MUST be BLUE (not stale RED from the earlier closed overlay!).
    let npsi = vm
        .host()
        .read_user_file(b"save/0001/thum.npf")?
        .expect("Save(1) must write save/0001/thum.npf");
    let thumb = decode_npsi(&npsi)?;
    assert_eq!((thumb.width, thumb.height), (100, 75));
    assert_eq!(
        &thumb.pixels[0..4],
        &[0xFF, 0x00, 0x00, 0xFF],
        "post-overlay Save(1) thumbnail must capture live blue gameplay, not stale red VIDEO"
    );

    // Gameplay `CreateTexture(..., VIDEO)` must also reflect live BLUE gameplay!
    let vid_tex = vm.active_scene().unwrap().texture(b"vid_tex").unwrap();
    assert_eq!(&vid_tex.surface.pixels[0..4], &[0xFF, 0x00, 0x00, 0xFF]);

    // `DeleteSaveFile(1)` must remove `save/0001/thum.npf` on `HeadlessHost` too.
    vm.key_pressed();
    run_until_idle(&mut vm)?;
    assert_eq!(vm.host().read_user_file(b"save/0001/thum.npf")?, None);

    // Verify real disk I/O errors during `write_save_thumbnail` propagate rather than being swallowed!
    struct FailingThumbHost {
        inner: HeadlessHost,
    }
    impl Host for FailingThumbHost {
        fn wall_datetime(&self) -> chaos_interpreter::host::WallDateTime {
            self.inner.wall_datetime()
        }
        fn unix_time_secs(&self) -> i64 {
            self.inner.unix_time_secs()
        }
        fn milli_time_ms(&self) -> u64 {
            self.inner.milli_time_ms()
        }
        fn audio(&self) -> &dyn chaos_interpreter::sound::AudioBackend {
            self.inner.audio()
        }
        fn audio_mut(&mut self) -> &mut dyn chaos_interpreter::sound::AudioBackend {
            self.inner.audio_mut()
        }
        fn write_save(&mut self, slot: u32, bytes: &[u8]) -> Result<()> {
            self.inner.write_save(slot, bytes)
        }
        fn write_common(&mut self, bytes: &[u8]) -> Result<()> {
            self.inner.write_common(bytes)
        }
        fn write_user_file(&mut self, _path: &[u8], _bytes: &[u8]) -> Result<()> {
            anyhow::bail!("simulated disk full writing thumbnail")
        }
        fn supports_user_files(&self) -> bool {
            true
        }
    }

    fs::write(
        root.path().join("save_fail.nss"),
        b"\nchapter main {\n    CreateColor(\"c\", 1, 0, 0, 10, 10, WHITE);\n    Save(2);\n}\n",
    )?;
    let vfs2 = Vfs::mount(root.path())?;
    let ctx2 = ScriptContext::load(&vfs2, b"save_fail.nss", b"main")?;
    let mut vm2 = Vm::with_host(
        &ctx2,
        vfs2,
        Box::new(FailingThumbHost {
            inner: HeadlessHost::new(),
        }),
    );
    let err = run_until_idle(&mut vm2).expect_err(
        "Save(2) must propagate thumbnail write errors when supports_user_files() is true",
    );
    assert!(format!("{err:#}").contains("simulated disk full"));
    Ok(())
}

#[test]
fn play_speed_scales_bounded_action_wait_timeouts_and_sub_1ms_wait() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("ov.nss"),
        br#"
chapter main {
    CreateColor("ov_box", 10, 0, 0, 10, 10, WHITE);
    Move("ov_box", 2000, 200, 0, null, false);
    WaitAction("ov_box", 300);
    $ov_done = 1;
}
"#,
    )?;
    fs::write(
        root.path().join("main.nss"),
        br#"
chapter main {
    $SYSTEM_skip_absolute = true;
    #SYSTEM_play_speed = 5;
    CreateColor("box", 10, 0, 0, 10, 10, WHITE);
    Move("box", 2000, 200, 0, null, 400);
    $after_inline = 1;
    #SYSTEM_play_speed = 3;
    Move("box", 4000, 400, 0, null, false);
    WaitAction("box", 640);
    $after_skip_rescale = 1;
    Wait(10);
    $after_tiny_wait = 1;
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, Arc::clone(&vfs), Box::new(HeadlessHost::new()));
    run_until_idle(&mut vm)?;

    // 1. At `#SYSTEM_play_speed = 5` (2.0x), inline `Move(..., 400)` timeout wakes at 200 ms, not 400 ms.
    assert_eq!(vm.variables.get(b"$after_inline"), None);
    assert_eq!(vm.next_deadline(), Some(200));
    vm.advance_to(200)?;
    run_until_idle(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$after_inline"),
        Some(&Value::Number(1.0))
    );

    // 2. Now parked on `WaitAction("box", 640)` at 1.0x (deadline 200 + 640 = 840).
    //    Activating skip (`32.0x`) rescales remaining 640 ms timeout to ceil(640 / 32) = 20 ms -> 220!
    assert_eq!(vm.next_deadline(), Some(840));
    vm.set_skip(true);
    assert_eq!(vm.next_deadline(), Some(220));
    vm.advance_to(220)?;
    run_until_idle(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$after_skip_rescale"),
        Some(&Value::Number(1.0))
    );
    // 3. `Wait(10)` under skip (`32.0x`) computes floor(10 / 32) = 0 ms -> completes immediately at t=220!
    assert_eq!(
        vm.variables.get(b"$after_tiny_wait"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.guest_time_ms(), 220);

    // 4. Overlay mode `400` uses 1.5x (`dbl_566C90`): `WaitAction("ov_box", 300)` wakes at 220 + 200 = 420!
    vm.set_skip(false);
    assert!(vm.open_overlay(b"ov.nss", true)?);
    run_until_idle(&mut vm)?;
    assert_eq!(vm.variables.get(b"$ov_done"), None);
    assert_eq!(vm.next_deadline(), Some(420));
    vm.advance_to(420)?;
    run_until_idle(&mut vm)?;
    assert_eq!(vm.variables.get(b"$ov_done"), Some(&Value::Number(1.0)));
    assert!(!vm.is_overlay_active());
    Ok(())
}

#[test]
fn last_text_survives_k_save_restore_and_br_newline_slots() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("main.nss"),
        concat!(
            "\r\nchapter main {\r\n",
            "    CreateWindow(\"box\", 100, 0, 0, 600, 200, true);\r\n",
            "<PRE box>\r\n",
            "[t1]\r\n",
            "Hello<BR>\r\n",
            "World<k>AfterK\r\n",
            "</PRE>\r\n",
            "    LoadText(\"main\", \"box\", \"t1\", 600, 200, 0, 28);\r\n",
            "    Request(\"@t1\", Enter);\r\n",
            "    WaitText(\"@t1\", null);\r\n",
            "}\r\n",
        ),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, Arc::clone(&vfs), Box::new(HeadlessHost::new()));
    vm.variables
        .set(b"$SYSTEM_text_interval", Value::Number(10.0))?;
    run_until_idle(&mut vm)?;

    // Reveal first segment `Hello<BR>\r\nWorld` up to `<k>`.
    vm.advance_to(500)?;
    run_until_idle(&mut vm)?;
    assert!(vm.waiting_for_text_input());
    // `<BR>\r\n` must NOT truncate `$SYSTEM_last_text` to `"Hello"`.
    assert_eq!(
        vm.variables.get(b"$SYSTEM_last_text"),
        Some(&Value::Text(b"HelloWorld".to_vec()))
    );

    // Advance past `<k>`, immediately Save BEFORE `AfterK` reveals, then Load!
    vm.key_pressed();
    let snap = Snapshot::capture(&vm, None)?;
    let mut restored = Vm::with_host(&ctx, Arc::clone(&vfs), Box::new(HeadlessHost::new()));
    restored.restore_snapshot(&snap)?;

    // Advance restored VM to reveal `AfterK`: `$SYSTEM_last_text` MUST update to `"AfterK"`!
    restored.advance_to(1000)?;
    run_until_idle(&mut restored)?;
    assert_eq!(
        restored.variables.get(b"$SYSTEM_last_text"),
        Some(&Value::Text(b"AfterK".to_vec()))
    );
    Ok(())
}

#[test]
fn overlay_suspends_playing_scene_movie_and_mid_overlay_save_load_resumes_it() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("clip.nut"),
        include_bytes!("../fixtures/movie_timestamps.nut"),
    )?;
    let wav = wav_1s_mono();
    fs::write(root.path().join("se.wav"), &wav)?;
    fs::write(root.path().join("voice.wav"), &wav)?;

    fs::write(
        root.path().join("ov_save.nss"),
        br#"
chapter main {
    Wait(500);
    Save(1);
    WaitKey(-1);
}
"#,
    )?;
    fs::write(
        root.path().join("main.nss"),
        concat!(
            "\r\nchapter main {\r\n",
            "    $SYSTEM_script_menu = \"ov_save.nss\";\r\n",
            "    CreateMovie(\"mv\", 10, 0, 0, false, false, \"clip.nut\");\r\n",
            "    Request(\"mv\", Play);\r\n",
            "    CreateSound(\"se\", SE, \"se\");\r\n",
            "    Request(\"se\", Play);\r\n",
            "    CreateWindow(\"box\", 100, 0, 0, 400, 200, true);\r\n",
            "<PRE box>\r\n",
            "[t1]\r\n",
            "<voice name=\"hero\" class=\"hero\" src=\"voice\">Hi!\r\n",
            "</PRE>\r\n",
            "    LoadText(\"main\", \"box\", \"t1\", 400, 200, 0, 28);\r\n",
            "    Request(\"@t1\", Enter);\r\n",
            "    WaitKey(-1);\r\n",
            "}\r\n",
        ),
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    run_until_idle(&mut vm)?;
    // Advance 100 ms so movie, SE, and `<voice>` are all actively playing mid-stream.
    vm.advance_to(100)?;
    run_until_idle(&mut vm)?;
    let mv_pts_before = vm
        .gameplay_scene()
        .unwrap()
        .movie(b"mv")
        .unwrap()
        .frame_pts_us();
    assert!(vm
        .gameplay_scene()
        .unwrap()
        .movie(b"mv")
        .unwrap()
        .is_playing());
    let se_id = vm
        .gameplay_scene()
        .unwrap()
        .sounds()
        .get(b"se")
        .unwrap()
        .sound_id();
    assert!(vm.host().audio().is_playing(se_id));

    // Open overlay: gameplay movie, SE, and `<voice>` pause while overlay runs for 2000 ms!
    assert!(vm.open_overlay(b"ov_save.nss", false)?);
    run_until_idle(&mut vm)?;
    assert!(!vm.host().audio().is_playing(se_id));
    vm.advance_to(2100)?;
    run_until_idle(&mut vm)?;
    assert_eq!(vm.gameplay_clock_ms(), 100);
    assert_eq!(
        vm.gameplay_scene()
            .unwrap()
            .movie(b"mv")
            .unwrap()
            .frame_pts_us(),
        mv_pts_before,
        "gameplay scene movie must stay frozen while overlay runs past its duration"
    );
    assert!(
        vm.gameplay_scene()
            .unwrap()
            .movie(b"mv")
            .unwrap()
            .is_playing(),
        "suspended gameplay movie must retain logical Playing state for mid-overlay Save"
    );
    assert_eq!(vm.host().audio().position_ms(se_id), 100);

    // Grab the slot 1 save written mid-overlay, then close overlay and confirm live resume too.
    let saved_bytes = vm
        .host()
        .read_save(1)?
        .expect("mid-overlay Save(1) written");
    vm.key_pressed();
    run_until_idle(&mut vm)?;
    assert!(!vm.is_overlay_active());
    assert!(vm.host().audio().is_playing(se_id));
    assert_eq!(vm.host().audio().position_ms(se_id), 100);
    vm.advance_to(2164)?;
    run_until_idle(&mut vm)?;
    assert_eq!(vm.gameplay_clock_ms(), 164);
    assert!(
        vm.gameplay_scene()
            .unwrap()
            .movie(b"mv")
            .unwrap()
            .frame_pts_us()
            > mv_pts_before
            || vm
                .gameplay_scene()
                .unwrap()
                .movie(b"mv")
                .unwrap()
                .is_finished(),
        "gameplay movie must resume sampling after overlay closes"
    );

    // Load the mid-overlay snapshot into a fresh VM: movie, SE, and `<voice>` must all resume Playing!
    let mut loaded = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    loaded.host_mut().write_save(1, &saved_bytes)?;
    loaded.load_save(1, false)?;
    assert!(!loaded.is_overlay_active());
    assert!(loaded
        .gameplay_scene()
        .unwrap()
        .movie(b"mv")
        .unwrap()
        .is_playing());
    let loaded_se = loaded
        .gameplay_scene()
        .unwrap()
        .sounds()
        .get(b"se")
        .unwrap()
        .sound_id();
    assert!(loaded.host().audio().is_playing(loaded_se));
    assert_eq!(loaded.host().audio().position_ms(loaded_se), 100);
    Ok(())
}

#[test]
fn reset_from_inside_overlay_tears_down_both_contexts_and_preserves_logo_and_read_text(
) -> Result<()> {
    let root = tempdir()?;
    let wav = wav_1s_mono();
    fs::write(root.path().join("bgm.wav"), &wav)?;
    fs::write(
        root.path().join("ov_reset.nss"),
        br#"
chapter main {
    CreateSound("ov_bgm", BGM, "bgm");
    Request("ov_bgm", Play);
    ClearScore(LOCAL);
    $Logo = 1;
    Reset();
}
"#,
    )?;
    fs::write(
        root.path().join("main.nss"),
        concat!(
            "\r\nchapter main {\r\n",
            "    if ($Logo == 1) { $saw_logo_after_reset = 1; }\r\n",
            "    CreateSound(\"gp_bgm\", BGM, \"bgm\");\r\n",
            "    Request(\"gp_bgm\", Play);\r\n",
            "    CreateWindow(\"box\", 100, 0, 0, 400, 200, true);\r\n",
            "<PRE box>\r\n",
            "[t1]\r\n",
            "ReadLine\r\n",
            "</PRE>\r\n",
            "    LoadText(\"main\", \"box\", \"t1\", 400, 200, 0, 28);\r\n",
            "    Request(\"@t1\", Enter);\r\n",
            "    WaitText(\"@t1\", null);\r\n",
            "    WaitKey(-1);\r\n",
            "}\r\n",
        ),
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    run_until_idle(&mut vm)?;
    vm.advance_to(500)?;
    run_until_idle(&mut vm)?;
    vm.read_text.visit(b"main.nss", b"ReadLine", 3);
    assert!(vm.read_text.is_read(b"main.nss", 3));
    let gp_bgm = vm
        .gameplay_scene()
        .unwrap()
        .sounds()
        .get(b"gp_bgm")
        .unwrap()
        .sound_id();
    assert!(vm.host().audio().is_playing(gp_bgm));

    // Trigger overlay that runs `ClearScore(LOCAL); $Logo = 1; Reset();` (like `nss/sys_reset.nss`).
    assert!(vm.open_overlay(b"ov_reset.nss", true)?);
    run_until_idle(&mut vm)?;
    assert!(!vm.is_overlay_active());
    assert!(!vm.host().audio().is_playing(gp_bgm));
    assert_eq!(vm.variables.get(b"$Logo"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$SYSTEM_intrude"),
        Some(&Value::Number(0.0))
    );
    assert!(vm.backlog.entries.is_empty());

    // Restart entry as `PlayerSession::reset` does: `$Logo = 1` and global `ReadTextMap` persist!
    vm.restart_entry(&ctx)?;
    run_until_idle(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$saw_logo_after_reset"),
        Some(&Value::Number(1.0))
    );
    assert!(vm.read_text.is_read(b"main.nss", 3));
    Ok(())
}

#[test]
fn expression_modulo_assign_min_neg1_does_not_panic() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("main.nss"),
        br#"
chapter main {
    $x = -2147483648;
    $x %= -1;
    $y = 10;
    $y %= 0.5;
}
"#,
    )?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_until_idle(&mut vm)?;
    assert_eq!(vm.variables.get(b"$x"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$y"), Some(&Value::Number(0.0)));
    Ok(())
}
