use anyhow::{bail, Result};
use chaos_interpreter::host::{
    DiskSaveStore, DisplayProfile, HeadlessHost, Host, HostRequest, WallDateTime,
};
use chaos_interpreter::image::{decode_npsi, encode_npsi, ImageSurface, SurfaceId};
use chaos_interpreter::render::{compose_cpu, Vulkan, FRAME_BYTES, FRAME_CLEAR};
use chaos_interpreter::save::Snapshot;
use chaos_interpreter::scene::{ScrollbarOrientation, ScrollbarStep};
use chaos_interpreter::script::vm::{Value, Vm};
use chaos_interpreter::script::ScriptContext;
use chaos_interpreter::sound::{AudioBackend, Category, SoftwareAudio};
use chaos_interpreter::vfs::Vfs;
use std::cell::RefCell;
use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use tempfile::tempdir;

fn run_until_pause(vm: &mut Vm, max_steps: usize) -> Result<()> {
    for _ in 0..max_steps {
        if vm.step()?.is_none() {
            return Ok(());
        }
    }
    let pos = vm.position().map(|(f, pc)| {
        format!(
            "{} / {} @{}",
            String::from_utf8_lossy(&vm.file(f).path),
            String::from_utf8_lossy(&vm.frame(f).name),
            pc
        )
    });
    bail!("VM did not pause within {max_steps} steps (at {pos:?})")
}

fn advance_until_choice(vm: &mut Vm, step_ms: u64, max_iters: usize) -> Result<()> {
    for _ in 0..max_iters {
        run_until_pause(vm, 50_000)?;
        if vm.waiting_for_choice() {
            return Ok(());
        }
        if vm.position().is_none() {
            bail!("VM terminated before reaching choice");
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms().saturating_add(step_ms));
        let target = next.max(vm.guest_time_ms().saturating_add(1));
        vm.advance_to(target)?;
    }
    bail!("VM did not reach choice within {max_iters} iterations")
}

fn run_to_completion_with_clock(vm: &mut Vm, max_iters: usize) -> Result<()> {
    for _ in 0..max_iters {
        run_until_pause(vm, 50_000)?;
        if vm.position().is_none() {
            return Ok(());
        }
        if vm.waiting_for_choice() {
            bail!("VM blocked at unexpected choice");
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms().saturating_add(16));
        let target = next.max(vm.guest_time_ms().saturating_add(1));
        vm.advance_to(target)?;
    }
    bail!("VM did not finish within {max_iters} iterations")
}

fn write_npsi_rgba(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
    assert_eq!(bgra.len(), (width * height * 4) as usize);
    let surface = ImageSurface {
        id: SurfaceId::next(),
        revision: 1,
        width: width as i32,
        height: height as i32,
        stride: (width as usize) * 4,
        pixels: bgra.to_vec(),
        has_alpha: true,
    };
    let bytes = encode_npsi(&surface);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn write_sine_wav(path: &Path, sample_rate: u32, duration_ms: u32, freq_hz: f32) -> Result<()> {
    let frames = (sample_rate as usize * duration_ms as usize) / 1000;
    let data_bytes = (frames * 2) as u32;
    let riff_size = 36 + data_bytes;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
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
    for i in 0..frames {
        let t = i as f32 / sample_rate as f32;
        let s = (2.0 * std::f32::consts::PI * freq_hz * t).sin();
        let sample = (s * 20_000.0) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, out)?;
    Ok(())
}

/// Host wrapper sharing a `DiskSaveStore`, deterministic `WallDateTime`, `SoftwareAudio`, and
/// recorded `HostRequest`s for end-to-end persistence and restart tests.
struct DiskTestHost {
    saves: DiskSaveStore,
    wall: WallDateTime,
    unix_secs: i64,
    guest_ms: u64,
    audio: SoftwareAudio,
    requests: Rc<RefCell<Vec<HostRequest>>>,
    display_profile: DisplayProfile,
}

impl DiskTestHost {
    fn new(root: &Path, requests: Rc<RefCell<Vec<HostRequest>>>) -> Self {
        Self::with_display_profile(root, requests, DisplayProfile::default())
    }

    fn with_display_profile(
        root: &Path,
        requests: Rc<RefCell<Vec<HostRequest>>>,
        display_profile: DisplayProfile,
    ) -> Self {
        Self {
            saves: DiskSaveStore::new(root.to_path_buf()),
            wall: WallDateTime {
                year: 2026,
                month: 5,
                day: 19,
                hour: 14,
                minute: 35,
                second: 42,
            },
            unix_secs: 1_779_201_342,
            guest_ms: 0,
            audio: SoftwareAudio::new(),
            requests,
            display_profile,
        }
    }
}

impl Host for DiskTestHost {
    fn wall_datetime(&self) -> WallDateTime {
        self.wall
    }
    fn unix_time_secs(&self) -> i64 {
        self.unix_secs
    }
    fn milli_time_ms(&self) -> u64 {
        self.guest_ms
    }
    fn set_guest_time_ms(&mut self, ms: u64) {
        self.guest_ms = ms;
    }
    fn audio(&self) -> &dyn AudioBackend {
        &self.audio
    }
    fn audio_mut(&mut self) -> &mut dyn AudioBackend {
        &mut self.audio
    }
    fn save_exists(&self, slot: u32) -> bool {
        self.saves.save_exists(slot)
    }
    fn write_save(&mut self, slot: u32, bytes: &[u8]) -> Result<()> {
        self.saves.write_save(slot, bytes)
    }
    fn read_save(&self, slot: u32) -> Result<Option<Vec<u8>>> {
        self.saves.read_save(slot)
    }
    fn delete_save(&mut self, slot: u32) -> Result<()> {
        self.saves.delete_save(slot)
    }
    fn write_common(&mut self, bytes: &[u8]) -> Result<()> {
        self.saves.write_common(bytes)
    }
    fn read_common(&self) -> Result<Option<Vec<u8>>> {
        self.saves.read_common()
    }
    fn read_user_file(&self, path: &[u8]) -> Result<Option<Vec<u8>>> {
        self.saves.read_user_file(path, &self.save_path())
    }
    fn write_user_file(&mut self, path: &[u8], bytes: &[u8]) -> Result<()> {
        self.saves.write_user_file(path, &self.save_path(), bytes)
    }
    fn supports_user_files(&self) -> bool {
        true
    }
    fn display_profile(&self) -> DisplayProfile {
        self.display_profile
    }
    fn on_request(&mut self, request: HostRequest) {
        self.requests.borrow_mut().push(request);
    }
}

#[test]
fn scrollbar_create_set_value_requests_drag_track_wheel_and_keys() -> Result<()> {
    let dir = tempdir()?;
    let thumb_px = vec![0xFFu8; 10 * 10 * 4];
    write_npsi_rgba(&dir.path().join("thumb.bmp"), 10, 10, &thumb_px)?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    LoadImage("IMG_THUMB", "thumb.bmp");
    CreateScrollbar("HBAR", 100, 100, 50, 200, 50, 500, HORIZON, "IMG_THUMB");
    CreateScrollbar("VBAR", 100, 300, 40, 300, 240, 0, VERTICAL, "thumb.bmp");
    CreateScrollbar("HIDDEN", 100, 100, 50, 200, 50, 0, HORIZON, "IMG_THUMB");
    CreateScrollbar("DEGEN", 100, 10, 10, 10, 10, 500, HORIZON, "thumb.bmp");
    Fade("HIDDEN", 0, 0, null, true);
    SetScrollbar("VBAR", "VBAR");
    CreateChoice("BTN");
    CreateColor("BTN/MouseUsual/hit", 90, 10, 50, 40, 20, WHITE);
    SetNextFocus("BTN/MouseUsual/hit", "HBAR", RIGHT);
    SetNextFocus("HBAR", "BTN/MouseUsual/hit", UP);

    $missing = ScrollbarValue("DOES_NOT_EXIST");
    $degen = ScrollbarValue("DEGEN");
    $h_init = ScrollbarValue("HBAR");
    $v_init = ScrollbarValue("VBAR");
    Request("HBAR", Increment);
    $h_after_inc = ScrollbarValue("HBAR");
    Request("HBAR", Decrement);
    $h_after_dec = ScrollbarValue("HBAR");
    Request("HBAR", Next);
    $h_after_next = ScrollbarValue("HBAR");
    Request("HBAR", Prev);
    $h_after_prev = ScrollbarValue("HBAR");

    // Re-create HBAR disabled (like sys_config.nss) to test drag + focused arrow stepping.
    CreateScrollbar("HBAR", 100, 100, 50, 200, 50, 500, HORIZON, "IMG_THUMB");
    SetNextFocus("BTN/MouseUsual/hit", "HBAR", RIGHT);
    SetNextFocus("HBAR", "BTN/MouseUsual/hit", UP);

    $done = 0;
    while (!$done) {
        select {
            $h_live = ScrollbarValue("HBAR");
            $v_live = ScrollbarValue("VBAR");
            case HBAR { $h_cases += 1; }
            case VBAR { $v_cases += 1; }
            case BTN { $done = 1; }
        }
    }
}
"#,
    )?;

    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    advance_until_choice(&mut vm, 16, 100)?;

    assert_eq!(vm.variables.get(b"$missing"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$degen"), Some(&Value::Number(0.0)));
    let h_init = match vm.variables.get(b"$h_init") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $h_init: {other:?}"),
    };
    assert!((h_init - 49.0 / 99.0).abs() < 1e-6, "h_init={h_init}");
    let h_inc = match vm.variables.get(b"$h_after_inc") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $h_after_inc: {other:?}"),
    };
    assert!(h_inc > h_init);
    assert_eq!(
        vm.variables.get(b"$h_after_dec"),
        Some(&Value::Number(h_init))
    );
    let h_next = match vm.variables.get(b"$h_after_next") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $h_after_next: {other:?}"),
    };
    assert!(h_next > h_inc);
    let h_prev = match vm.variables.get(b"$h_after_prev") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $h_after_prev: {other:?}"),
    };
    assert!(h_prev < h_next);

    // Check scrollbar properties.
    {
        let scene = vm.scene().unwrap();
        let hbar = scene.scrollbar(b"HBAR").unwrap();
        assert_eq!(hbar.orientation, ScrollbarOrientation::Horizontal);
        assert!(!hbar.enabled);
        let vbar = scene.scrollbar(b"VBAR").unwrap();
        assert_eq!(vbar.orientation, ScrollbarOrientation::Vertical);
        assert!(vbar.enabled);
    }

    // Press on HBAR thumb (around x=149, y=50) and drag right to x=190.
    // HIDDEN sits at the exact same coords with opacity=0 and must NOT swallow the press!
    vm.pointer_press(Some((152, 54)));
    run_until_pause(&mut vm, 500)?;
    vm.pointer(Some((190, 54)));
    run_until_pause(&mut vm, 500)?;
    vm.pointer_release(Some((190, 54)));
    let h_dragged = match vm.variables.get(b"$h_live") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $h_live: {other:?}"),
    };
    assert!(
        h_dragged > 0.75,
        "expected drag right > 0.75, got {h_dragged}"
    );
    assert_eq!(
        vm.scene().unwrap().scrollbar(b"HIDDEN").unwrap().position,
        0
    );

    // Click HBAR track to the left of the thumb (x=110, y=54) -> steps Prev WITHOUT warping cursor (`0x44FBB0`).
    vm.click(Some((110, 54)));
    assert_eq!(
        vm.last_cursor(),
        (110, 54),
        "track click on disabled scrollbar must not warp cursor"
    );
    run_until_pause(&mut vm, 500)?;
    let h_track_left = match vm.variables.get(b"$h_live") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $h_live after track click: {other:?}"),
    };
    assert!(h_track_left < h_dragged);

    // Track click just to the left of the thumb moves the thumb under the cursor and immediately
    // engages dragging (`0x44FBB0` LABEL_26).
    let thumb_x = vm.scene().unwrap().scrollbar(b"HBAR").unwrap().x;
    vm.pointer_press(Some((thumb_x - 2, 54)));
    run_until_pause(&mut vm, 500)?;
    let after_catch = vm.scene().unwrap().scrollbar(b"HBAR").unwrap().position;
    vm.pointer(Some((185, 54)));
    run_until_pause(&mut vm, 500)?;
    let after_catch_drag = vm.scene().unwrap().scrollbar(b"HBAR").unwrap().position;
    vm.pointer_release(Some((185, 54)));
    assert!(
        after_catch_drag > after_catch,
        "track click that brings thumb under pointer should engage immediate drag ({after_catch} -> {after_catch_drag})"
    );

    // Mouse wheel down scrolls enabled vertical VBAR (and does not move disabled HBAR).
    vm.mouse_wheel(-1)?;
    run_until_pause(&mut vm, 500)?;
    let v_after_wheel = match vm.variables.get(b"$v_live") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $v_live: {other:?}"),
    };
    assert!(v_after_wheel > 0.0);

    // PageDown / End / Home step enabled VBAR.
    vm.page_key(ScrollbarStep::Next)?;
    run_until_pause(&mut vm, 500)?;
    let v_after_pgdn = match vm.variables.get(b"$v_live") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $v_live after pgdn: {other:?}"),
    };
    assert!(v_after_pgdn > v_after_wheel);

    vm.page_key(ScrollbarStep::End)?;
    run_until_pause(&mut vm, 500)?;
    assert_eq!(vm.variables.get(b"$v_live"), Some(&Value::Number(1.0)));

    vm.page_key(ScrollbarStep::Home)?;
    run_until_pause(&mut vm, 500)?;
    assert_eq!(vm.variables.get(b"$v_live"), Some(&Value::Number(0.0)));

    // SetNextFocus from BTN -> HBAR (RIGHT), then arrow LEFT steps disabled HBAR and warps cursor.
    vm.pointer(Some((20, 55)));
    let warped = vm.navigate(b"RIGHT");
    assert!(warped.is_some());
    let before_left = vm.scene().unwrap().scrollbar(b"HBAR").unwrap().position;
    let step_warp = vm.navigate(b"LEFT");
    assert!(
        step_warp.is_some(),
        "stepping disabled scrollbar should warp cursor"
    );
    run_until_pause(&mut vm, 500)?;
    let after_left = vm.scene().unwrap().scrollbar(b"HBAR").unwrap().position;
    assert_eq!(after_left, before_left - 1);

    // Snapshot round-trip while HBAR is focused & positioned.
    let snap = Snapshot::capture(&vm, None)?;
    let json = snap.to_json_bytes()?;
    let decoded = Snapshot::from_json_bytes(&json)?;
    let mut fresh = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    decoded.restore(&mut fresh)?;
    assert_eq!(
        fresh.scene().unwrap().scrollbar(b"HBAR").unwrap().position,
        after_left
    );
    assert!(fresh.scene().unwrap().scrollbar(b"VBAR").unwrap().enabled);

    // Hiding a focused/dragged scrollbar mid-drag (e.g. tab switch or background worker) must
    // drop drag cleanly and must NOT deadlock keyboard focus navigation!
    {
        let hide_dir = tempdir()?;
        write_npsi_rgba(&hide_dir.path().join("thumb.bmp"), 10, 10, &thumb_px)?;
        fs::write(
            hide_dir.path().join("hide.nss"),
            br#"
chapter main {
    CreateScrollbar("HBAR", 100, 100, 50, 200, 50, 500, HORIZON, "thumb.bmp");
    SetAlias("HBAR", "HBAR");
    CreateChoice("BTN");
    CreateColor("BTN/MouseUsual/hit", 90, 10, 50, 40, 20, WHITE);
    SetNextFocus("BTN/MouseUsual/hit", "HBAR", RIGHT);
    SetNextFocus("HBAR", "BTN/MouseUsual/hit", UP);
    CreateProcess("hider", 0, 0, 0, "HideLater");
    Request("hider", Start);
    $done = 0;
    while (!$done) {
        select {
            case HBAR { }
            case BTN { $done = 1; }
        }
    }
}

function HideLater() {
    Wait(20);
    Fade("@HBAR", 0, 0, null, true);
}
"#,
        )?;
        let hvfs = Vfs::mount(hide_dir.path())?;
        let hctx = ScriptContext::load(&hvfs, b"hide.nss", b"main")?;
        let mut hvm = Vm::with_vfs(&hctx, Arc::clone(&hvfs));
        advance_until_choice(&mut hvm, 1, 50)?;
        // Focus HBAR via BTN -> RIGHT, then start dragging HBAR.
        hvm.pointer(Some((20, 55)));
        assert!(hvm.navigate(b"RIGHT").is_some());
        let (hx, hy) = {
            let b = hvm.scene().unwrap().scrollbar(b"HBAR").unwrap();
            (b.x + 2, b.y + 2)
        };
        hvm.pointer_press(Some((hx, hy)));
        let pos_before_hide = hvm.scene().unwrap().scrollbar(b"HBAR").unwrap().position;
        // Advance clock past Wait(20) so background worker hides HBAR while button is still held!
        let hide_t = hvm.guest_time_ms() + 25;
        hvm.advance_to(hide_t)?;
        run_until_pause(&mut hvm, 500)?;
        assert_eq!(hvm.scene().unwrap().scrollbar(b"HBAR").unwrap().opacity, 0);
        // Subsequent drag motion must NOT move the hidden scrollbar and must drop drag cleanly.
        hvm.pointer(Some((190, hy)));
        assert_eq!(
            hvm.scene().unwrap().scrollbar(b"HBAR").unwrap().position,
            pos_before_hide
        );
        // Navigating RIGHT from BTN must NOT jump onto hidden scrollbar HBAR.
        hvm.pointer(Some((20, 55)));
        assert!(
            hvm.navigate(b"RIGHT").is_none(),
            "SetNextFocus must not jump onto hidden scrollbar HBAR"
        );
        // Clicking BTN finishes cleanly.
        hvm.click(Some((20, 55)));
        run_until_pause(&mut hvm, 500)?;
        assert_eq!(hvm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    }

    // Click BTN to exit select cleanly.
    fresh.click(Some((20, 55)));
    run_until_pause(&mut fresh, 500)?;
    assert_eq!(fresh.variables.get(b"$done"), Some(&Value::Number(1.0)));
    Ok(())
}

#[test]
fn backlog_view_rendering_scrolling_voice_replay_and_close_past_bottom() -> Result<()> {
    let dir = tempdir()?;
    let thumb_px = vec![0xFFu8; 12 * 16 * 4];
    write_npsi_rgba(&dir.path().join("bar.bmp"), 12, 16, &thumb_px)?;
    let icon_px = vec![0xFFu8; 16 * 16 * 4];
    write_npsi_rgba(&dir.path().join("spk001.bmp"), 16, 16, &icon_px)?;
    write_npsi_rgba(&dir.path().join("spk002.bmp"), 16, 16, &icon_px)?;
    write_npsi_rgba(&dir.path().join("spk003.bmp"), 16, 16, &icon_px)?;
    write_sine_wav(&dir.path().join("voice/line1.wav"), 44_100, 400, 440.0)?;
    write_sine_wav(&dir.path().join("voice/line2.wav"), 44_100, 400, 880.0)?;

    fs::create_dir_all(dir.path().join("system"))?;
    fs::write(
        dir.path().join("system/system.ini"),
        b"[\x83\x6f\x83\x62\x83\x4e\x83\x8d\x83\x4f]\r\nword_in_row=30\r\nscript=nss/backlog_ui.nss\r\nicon_voice=spk%03d.bmp#3\r\n[\x83\x7b\x83\x43\x83\x58]\r\npath=voice/\r\n",
    )?;
    fs::create_dir_all(dir.path().join("nss"))?;
    fs::write(
        dir.path().join("nss/main.nss"),
        br#"
chapter main {
    $i = 1;
    while ($i <= 10) {
        if ($i == 9) {
            SetBacklog("Voiced line nine", "line1", "cls");
        } else if ($i == 10) {
            SetBacklog("Voiced line ten", "line2", "cls");
        } else {
            SetBacklog("Plain row", null, null);
        }
        $i += 1;
    }
    WaitKey();
    $after = 1;
}
"#,
    )?;
    fs::write(
        dir.path().join("nss/backlog_ui.nss"),
        br#"
chapter main {
    $SYSTEM_backlog_row_max = 5;
    $SYSTEM_backlog_voice_icon_x = 40;
    $SYSTEM_backlog_position_x = 90;
    $SYSTEM_backlog_position_y = 50;
    $SYSTEM_backlog_row_interval = 30;
    $SYSTEM_backlog_character_width = 12;
    CreateScrollbar("BAR", 100, 730, 396, 730, 46, 0, VERTICAL, "bar.bmp");
    CreateBacklog("backlog", 100);
    // Native `0x403F80`: a second CreateBacklog while already active must be rejected.
    CreateBacklog("backlog_dup", 100);
    SetScrollbar("BAR", "backlog");
    $SYSTEM_backlog_enable = true;
    while (EnableBacklog() && $SYSTEM_backlog_enable) {
        select {
            if (!EnableBacklog() || !$SYSTEM_backlog_enable)) { break; }
            case BAR { }
        }
    }
    Delete("backlog");
    $SYSTEM_backlog_enable = false;
    $backlog_closed += 1;
}
"#,
    )?;

    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"nss/main.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    run_until_pause(&mut vm, 500)?;
    assert_eq!(vm.backlog.rows(), 10);

    // Locked backlog (`$SYSTEM_backlog_lock = 1`) must block wheel-up, PageUp, and UP triggers.
    vm.variables
        .set(b"$SYSTEM_backlog_lock", Value::Number(1.0))?;
    vm.mouse_wheel(1)?;
    assert!(
        !vm.is_overlay_active(),
        "wheel-up must NOT open backlog while $SYSTEM_backlog_lock=1"
    );
    vm.page_key(ScrollbarStep::Prev)?;
    assert!(
        !vm.is_overlay_active(),
        "PageUp must NOT open backlog while $SYSTEM_backlog_lock=1"
    );
    let _ = vm.navigate(b"UP");
    assert!(
        !vm.is_overlay_active(),
        "UP must NOT open backlog while $SYSTEM_backlog_lock=1"
    );

    // Unlock and open via wheel-up!
    vm.variables
        .set(b"$SYSTEM_backlog_lock", Value::Number(0.0))?;
    vm.mouse_wheel(1)?;
    assert!(
        vm.is_overlay_active(),
        "wheel-up should open backlog overlay once unlocked"
    );
    advance_until_choice(&mut vm, 16, 50)?;
    assert!(
        vm.active_scene()
            .unwrap()
            .backlog_view(b"backlog_dup")
            .is_none(),
        "duplicate CreateBacklog while already active must be rejected (`0x403F80`)"
    );

    // Check rendered backlog view surface has non-zero pixels & 2 visible voice icons (rows 9 & 10 -> visible idx 3 & 4).
    let (pixels_bottom, voice_btn_1, voice_btn_2) = {
        let scene = vm.active_scene().unwrap();
        let bv = scene.backlog_view(b"backlog").unwrap();
        assert_eq!(bv.visible_row_count, 5);
        assert_eq!(bv.visible_voices.len(), 2);
        let non_zero = bv.surface.pixels.iter().filter(|&&b| b != 0).count();
        assert!(non_zero > 0, "backlog view should render visible pixels");
        assert_eq!(vm.backlog.lines(), 0);
        assert!(vm.backlog.enabled());
        (
            bv.surface.pixels.clone(),
            bv.visible_voices[0].clone(),
            bv.visible_voices[1].clone(),
        )
    };

    // Hover voice icon, click it -> SoftwareAudio starts live Voice playback.
    vm.pointer(Some((voice_btn_1.x + 4, voice_btn_1.y + 4)));
    vm.pointer_press(Some((voice_btn_1.x + 4, voice_btn_1.y + 4)));
    let sid1 = vm
        .active_scene()
        .unwrap()
        .backlog_view(b"backlog")
        .unwrap()
        .replay_sound_id()
        .expect("voice replay sound created");
    assert!(vm.host().audio().is_playing(sid1));
    vm.pointer_release(Some((voice_btn_1.x + 4, voice_btn_1.y + 4)));

    // Clicking second voice icon stops first and starts second.
    vm.click(Some((voice_btn_2.x + 4, voice_btn_2.y + 4)));
    let sid2 = vm
        .active_scene()
        .unwrap()
        .backlog_view(b"backlog")
        .unwrap()
        .replay_sound_id()
        .expect("second voice replay sound created");
    assert_ne!(sid1, sid2);
    assert!(!vm.host().audio().is_playing(sid1));
    assert!(vm.host().audio().is_playing(sid2));

    // Multi-tick wheel-up (`delta = 2`) scrolls 2 lines at once (`0x459C90`), moves thumb UP,
    // clears stale voice hover/press state, and changes pixels.
    let bar_y_bottom = vm.active_scene().unwrap().scrollbar(b"BAR").unwrap().y;
    vm.mouse_wheel(2)?;
    run_until_pause(&mut vm, 500)?;
    assert_eq!(vm.backlog.lines(), -2);
    let bar_y_scrolled = vm.active_scene().unwrap().scrollbar(b"BAR").unwrap().y;
    assert!(
        bar_y_scrolled < bar_y_bottom,
        "thumb must move up: {bar_y_scrolled} < {bar_y_bottom}"
    );
    assert_ne!(
        vm.active_scene()
            .unwrap()
            .backlog_view(b"backlog")
            .unwrap()
            .surface
            .pixels,
        pixels_bottom
    );

    // Scroll down to 0, then one more Increment past 0 triggers sub_404E60 close -> exits overlay!
    vm.page_key(ScrollbarStep::End)?;
    run_until_pause(&mut vm, 500)?;
    assert_eq!(vm.backlog.lines(), 0);
    assert!(vm.is_overlay_active());

    vm.mouse_wheel(-1)?;
    run_until_pause(&mut vm, 500)?;
    assert!(
        !vm.is_overlay_active(),
        "scrolling past bottom must close backlog overlay"
    );
    assert!(!vm.backlog.enabled());
    assert!(
        !vm.host().audio().is_playing(sid2),
        "closing overlay must stop replay voice"
    );
    assert_eq!(
        vm.variables.get(b"$backlog_closed"),
        Some(&Value::Number(1.0))
    );

    // Re-open backlog via PageUp, then verify right-click closes backlog (`0x459DB0` / `0x402530(516)`).
    vm.page_key(ScrollbarStep::Prev)?;
    assert!(vm.is_overlay_active(), "PageUp should re-open backlog");
    advance_until_choice(&mut vm, 16, 50)?;
    vm.right_click()?;
    run_until_pause(&mut vm, 500)?;
    assert!(
        !vm.is_overlay_active(),
        "right-click must close backlog overlay"
    );
    assert_eq!(
        vm.variables.get(b"$backlog_closed"),
        Some(&Value::Number(2.0))
    );

    // In gameplay mode, wheel-down cancels active text-erase first (`0x459C90`), then advances
    // WaitKey() on the next wheel-down!
    vm.toggle_text_erase();
    assert!(vm.system().text_erase);
    vm.mouse_wheel(-1)?;
    assert!(
        !vm.system().text_erase,
        "wheel-down in gameplay must clear text_erase first"
    );
    assert!(
        vm.variables.get(b"$after").is_none(),
        "clearing text_erase must consume the wheel event before advancing WaitKey"
    );
    vm.mouse_wheel(-1)?;
    run_until_pause(&mut vm, 100)?;
    assert_eq!(
        vm.variables.get(b"$after"),
        Some(&Value::Number(1.0)),
        "wheel-down in gameplay should advance WaitKey"
    );
    Ok(())
}

#[test]
fn backlog_enabled_syncs_across_all_removal_paths() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("ext.nss"),
        br#"
chapter main {
    CreateBacklog("ext_log", 100);
    $in_ext = EnableBacklog();
}
"#,
    )?;
    fs::write(
        dir.path().join("worker_ext.nss"),
        br#"
chapter main {
    CreateBacklog("worker_log", 100);
    $worker_created = EnableBacklog();
    Wait(500);
}
"#,
    )?;
    fs::write(
        dir.path().join("ov.nss"),
        br#"
chapter main {
    CreateColor("ov_box", 10, 0, 0, 10, 10, WHITE);
    Delete("ov_box");
    Wait(10);
    $ov_enabled = EnableBacklog();
}
"#,
    )?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    SetBacklog("Line one", null, null);
    SetBacklog("Line two", null, null);

    // 1. Same-context call_scene return (`return_frame()` -> Delete).
    call_scene @->MakeBacklogScene;
    $after_scene_return = EnableBacklog();
    CreateBacklog("after_scene", 100);
    $recreated_after_scene = EnableBacklog();
    Delete("after_scene");

    // 2. External call_chapter return (`return_frame()` -> drop_manager).
    call_chapter ext.nss;
    $after_ext_return = EnableBacklog();
    CreateBacklog("after_ext", 100);
    $recreated_after_ext = EnableBacklog();
    Delete("after_ext");

    // 3. Worker-spawned external chapter retired via Stop (`cleanup_chapter_tree()` -> drop_manager).
    CreateProcess("wp", 0, 0, 0, "Worker");
    Request("wp", Start);
    Wait(10);
    $while_worker_alive = EnableBacklog();
    Request("wp", Stop);
    $after_worker_stop = EnableBacklog();
    CreateBacklog("after_worker", 100);
    $recreated_after_worker = EnableBacklog();

    // 4a. Direct constructor name-replacement (`insert_object` -> `remove_at`).
    CreateColor("after_worker", 10, 0, 0, 10, 10, WHITE);
    $after_direct_replace = EnableBacklog();
    CreateBacklog("after_direct", 100);
    $recreated_after_direct = EnableBacklog();
    Delete("after_direct");

    // 4b. Parent group constructor name-replacement removes child BacklogView.
    CreateName("grp");
    CreateBacklog("grp/child_log", 100);
    CreateColor("grp", 10, 0, 0, 10, 10, WHITE);
    $after_parent_replace = EnableBacklog();
    CreateBacklog("after_parent", 100);
    $recreated_after_parent = EnableBacklog();
    Delete("after_parent");

    // 4c. shift_scene group deletion + call_scene CreateName replacement.
    call_scene @->ShiftA;
    $after_shift_return = EnableBacklog();
    CreateBacklog("TargetScene", 100);
    call_scene @->TargetScene;
    $after_target_return = EnableBacklog();

    // 5. Request(..., Disused) auto-pruning during advance_to (after active fade completes).
    CreateBacklog("disused_log", 100);
    Fade("disused_log", 50, 0, null, false);
    Request("disused_log", Disused);
    Wait(20);
    $during_disused_fade = EnableBacklog();
    CreateBacklog("dup_during_fade", 100);
    Wait(50);
    $after_disused_prune = EnableBacklog();
    CreateBacklog("final_log", 100);
    $recreated_after_disused = EnableBacklog();

    WaitKey();
    $done = 1;
}

scene MakeBacklogScene {
    CreateBacklog("scene_log", 100);
    $in_scene = EnableBacklog();
}

scene ShiftA {
    CreateBacklog("shift_log", 100);
    shift_scene @->ShiftB;
}

scene ShiftB {
    $in_shift_b_before = EnableBacklog();
    CreateBacklog("shift_b_log", 100);
    $in_shift_b_after = EnableBacklog();
}

scene TargetScene {
    $in_target_before = EnableBacklog();
    CreateBacklog("inside_target", 100);
    $in_target_after = EnableBacklog();
}

function Worker() {
    call_chapter worker_ext.nss;
}
"#,
    )?;

    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));

    // Advance until parked at WaitKey() with `final_log` alive.
    for _ in 0..100 {
        run_until_pause(&mut vm, 5_000)?;
        if vm.variables.get(b"$recreated_after_disused").is_some() {
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms().saturating_add(10));
        vm.advance_to(next.max(vm.guest_time_ms().saturating_add(1)))?;
    }

    assert_eq!(vm.variables.get(b"$in_scene"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$after_scene_return"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_after_scene"),
        Some(&Value::Number(1.0))
    );

    assert_eq!(vm.variables.get(b"$in_ext"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$after_ext_return"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_after_ext"),
        Some(&Value::Number(1.0))
    );

    assert_eq!(
        vm.variables.get(b"$worker_created"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$while_worker_alive"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_worker_stop"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_after_worker"),
        Some(&Value::Number(1.0))
    );

    assert_eq!(
        vm.variables.get(b"$after_direct_replace"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_after_direct"),
        Some(&Value::Number(1.0))
    );

    assert_eq!(
        vm.variables.get(b"$after_parent_replace"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_after_parent"),
        Some(&Value::Number(1.0))
    );

    assert_eq!(
        vm.variables.get(b"$in_shift_b_before"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$in_shift_b_after"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_shift_return"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$in_target_before"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$in_target_after"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_target_return"),
        Some(&Value::Number(0.0))
    );

    assert_eq!(
        vm.variables.get(b"$during_disused_fade"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_disused_prune"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_after_disused"),
        Some(&Value::Number(1.0))
    );

    {
        let scene = vm.active_scene().unwrap();
        assert!(
            scene.backlog_view(b"dup_during_fade").is_none(),
            "duplicate CreateBacklog while Disused BacklogView is still fading must be rejected"
        );
        assert!(
            scene.backlog_view(b"disused_log").is_none(),
            "Disused BacklogView must have been pruned once its fade completed"
        );
        assert!(
            scene.backlog_view(b"final_log").is_some(),
            "CreateBacklog must succeed after Disused pruning"
        );
        assert!(vm.backlog.enabled());
    }

    // 6. Overlay Delete / advance_to / close_overlay must NOT clear `backlog.enabled()` while
    //    `gameplay.scene` still owns a live `Object::Backlog`.
    assert!(vm.open_overlay(b"ov.nss", true)?);
    for _ in 0..20 {
        run_until_pause(&mut vm, 500)?;
        if !vm.is_overlay_active() {
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms().saturating_add(10));
        vm.advance_to(next.max(vm.guest_time_ms().saturating_add(1)))?;
    }
    assert!(!vm.is_overlay_active());
    assert_eq!(vm.variables.get(b"$ov_enabled"), Some(&Value::Number(1.0)));
    assert!(
        vm.backlog.enabled(),
        "closing overlay must preserve backlog.enabled when gameplay.scene still has a BacklogView"
    );
    assert!(vm
        .gameplay_scene()
        .unwrap()
        .backlog_view(b"final_log")
        .is_some());

    vm.key_pressed();
    run_until_pause(&mut vm, 500)?;
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    Ok(())
}

#[test]
fn backlog_enabled_edge_cases_inline_drop_worker_delete_failed_pos_snapshot_and_overlay_exit(
) -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("ext_inline.nss"),
        br#"
chapter main {
    CreateBacklog("inline_ext_log", 100);
    $inline_ext_created = EnableBacklog();
    Wait(500);
}
"#,
    )?;
    fs::write(
        dir.path().join("sub_inline_return.nss"),
        concat!(
            "\r\nchapter main {\r\n",
            "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, false);\r\n",
            "<PRE box10>\r\n",
            "[t1]\r\n",
            "A{\r\n",
            "    call_chapter ext_inline.nss;\r\n",
            "}B\r\n",
            "</PRE>\r\n",
            "    LoadText(\"main\", \"box10\", \"t1\", 400, 200, 0, 28);\r\n",
            "    Request(\"@t1\", Enter);\r\n",
            "    Wait(250);\r\n",
            "}\r\n",
        ),
    )?;
    fs::write(
        dir.path().join("sub_inline_hold.nss"),
        concat!(
            "\r\nchapter main {\r\n",
            "    CreateWindow(\"box10\", 100, 0, 0, 400, 200, false);\r\n",
            "<PRE box10>\r\n",
            "[t2]\r\n",
            "A{\r\n",
            "    call_chapter ext_inline.nss;\r\n",
            "}B\r\n",
            "</PRE>\r\n",
            "    LoadText(\"main\", \"box10\", \"t2\", 400, 200, 0, 28);\r\n",
            "    Request(\"@t2\", Enter);\r\n",
            "    Wait(600);\r\n",
            "}\r\n",
        ),
    )?;
    fs::write(
        dir.path().join("worker_ext.nss"),
        br#"
chapter main {
    CreateBacklog("worker_ext_log", 100);
    Wait(500);
}
"#,
    )?;
    fs::write(
        dir.path().join("ov_exit.nss"),
        br#"
chapter main {
    CreateBacklog("ov_log", 100);
    WaitKey();
    Exit();
}
"#,
    )?;
    fs::write(
        dir.path().join("main.nss"),
        concat!(
            "\r\nchapter main {\r\n",
            "    SetBacklog(\"Line one\", null, null);\r\n",
            "\r\n",
            "    // 1a. External chapter dropped by `return_frame()` (`drop_manager`) owning a Text whose\r\n",
            "    //     inline worker (tagged with foreground's chapter) entered an external chapter owning\r\n",
            "    //     the only BacklogView.\r\n",
            "    CreateProcess(\"wp_ret\", 0, 0, 0, \"InlineReturnWorker\");\r\n",
            "    Request(\"wp_ret\", Start);\r\n",
            "    Wait(180);\r\n",
            "    $during_inline_ret = EnableBacklog();\r\n",
            "    Wait(120);\r\n",
            "    $after_inline_ret = EnableBacklog();\r\n",
            "    CreateBacklog(\"after_inline_ret\", 100);\r\n",
            "    $recreated_inline_ret = EnableBacklog();\r\n",
            "    Delete(\"after_inline_ret\");\r\n",
            "\r\n",
            "    // 1b. Same nested inline-worker external chapter, torn down via `Delete(\"wp_hold\")`\r\n",
            "    //     (`cleanup_chapter_tree()` -> `drop_manager`).\r\n",
            "    CreateProcess(\"wp_hold\", 0, 0, 0, \"InlineHoldWorker\");\r\n",
            "    Request(\"wp_hold\", Start);\r\n",
            "    Wait(180);\r\n",
            "    $during_inline_hold = EnableBacklog();\r\n",
            "    Delete(\"wp_hold\");\r\n",
            "    $after_inline_del = EnableBacklog();\r\n",
            "    CreateBacklog(\"after_inline_del\", 100);\r\n",
            "    $recreated_inline_del = EnableBacklog();\r\n",
            "    Delete(\"after_inline_del\");\r\n",
            "\r\n",
            "    // 1c. Inline worker deleting its own owning Text object must retire cleanly without panicking.\r\n",
            "    CreateWindow(\"self_box\", 100, 0, 0, 400, 200, false);\r\n",
            "<PRE self_box>\r\n",
            "[self_text]\r\n",
            "A{\r\n",
            "    $self_del_started = 1;\r\n",
            "    Delete(\"@self_text\");\r\n",
            "    $self_del_after = 99;\r\n",
            "}B\r\n",
            "</PRE>\r\n",
            "    LoadText(\"main\", \"self_box\", \"self_text\", 400, 200, 0, 28);\r\n",
            "    Request(\"@self_text\", Enter);\r\n",
            "    Wait(200);\r\n",
            "\r\n",
            "    // 2a. `Delete(\"wp_del\")` retiring a worker inside an external chapter owning the BacklogView.\r\n",
            "    CreateProcess(\"wp_del\", 0, 0, 0, \"ExtWorker\");\r\n",
            "    Request(\"wp_del\", Start);\r\n",
            "    Wait(10);\r\n",
            "    Delete(\"wp_del\");\r\n",
            "    $after_wp_del = EnableBacklog();\r\n",
            "    CreateBacklog(\"after_wp_del\", 100);\r\n",
            "    $recreated_wp_del = EnableBacklog();\r\n",
            "    Delete(\"after_wp_del\");\r\n",
            "\r\n",
            "    // 2b. `CreateProcess` replacing a worker by name and by shared function entry.\r\n",
            "    CreateProcess(\"wp_rep\", 0, 0, 0, \"ExtWorker\");\r\n",
            "    Request(\"wp_rep\", Start);\r\n",
            "    Wait(10);\r\n",
            "    CreateProcess(\"wp_rep\", 0, 0, 0, \"IdleWorker\");\r\n",
            "    $after_wp_name_rep = EnableBacklog();\r\n",
            "    CreateBacklog(\"after_wp_name_rep\", 100);\r\n",
            "    $recreated_wp_name_rep = EnableBacklog();\r\n",
            "    Delete(\"after_wp_name_rep\");\r\n",
            "\r\n",
            "    CreateProcess(\"wp_fn1\", 0, 0, 0, \"ExtWorker\");\r\n",
            "    Request(\"wp_fn1\", Start);\r\n",
            "    Wait(10);\r\n",
            "    CreateProcess(\"wp_fn2\", 0, 0, 0, \"ExtWorker\");\r\n",
            "    $after_wp_fn_rep = EnableBacklog();\r\n",
            "    CreateBacklog(\"after_wp_fn_rep\", 100);\r\n",
            "    $recreated_wp_fn_rep = EnableBacklog();\r\n",
            "    Delete(\"after_wp_fn_rep\");\r\n",
            "\r\n",
            "    // 3. Failed-position `CreateCamera` / `CreateEffect` (`remove_at` without replacement insert).\r\n",
            "    CreateBacklog(\"bad_pos_cam\", 100);\r\n",
            "    CreateCamera(\"bad_pos_cam\", \"INVALID_POS\", 0, 0);\r\n",
            "    $after_bad_cam = EnableBacklog();\r\n",
            "    CreateBacklog(\"bad_pos_eff\", 100);\r\n",
            "    $recreated_after_cam = EnableBacklog();\r\n",
            "    CreateEffect(\"bad_pos_eff\", 100, \"INVALID_POS\", 0, 32, 32, \"Lens\");\r\n",
            "    $after_bad_eff = EnableBacklog();\r\n",
            "    CreateBacklog(\"after_bad_eff\", 100);\r\n",
            "    $recreated_after_eff = EnableBacklog();\r\n",
            "    Delete(\"after_bad_eff\");\r\n",
            "\r\n",
            "    WaitKey();\r\n",
            "    CreateBacklog(\"after_restore\", 100);\r\n",
            "    $recreated_after_restore = EnableBacklog();\r\n",
            "}\r\n",
            "\r\n",
            "function InlineReturnWorker() {\r\n",
            "    call_chapter sub_inline_return.nss;\r\n",
            "}\r\n",
            "\r\n",
            "function InlineHoldWorker() {\r\n",
            "    call_chapter sub_inline_hold.nss;\r\n",
            "}\r\n",
            "\r\n",
            "function ExtWorker() {\r\n",
            "    call_chapter worker_ext.nss;\r\n",
            "}\r\n",
            "\r\n",
            "function IdleWorker() {\r\n",
            "    Wait(10);\r\n",
            "}\r\n",
        ),
    )?;

    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));

    for _ in 0..400 {
        run_until_pause(&mut vm, 5_000)?;
        if vm.variables.get(b"$recreated_after_eff").is_some() {
            break;
        }
        let now = vm.guest_time_ms();
        let next = vm
            .next_deadline()
            .map_or(now.saturating_add(10), |d| d.min(now.saturating_add(20)));
        vm.advance_to(next.max(now.saturating_add(1)))?;
    }

    assert_eq!(
        vm.variables.get(b"$inline_ext_created"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$during_inline_ret"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_inline_ret"),
        Some(&Value::Number(0.0)),
        "returning from external chapter owning Text with inline-spawned BacklogView must clear EnableBacklog()"
    );
    assert_eq!(
        vm.variables.get(b"$recreated_inline_ret"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$during_inline_hold"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_inline_del"),
        Some(&Value::Number(0.0)),
        "Delete(worker) tearing down Text with inline-spawned BacklogView must clear EnableBacklog()"
    );
    assert_eq!(
        vm.variables.get(b"$recreated_inline_del"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$self_del_started"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$self_del_after"),
        None,
        "inline worker that deletes its own owning Text must stop immediately without continuing or panicking"
    );
    assert_eq!(
        vm.variables.get(b"$after_wp_del"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_wp_del"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_wp_name_rep"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_wp_name_rep"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_wp_fn_rep"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_wp_fn_rep"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_bad_cam"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_after_cam"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_bad_eff"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$recreated_after_eff"),
        Some(&Value::Number(1.0))
    );

    // 4. Overlay owns the only BacklogView: Snapshot::capture must NOT persist stale enabled=true,
    //    Snapshot::restore must clear stale enabled=true from legacy JSON, and Exit() in overlay
    //    must clear vm.backlog.enabled().
    assert!(!vm.backlog.enabled());
    assert!(vm.open_overlay(b"ov_exit.nss", true)?);
    run_until_pause(&mut vm, 500)?;
    assert!(vm.backlog.enabled());
    assert!(vm.active_scene().unwrap().backlog_view(b"ov_log").is_some());
    assert!(!vm.gameplay_scene().unwrap().has_backlog_view());

    let mut snap = vm.save_snapshot()?;
    assert!(
        !snap.backlog.enabled,
        "gameplay Snapshot::capture must not record backlog.enabled=true from an overlay-only BacklogView"
    );

    // Simulate a legacy/hand-crafted JSON snapshot with stale `backlog.enabled = true` and no
    // gameplay `Object::Backlog`, restore into a fresh VM, and verify CreateBacklog succeeds.
    snap.backlog.enabled = true;
    let json = snap.to_json_bytes()?;
    let parsed = Snapshot::from_json_bytes(&json)?;
    let mut vm2 = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    vm2.restore_snapshot(&parsed)?;
    assert!(
        !vm2.backlog.enabled(),
        "Snapshot::restore must clear stale backlog.enabled when restored scene has no BacklogView"
    );
    vm2.key_pressed();
    run_until_pause(&mut vm2, 500)?;
    assert_eq!(
        vm2.variables.get(b"$recreated_after_restore"),
        Some(&Value::Number(1.0))
    );
    assert!(vm2
        .active_scene()
        .unwrap()
        .backlog_view(b"after_restore")
        .is_some());

    // Finally resume overlay to `Exit()` (`teardown_all_contexts()`): `backlog.enabled()` clears.
    vm.key_pressed();
    run_until_pause(&mut vm, 500)?;
    assert!(!vm.is_overlay_active());
    assert!(
        !vm.backlog.enabled(),
        "Exit() from an overlay holding the only BacklogView must clear backlog.enabled()"
    );
    Ok(())
}

#[test]
fn overlay_clear_backlog_stops_gameplay_replays_and_syncs_gameplay_views() -> Result<()> {
    let dir = tempdir()?;
    write_sine_wav(&dir.path().join("voice/v1.wav"), 22_050, 500, 440.0)?;
    fs::write(
        dir.path().join("ov_clear.nss"),
        br#"
chapter main {
    ClearBacklog();
}
"#,
    )?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    SetBacklog("Voiced line", "voice/v1", "cls");
    CreateBacklog("gp_log", 100);
    WaitKey();
}
"#,
    )?;

    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    run_until_pause(&mut vm, 500)?;

    let (btn_x, btn_y) = {
        let bv = vm
            .gameplay_scene()
            .unwrap()
            .backlog_view(b"gp_log")
            .expect("gp_log created");
        assert_eq!(bv.visible_row_count, 1);
        assert_eq!(bv.visible_voices.len(), 1);
        let btn = &bv.visible_voices[0];
        (btn.x + 2, btn.y + 2)
    };
    vm.pointer_press(Some((btn_x, btn_y)));
    vm.pointer_release(Some((btn_x, btn_y)));
    let replay_sid = vm
        .gameplay_scene()
        .unwrap()
        .backlog_view(b"gp_log")
        .unwrap()
        .replay_sound_id()
        .expect("voice replay started");
    assert!(vm.host().audio().is_playing(replay_sid));

    // Open overlay (suspending gameplay replay), run `ClearBacklog()`, and close overlay.
    assert!(vm.open_overlay(b"ov_clear.nss", true)?);
    run_until_pause(&mut vm, 500)?;
    assert!(!vm.is_overlay_active());

    let bv = vm
        .gameplay_scene()
        .unwrap()
        .backlog_view(b"gp_log")
        .expect("gp_log still exists");
    assert_eq!(
        bv.replay_sound_id(),
        None,
        "overlay ClearBacklog() must stop and clear gameplay BacklogView voice replay"
    );
    assert!(
        !vm.host().audio().is_playing(replay_sid),
        "cleared gameplay backlog voice replay must not resume when overlay closes"
    );
    assert_eq!(
        bv.visible_row_count, 0,
        "overlay ClearBacklog() must re-render gameplay BacklogView to empty"
    );
    assert!(
        bv.visible_voices.is_empty(),
        "overlay ClearBacklog() must clear stale gameplay BacklogView voice buttons"
    );
    assert!(
        bv.surface.pixels.iter().all(|&b| b == 0),
        "overlay ClearBacklog() must clear stale gameplay BacklogView pixels"
    );
    Ok(())
}

#[test]
fn system_persistence_commands_datetime_writefile_cursorposition_system_and_delete_save(
) -> Result<()> {
    let dir = tempdir()?;
    let save_dir = tempdir()?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    DateTime($y, $mo, $d, $h, $mi, $s);
    CursorPosition($cx0, $cy0);
    WriteFile("save/0001/date.npf", "2026/05/19");
    WriteFile("save/0001/cmt.npf", "checkpoint");
    $read_date = ReadFile("save/0001/date.npf");
    $read_cmt = ReadFile("save/0001/cmt.npf");
    Save(1);
    System("OPEN:https://www.nitroplus.co.jp/", "", "");
    System("NOOP:ignored", "", "");
    WaitKey();
    CursorPosition($cx1, $cy1);
    DeleteSaveFile(1);
    $after_del_exist = ExistSave(1);
    $after_del_date = ReadFile("save/0001/date.npf");
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let requests = Rc::new(RefCell::new(Vec::new()));
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(DiskTestHost::new(save_dir.path(), Rc::clone(&requests))),
    );
    vm.pointer(Some((123, 456)));
    run_until_pause(&mut vm, 500)?;

    assert_eq!(vm.variables.get(b"$y"), Some(&Value::Number(2026.0)));
    assert_eq!(vm.variables.get(b"$mo"), Some(&Value::Number(5.0)));
    assert_eq!(vm.variables.get(b"$d"), Some(&Value::Number(19.0)));
    assert_eq!(vm.variables.get(b"$h"), Some(&Value::Number(14.0)));
    assert_eq!(vm.variables.get(b"$mi"), Some(&Value::Number(35.0)));
    assert_eq!(vm.variables.get(b"$s"), Some(&Value::Number(42.0)));
    assert_eq!(vm.variables.get(b"$cx0"), Some(&Value::Number(123.0)));
    assert_eq!(vm.variables.get(b"$cy0"), Some(&Value::Number(456.0)));
    assert_eq!(
        vm.variables.get(b"$read_date"),
        Some(&Value::Text(b"2026/05/19".to_vec()))
    );
    assert_eq!(
        vm.variables.get(b"$read_cmt"),
        Some(&Value::Text(b"checkpoint".to_vec()))
    );
    assert_eq!(
        *requests.borrow(),
        vec![HostRequest::OpenExternal(
            b"https://www.nitroplus.co.jp/".to_vec()
        )]
    );
    assert!(save_dir.path().join("slot_0001.json").is_file());
    assert!(save_dir.path().join("0001/date.npf").is_file());
    assert!(save_dir.path().join("0001/thum.npf").is_file());

    // Move cursor while parked at WaitKey, resume, verify CursorPosition and DeleteSaveFile cleanup.
    vm.pointer(Some((777, 222)));
    vm.pointer(None); // Leaving window keeps last_cursor!
    vm.key_pressed();
    run_until_pause(&mut vm, 500)?;
    assert_eq!(vm.variables.get(b"$cx1"), Some(&Value::Number(777.0)));
    assert_eq!(vm.variables.get(b"$cy1"), Some(&Value::Number(222.0)));
    assert_eq!(
        vm.variables.get(b"$after_del_exist"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_del_date"),
        Some(&Value::Text(Vec::new()))
    );
    assert!(!save_dir.path().join("slot_0001.json").exists());
    assert!(!save_dir.path().join("0001").exists());

    // HeadlessHost::delete_save removes both `<save_path>/000N/*` and bare `000N/*` user files.
    let mut headless = HeadlessHost::new();
    headless.write_save(3, b"{}")?;
    headless.write_user_file(b"save/0003/date.npf", b"2026")?;
    headless.write_user_file(b"0003/thum.npf", b"thumb")?;
    headless.write_user_file(b"save/0004/date.npf", b"keep")?;
    headless.delete_save(3)?;
    assert!(!headless.save_exists(3));
    assert_eq!(headless.read_user_file(b"save/0003/date.npf")?, None);
    assert_eq!(headless.read_user_file(b"0003/thum.npf")?, None);
    assert_eq!(
        headless.read_user_file(b"save/0004/date.npf")?,
        Some(b"keep".to_vec())
    );
    Ok(())
}

#[test]
fn control_keywords_call_cut_shift_scene_cut_wait_debugmessage_file_scene_and_unbraced_if_else(
) -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    debugmessage "phase5 trace";
    $trace = "";

    // Unbraced if / else if / else + nested unbraced if.
    $k = 2;
    if ($k == 1)
        $trace = $trace + "A";
    else if ($k == 2)
        $trace = $trace + "B";
    else
        $trace = $trace + "C";

    if (1)
        if (0)
            $trace = $trace + "X";
        else
            $trace = $trace + "D";

    // Relational & arithmetic infix continuation after balanced parens + excluding `++` / `/*`.
    if ($k) < 5
        $trace = $trace + "R";
    if ($k) + 1 == 3 {
        $trace = $trace + "A";
    }
    $inc = 0;
    if ($k) /* comment before ++ */ ++$inc;

    // Lowercase wait keyword.
    wait 25;
    $t_after_wait = MilliTime();

    // Bare call enters cut WITHOUT group prefix (object lives at root).
    call BareCut;
    // call_cut enters cut WITH group prefix and deletes group on return.
    call_cut GroupedCut;
    // shift_cut replaces caller cut and returns directly to main.
    call_cut FirstCut;
    // shift_cut from an ungrouped `call` inside a scene must NOT delete the parent scene's objects!
    call_scene @->SceneWithBareShift;
    // File-qualified call_scene (default Main) + shift_scene across file.
    call_scene "extra.nss";
    call_scene "extra.nss->StartScene";

    // Worker process shifting cuts must NOT self-destruct via Delete(worker_prefix)!
    CreateProcess("ws", 0, 0, 0, "WorkerShiftFn");
    Request("ws", Start);
    Wait(5);

    // Worker external call_chapter cleaned up when stopped mid-execution.
    CreateProcess("w", 0, 0, 0, "WorkerFn");
    Request("w", Start);
    Wait(5);
    Request("w", Stop);
    $done = 1;
}

cut BareCut {
    CreateColor("bare_box", 1, 0, 0, 8, 8, RED);
    $trace = $trace + "1";
}

cut GroupedCut {
    CreateColor("grp_box", 1, 0, 0, 8, 8, BLUE);
    $trace = $trace + "2";
}

cut FirstCut {
    CreateColor("c1_box", 1, 0, 0, 8, 8, RED);
    $trace = $trace + "3";
    shift_cut SecondCut;
    $trace = $trace + "NEVER";
}

cut SecondCut {
    CreateColor("c2_box", 1, 0, 0, 8, 8, BLUE);
    $trace = $trace + "4";
}

scene SceneWithBareShift {
    CreateColor("scene_keep", 1, 0, 0, 8, 8, WHITE);
    call UngroupedShiftA;
    // Parent scene's own `scene_keep` must still exist after ungrouped `shift_cut`!
    $scene_keep_w = ImageHorizon("scene_keep");
}

cut UngroupedShiftA {
    shift_cut UngroupedShiftB;
}

cut UngroupedShiftB {
    $trace = $trace + "U";
}

function WorkerShiftFn() {
    shift_cut WorkerTargetCut;
}

cut WorkerTargetCut {
    $worker_shifted = 1;
}

function WorkerFn() {
    call_chapter "worker_child.nss";
}
"#,
    )?;
    fs::write(
        dir.path().join("extra.nss"),
        br#"
scene Main {
    CreateColor("ext_main", 1, 0, 0, 8, 8, WHITE);
    $trace = $trace + "5";
}

scene StartScene {
    CreateColor("s1", 1, 0, 0, 8, 8, WHITE);
    $trace = $trace + "6";
    Save(7);
    shift_scene @->EndScene;
    $trace = $trace + "NEVER2";
}

scene EndScene {
    CreateColor("s2", 1, 0, 0, 8, 8, WHITE);
    $trace = $trace + "7";
}
"#,
    )?;
    fs::write(
        dir.path().join("worker_child.nss"),
        br#"
chapter main {
    CreateColor("worker_ext_box", 1, 0, 0, 8, 8, RED);
    $worker_entered = 1;
    Wait(1000);
}
"#,
    )?;

    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, Arc::clone(&vfs), Box::new(HeadlessHost::new()));
    run_to_completion_with_clock(&mut vm, 500)?;

    assert_eq!(
        vm.variables.get(b"$trace"),
        Some(&Value::Text(b"BDRA1234U567".to_vec()))
    );
    assert_eq!(vm.variables.get(b"$inc"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$scene_keep_w"),
        Some(&Value::Number(8.0)),
        "shift_cut from an ungrouped call must not delete enclosing scene objects"
    );
    assert_eq!(
        vm.variables.get(b"$worker_shifted"),
        Some(&Value::Number(1.0)),
        "shift_cut from a worker must not kill the worker process"
    );
    assert_eq!(
        vm.variables.get(b"$t_after_wait"),
        Some(&Value::Number(25.0))
    );
    assert_eq!(
        vm.variables.get(b"$worker_entered"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));

    let scene = vm.scene().unwrap();
    // Bare `call` left `bare_box` at root; grouped calls/shifts and stopped worker cleaned up!
    assert!(scene.rectangle(b"bare_box").is_some());
    assert!(scene.rectangle(b"GroupedCut/grp_box").is_none());
    assert!(scene.rectangle(b"FirstCut/c1_box").is_none());
    assert!(scene.rectangle(b"SecondCut/c2_box").is_none());
    assert!(scene.rectangle(b"Main/ext_main").is_none());
    assert!(scene.rectangle(b"StartScene/s1").is_none());
    assert!(scene.rectangle(b"EndScene/s2").is_none());
    assert!(scene.rectangle(b"worker_ext_box").is_none());

    // Restore slot 7 captured mid-file-qualified `call_scene "extra.nss->StartScene"` and finish!
    let saved_bytes = vm.host().read_save(7)?.expect("slot 7 written");
    let snap = Snapshot::from_json_bytes(&saved_bytes)?;
    let mut resumed = Vm::with_host(&ctx, Arc::clone(&vfs), Box::new(HeadlessHost::new()));
    snap.restore(&mut resumed)?;
    run_to_completion_with_clock(&mut resumed, 500)?;
    assert_eq!(
        resumed.variables.get(b"$trace"),
        Some(&Value::Text(b"BDRA1234U567".to_vec()))
    );
    assert_eq!(resumed.variables.get(b"$done"), Some(&Value::Number(1.0)));
    Ok(())
}

#[test]
fn compound_writes_inside_comparisons_and_transactional_rollback() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    $n = 5;
    $eq1 = (($n += 2) == 7);
    $n1 = $n;
    $neq1 = (($n += 3) != 10);
    $n2 = $n;
    $eq_rhs = ($n == ($n += 4));
    $n3 = $n;
    $fresh_eq = ($fresh += 2 == 2);
    $fresh_val = $fresh;
    $fail = (($n += 100) == (1 / 0));
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    for _ in 0..9 {
        vm.step()?.unwrap();
    }
    assert_eq!(vm.variables.get(b"$eq1"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$n1"), Some(&Value::Number(7.0)));
    assert_eq!(vm.variables.get(b"$neq1"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$n2"), Some(&Value::Number(10.0)));
    // LHS read $n (10), RHS mutated $n to 14 -> 10 == 14 is 0, final $n == 14.
    assert_eq!(vm.variables.get(b"$eq_rhs"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$n3"), Some(&Value::Number(14.0)));
    assert_eq!(vm.variables.get(b"$fresh_eq"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$fresh_val"), Some(&Value::Number(2.0)));

    // Division by zero on RHS rolls back `$n += 100` transactionally!
    let err = format!("{:#}", vm.step().unwrap_err());
    assert!(err.contains("division by zero"), "{err}");
    assert_eq!(vm.variables.get(b"$n"), Some(&Value::Number(14.0)));
    assert!(vm.variables.get(b"$fail").is_none());
    Ok(())
}

#[test]
fn rare_commands_loadnpt_createanimation_createframe_createstencil_and_setcomposite() -> Result<()>
{
    let dir = tempdir()?;
    // 4×4 red square for animation/frame/composite.
    let mut red4 = Vec::with_capacity(4 * 4 * 4);
    for _ in 0..16 {
        red4.extend_from_slice(&[0, 0, 255, 255]);
    }
    write_npsi_rgba(&dir.path().join("cg/ev999_test.bmp"), 4, 4, &red4)?;

    // 4×4 half-transparent blue stencil source (left 2 cols opaque, right 2 cols alpha=0).
    let mut half_alpha = Vec::with_capacity(4 * 4 * 4);
    for _y in 0..4 {
        for x in 0..4 {
            if x < 2 {
                half_alpha.extend_from_slice(&[200, 100, 50, 128]);
            } else {
                half_alpha.extend_from_slice(&[200, 100, 50, 0]);
            }
        }
    }
    write_npsi_rgba(&dir.path().join("stencil_src.bmp"), 4, 4, &half_alpha)?;

    // 8×8 green base image for SetComposite copy-on-write check.
    let mut green8 = Vec::with_capacity(8 * 8 * 4);
    for _ in 0..64 {
        green8.extend_from_slice(&[0, 255, 0, 255]);
    }
    write_npsi_rgba(&dir.path().join("base.bmp"), 8, 8, &green8)?;

    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    LoadNPT("unused.npt");
    CreateAnimation("anim", 10, 0, 0, "cg/ev999_test.bmp");
    CreateFrame("framed", 20, 40, 40, #0000FF, "cg/ev999_test.bmp");
    CreateStencil("st", 30, 100, 100, "stencil_src.bmp", true);
    CreateColor("st/fill", 31, 0, 0, 4, 4, WHITE);

    LoadImage("shared_base", "base.bmp");
    CreateTexture("comp_a", 40, 200, 200, "shared_base");
    CreateTexture("comp_b", 41, 220, 200, "shared_base");
    SetComposite("comp_a", 2, 2, "cg/ev999_test.bmp");
    SetComposite("comp_a", -2, -2, "cg/ev999_test.bmp");
}
"#,
    )?;

    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    run_until_pause(&mut vm, 200)?;

    // Gallery flag recorded by CreateAnimation / CreateFrame.
    assert_eq!(vm.variables.get(b"#ev999_test"), Some(&Value::Number(1.0)));

    let scene = vm.scene().unwrap();
    // CreateAnimation created texture.
    assert_eq!(scene.texture(b"anim").unwrap().surface.width, 4);

    // CreateFrame produced (4+16)x(4+16) = 20x20 surface with feathered blue border & red core at [8..12, 8..12).
    let framed = scene.texture(b"framed").unwrap();
    assert_eq!((framed.surface.width, framed.surface.height), (20, 20));
    assert!(framed.surface.has_alpha);
    let px = |surf: &ImageSurface, x: usize, y: usize| -> [u8; 4] {
        let p = y * surf.stride + x * 4;
        [
            surf.pixels[p],
            surf.pixels[p + 1],
            surf.pixels[p + 2],
            surf.pixels[p + 3],
        ]
    };
    assert_eq!(px(&framed.surface, 9, 9), [0, 0, 255, 255]); // red source core
    let glow = px(&framed.surface, 6, 9);
    assert_eq!(glow[0], 255); // blue channel
    assert!(
        glow[3] > 0 && glow[3] < 255,
        "feathered alpha expected, got {glow:?}"
    );
    // Exact native `0x412880` 4-pass full-frame 3×3 box blur feathers all the way into the outer
    // 2-pixel rim (`x = 1`, `x = 18` at `y = 9`), not just `[2..w-2, 2..h-2)`.
    let mut expected_alpha = vec![0u8; 20 * 20];
    for y in 4..16usize {
        for x in 4..16usize {
            expected_alpha[y * 20 + x] = 127;
        }
    }
    for _ in 0..4 {
        for y in 0..20isize {
            for x in 0..20isize {
                let mut sum = 0u32;
                let mut count = 0u32;
                for dy in -1..=1isize {
                    let ny = y + dy;
                    if !(0..20).contains(&ny) {
                        continue;
                    }
                    for dx in -1..=1isize {
                        let nx = x + dx;
                        if !(0..20).contains(&nx) {
                            continue;
                        }
                        sum += u32::from(expected_alpha[(ny as usize) * 20 + (nx as usize)]);
                        count += 1;
                    }
                }
                expected_alpha[(y as usize) * 20 + (x as usize)] = (sum / count) as u8;
            }
        }
    }
    assert!(
        expected_alpha[9 * 20 + 1] > 0 && expected_alpha[9 * 20 + 18] > 0,
        "reference 0x412880 blur must feather outer 2px rim"
    );
    for y in 0..20usize {
        for x in 0..20usize {
            if (8..12).contains(&x) && (8..12).contains(&y) {
                continue;
            }
            assert_eq!(
                px(&framed.surface, x, y)[3],
                expected_alpha[y * 20 + x],
                "CreateFrame alpha mismatch at ({x},{y})"
            );
        }
    }

    // CreateStencil masks `st/fill` so left 2 cols are white and right 2 cols remain clear.
    let mut fb = vec![0u8; FRAME_BYTES];
    compose_cpu(FRAME_CLEAR, &scene.layers(), &mut fb)?;
    let fb_px = |x: usize, y: usize| -> [u8; 4] {
        let p = (y * 800 + x) * 4;
        [fb[p], fb[p + 1], fb[p + 2], fb[p + 3]]
    };
    assert_eq!(fb_px(100, 100), [255, 255, 255, 255]);
    assert_eq!(fb_px(102, 100), [0, 0, 0, 255]);

    // SetComposite modified comp_a (both positive and clamped negative offsets) without mutating sibling comp_b!
    let comp_a = scene.texture(b"comp_a").unwrap();
    let comp_b = scene.texture(b"comp_b").unwrap();
    assert_eq!(px(&comp_a.surface, 0, 0), [0, 0, 255, 255]); // from (-2,-2) clamped blit
    assert_eq!(px(&comp_a.surface, 3, 3), [0, 0, 255, 255]); // from (2,2) blit
    assert_eq!(px(&comp_a.surface, 7, 7), [0, 255, 0, 255]); // untouched green
    assert_eq!(px(&comp_b.surface, 0, 0), [0, 255, 0, 255]); // sibling untouched!

    // Snapshot preserves CreateFrame, CreateStencil, and SetComposite surfaces inline.
    let snap = Snapshot::capture(&vm, None)?;
    let json = snap.to_json_bytes()?;
    let decoded = Snapshot::from_json_bytes(&json)?;
    let mut fresh = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    decoded.restore(&mut fresh)?;
    assert_eq!(
        fresh
            .scene()
            .unwrap()
            .texture(b"framed")
            .unwrap()
            .surface
            .pixels,
        framed.surface.pixels
    );
    assert_eq!(
        fresh
            .scene()
            .unwrap()
            .texture(b"comp_a")
            .unwrap()
            .surface
            .pixels,
        comp_a.surface.pixels
    );
    Ok(())
}

#[test]
fn phase5_v1_snapshot_backward_compat_clearbacklog_replay_and_backlog_restore() -> Result<()> {
    let dir = tempdir()?;
    let thumb_px = vec![0xFFu8; 12 * 16 * 4];
    write_npsi_rgba(&dir.path().join("bar.bmp"), 12, 16, &thumb_px)?;
    write_sine_wav(&dir.path().join("voice/v1.wav"), 44_100, 400, 520.0)?;
    fs::create_dir_all(dir.path().join("system"))?;
    fs::write(
        dir.path().join("system/system.ini"),
        b"[\x83\x6f\x83\x62\x83\x4e\x83\x8d\x83\x4f]\r\nword_in_row=30\r\n[\x83\x7b\x83\x43\x83\x58]\r\npath=voice/\r\n",
    )?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    SetBacklog("Row one", "v1", "cls");
    SetBacklog("Row two", null, null);
    SetBacklog("Row three", null, null);
    $SYSTEM_backlog_row_max = 2;
    $SYSTEM_backlog_voice_icon_x = 40;
    $SYSTEM_backlog_position_x = 90;
    $SYSTEM_backlog_position_y = 50;
    $SYSTEM_backlog_row_interval = 30;
    $SYSTEM_backlog_character_width = 12;
    CreateScrollbar("BAR", 100, 730, 396, 730, 46, 0, VERTICAL, "bar.bmp");
    CreateBacklog("backlog", 100);
    SetScrollbar("BAR", "backlog");
    CreateChoice("NEXT");
    CreateColor("NEXT/MouseUsual/hit", 100, 10, 550, 40, 20, WHITE);
    $keep = 1;
    while ($keep) {
        select {
            case BAR { }
            case NEXT { $keep = 0; }
        }
    }
    WaitKey();
    ClearBacklog();
    $cleared = 1;
}
"#,
    )?;

    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    advance_until_choice(&mut vm, 16, 100)?;

    // Scroll up 1 line so row 0 ("Row one", voiced) is visible, start voice replay, and capture snapshot.
    vm.mouse_wheel(1)?;
    run_until_pause(&mut vm, 500)?;
    let (expected_pixels, voice_btn) = {
        let bv = vm.scene().unwrap().backlog_view(b"backlog").unwrap();
        assert_eq!(vm.backlog.lines(), -1);
        assert_eq!(bv.visible_voices.len(), 1);
        (bv.surface.pixels.clone(), bv.visible_voices[0].clone())
    };
    vm.click(Some((voice_btn.x + 4, voice_btn.y + 4)));
    let replay_sid = vm
        .scene()
        .unwrap()
        .backlog_view(b"backlog")
        .unwrap()
        .replay_sound_id()
        .expect("backlog replay active");
    assert!(vm.host().audio().is_playing(replay_sid));

    // 1. Capture snapshot with active BacklogView + bound Scrollbar + negative backlog.lines (-1),
    //    strip Phase 5 optional fields (`extra_file_paths`, `owns_group`, `last_cursor`) to verify
    //    backward-compatible v1 JSON deserialization, and confirm BacklogView is immediately
    //    re-rendered on restore!
    let snap = Snapshot::capture(&vm, None)?;
    let mut json_val: serde_json::Value = serde_json::to_value(&snap)?;
    if let Some(vm_obj) = json_val.get_mut("vm").and_then(|v| v.as_object_mut()) {
        vm_obj.remove("last_cursor");
        if let Some(chapters) = vm_obj.get_mut("chapters").and_then(|v| v.as_array_mut()) {
            for ch in chapters {
                if let Some(obj) = ch.as_object_mut() {
                    obj.remove("extra_file_paths");
                }
            }
        }
        if let Some(procs) = vm_obj.get_mut("processes").and_then(|v| v.as_array_mut()) {
            for proc_v in procs {
                if let Some(stack) = proc_v.get_mut("stack").and_then(|v| v.as_array_mut()) {
                    for act in stack {
                        if let Some(obj) = act.as_object_mut() {
                            obj.remove("owns_group");
                        }
                    }
                }
            }
        }
    }
    let stripped_bytes = serde_json::to_vec(&json_val)?;
    let restored_snap = Snapshot::from_json_bytes(&stripped_bytes)?;
    let mut fresh = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    restored_snap.restore(&mut fresh)?;
    assert_eq!(fresh.backlog.lines(), -1);
    let restored_bv = fresh
        .scene()
        .unwrap()
        .backlog_view(b"backlog")
        .expect("restored BacklogView");
    assert_eq!(restored_bv.visible_voices.len(), 1);
    assert_eq!(
        restored_bv.surface.pixels, expected_pixels,
        "restored BacklogView must be re-rendered immediately on snapshot load"
    );

    // 2. Back on original VM, click NEXT to advance to WaitKey(), then `navigate(b"DOWN")` in
    //    gameplay advances `WaitKey()` (`0x459000`), executing `ClearBacklog()` which MUST stop
    //    the active backlog replay voice (`0x4023C0`)!
    vm.click(Some((20, 560)));
    run_until_pause(&mut vm, 500)?;
    assert!(vm.host().audio().is_playing(replay_sid));
    let _ = vm.navigate(b"DOWN");
    run_until_pause(&mut vm, 500)?;
    assert_eq!(vm.variables.get(b"$cleared"), Some(&Value::Number(1.0)));
    assert!(
        !vm.host().audio().is_playing(replay_sid),
        "ClearBacklog must stop active backlog voice replay"
    );
    assert_eq!(vm.backlog.rows(), 0);
    Ok(())
}

// ============================================================================
// Installed game exit-check tests (`cargo test --locked -- --include-ignored`)
// ============================================================================

fn installed_game_root() -> &'static Path {
    Path::new("/home/ayanami/Games/ChäoS; HEAd")
}

/// Find the screen center of a choice's first visible `MouseUsual` drawable child.
fn choice_center(vm: &Vm, choice_prefix: &[u8]) -> Result<(i32, i32)> {
    let scene = vm
        .active_scene()
        .ok_or_else(|| anyhow::anyhow!("no active scene"))?;
    let mut prefix = Vec::with_capacity(choice_prefix.len() + 12);
    prefix.extend_from_slice(choice_prefix);
    prefix.extend_from_slice(b"/MouseUsual/");
    for tex in scene.textures() {
        if tex.name.starts_with(&prefix) {
            return Ok((
                tex.x + tex.surface.width / 2,
                tex.y + tex.surface.height / 2,
            ));
        }
    }
    for rect in scene.rectangles() {
        if rect.name.starts_with(&prefix) {
            return Ok((
                rect.x + rect.surface.width / 2,
                rect.y + rect.surface.height / 2,
            ));
        }
    }
    bail!(
        "could not locate MouseUsual hitbox for choice {:?}",
        String::from_utf8_lossy(choice_prefix)
    )
}

fn assert_cpu_matches_vulkan(vm: &Vm, gpu: &mut Vulkan) -> Result<Vec<u8>> {
    let layers = vm.active_scene().unwrap().layers();
    let mut cpu = vec![0u8; FRAME_BYTES];
    compose_cpu(FRAME_CLEAR, &layers, &mut cpu)?;
    let vk = gpu.compose(FRAME_CLEAR, &layers)?;
    assert_eq!(cpu.as_slice(), vk, "CPU and Vulkan frames diverged");
    Ok(cpu)
}

fn encode_cp932(s: &str) -> Vec<u8> {
    let (bytes, _, unmapped) = encoding_rs::SHIFT_JIS.encode(s);
    assert!(!unmapped, "unmappable CP932 string: {s:?}");
    bytes.into_owned()
}

/// Boot the real `nss/boot.nss` title screen (skipping intro logos via `$Logo = 1`, which preserves
/// all `SoundSetup()` BGM objects and real game initialization) until the title `select` waits.
fn boot_to_title(
    vfs: &Arc<Vfs>,
    save_dir: &Path,
    requests: &Rc<RefCell<Vec<HostRequest>>>,
    unlock_extra: bool,
) -> Result<(ScriptContext, Vm)> {
    let ctx = ScriptContext::load(vfs, b"nss/boot.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(vfs),
        Box::new(DiskTestHost::new(save_dir, Rc::clone(requests))),
    );
    vm.variables.set(b"$Logo", Value::Number(1.0))?;
    if unlock_extra {
        vm.variables.set(b"#ClearG", Value::Number(1.0))?;
    }
    advance_until_choice(&mut vm, 50, 300)?;
    Ok((ctx, vm))
}

fn position_key(vm: &Vm) -> Option<(Vec<u8>, Vec<u8>, usize)> {
    let (id, pc) = vm.position()?;
    Some((vm.file(id).path.clone(), vm.frame(id).name.clone(), pc))
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn installed_phase5_save_mid_dialogue_and_mid_fade_restart_fresh_vm_and_backselect() -> Result<()> {
    let vfs = Vfs::mount(installed_game_root())?;
    let save_dir = tempdir()?;
    let requests = Rc::new(RefCell::new(Vec::new()));
    let (ctx, mut vm) = boot_to_title(&vfs, save_dir.path(), &requests, false)?;
    let mut gpu = Vulkan::new()?;

    // Click NEW GAME (`タイトル開始`) to follow the authentic boot -> SelectStoryMode01 -> Save(9999) -> ch00_001 flow!
    let start_pt = choice_center(&vm, &encode_cp932("タイトル開始"))?;
    vm.click(Some(start_pt));

    // Part 0: Catch the real mid-fade frame of `FadeDelete("色１", 3000, true)` in `ch00_001`
    // (past `Save(9999)`), save to slot 2 via `sys_save.nss`, restart a fresh VM pointed at
    // `save_dir`, load slot 2 via `sys_load.nss`, verify exact partial opacity & pixels on the
    // first resumed tick, and advance to fade completion + auto-prune!
    let mut caught_mid_fade = false;
    let fade_rect_name = encode_cp932("SelectStoryMode01/色１");
    for _ in 0..2000 {
        run_until_pause(&mut vm, 50_000)?;
        if let Some(rect) = vm.active_scene().and_then(|s| s.rectangle(&fade_rect_name)) {
            if (30..=225).contains(&rect.opacity) {
                caught_mid_fade = true;
                break;
            }
        }
        if vm.waiting_for_text_input() || vm.waiting_for_movie() {
            vm.key_pressed();
            continue;
        }
        let next = vm.guest_time_ms() + 100;
        vm.advance_to(next)?;
    }
    assert!(
        caught_mid_fade,
        "expected in-flight FadeDelete(\"色１\", 3000, true) in ch00_001"
    );
    let fade_saved_time = vm.gameplay_clock_ms();
    let fade_saved_pos = position_key(&vm);
    let fade_saved_opacity = vm
        .active_scene()
        .unwrap()
        .rectangle(&fade_rect_name)
        .unwrap()
        .opacity;
    let fade_expected_pixels = assert_cpu_matches_vulkan(&vm, &mut gpu)?;

    assert!(vm.open_overlay(b"nss/sys_save.nss", true)?);
    advance_until_choice(&mut vm, 50, 200)?;
    let slot2_pt = choice_center(&vm, b"savenum_2")?;
    vm.click(Some(slot2_pt));
    advance_until_choice(&mut vm, 50, 200)?;
    let save_exit_pt = choice_center(&vm, b"EXIT")?;
    vm.click(Some(save_exit_pt));
    for _ in 0..80 {
        run_until_pause(&mut vm, 50_000)?;
        if !vm.is_overlay_active() {
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms() + 50);
        vm.advance_to(next.max(vm.guest_time_ms() + 1))?;
    }
    assert!(!vm.is_overlay_active());

    // Part 1: Step prologue until a voiced text object is actively playing voice (Rimi's first live
    // voiced line `00100010ri` after Takumi's `mode="off"` monologue).
    let mut found_voiced_text = false;
    for _ in 0..6000 {
        run_until_pause(&mut vm, 50_000)?;
        if let Some(scene) = vm.active_scene() {
            let voice_active = scene.texts().into_iter().any(|txt| {
                txt.active_voice.is_some() && vm.host().audio().is_playing(txt.sound_id())
            });
            if voice_active {
                found_voiced_text = true;
                break;
            }
        }
        if vm.waiting_for_text_input() || vm.waiting_for_movie() {
            vm.key_pressed();
            continue;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms() + 100);
        let step = next
            .min(vm.guest_time_ms() + 100)
            .max(vm.guest_time_ms() + 1);
        vm.advance_to(step)?;
    }
    assert!(
        found_voiced_text,
        "expected live voiced dialogue in ch00_001"
    );
    assert!(
        vm.host().save_exists(9999),
        "real prologue setup should have created Save(9999) for sys_backselect"
    );

    // Advance 100ms so voice cursor is strictly > 0, and capture reference gameplay frame + voice cursor.
    let mid_t = vm.guest_time_ms() + 100;
    vm.advance_to(mid_t)?;
    run_until_pause(&mut vm, 2_000)?;
    let (saved_voice_pos, saved_time, saved_pos) = {
        let scene = vm.active_scene().unwrap();
        let active_txt = scene
            .texts()
            .into_iter()
            .find(|txt| txt.active_voice.is_some() && vm.host().audio().is_playing(txt.sound_id()))
            .expect("voiced text still playing");
        let (_, pos_ms) = vm.host().audio().playback_state(active_txt.sound_id());
        assert!(pos_ms > 0, "voice cursor should have advanced past 0ms");
        (pos_ms, vm.gameplay_clock_ms(), position_key(&vm))
    };
    let expected_pixels = assert_cpu_matches_vulkan(&vm, &mut gpu)?;

    // Open `sys_menu.nss` via authentic right-click -> click `mnuSAVE` -> opens `sys_save.nss`,
    // then save slot 1!
    vm.right_click()?;
    assert!(
        vm.is_overlay_active(),
        "right-click in gameplay should open sys_menu.nss"
    );
    advance_until_choice(&mut vm, 50, 200)?;
    let mnu_save_pt = choice_center(&vm, b"mnuSAVE")?;
    vm.click(Some(mnu_save_pt));
    advance_until_choice(&mut vm, 50, 200)?;
    let slot1_pt = choice_center(&vm, b"savenum_1")?;
    vm.click(Some(slot1_pt));
    // Step through save write (`DateTime`, `WriteFile` date/cmt/time, `Save(1)` + `thum.npf`).
    advance_until_choice(&mut vm, 50, 200)?;

    // Overwrite-dialog coverage on already-occupied slot 1:
    // 1. Click slot 1 -> overwrite dialog opens -> click MSGWND/MSG_no (cancels overwrite).
    // 2. Click slot 1 again -> click MSGWND/MSG_yes (confirms overwrite).
    let slot1_pt_again = choice_center(&vm, b"savenum_1")?;
    vm.click(Some(slot1_pt_again));
    advance_until_choice(&mut vm, 50, 200)?;
    let no_pt = choice_center(&vm, b"MSGWND/MSG_no")?;
    vm.click(Some(no_pt));
    advance_until_choice(&mut vm, 50, 200)?;

    let slot1_pt_overwrite = choice_center(&vm, b"savenum_1")?;
    vm.click(Some(slot1_pt_overwrite));
    advance_until_choice(&mut vm, 50, 200)?;
    let yes_overwrite_pt = choice_center(&vm, b"MSGWND/MSG_yes")?;
    vm.click(Some(yes_overwrite_pt));
    advance_until_choice(&mut vm, 50, 200)?;

    // Verify DiskSaveStore persisted slot_0001.json + date.npf + cmt.npf + time.npf + valid NPSI thum.npf.
    assert!(save_dir.path().join("slot_0001.json").is_file());
    let date_bytes = fs::read(save_dir.path().join("0001/date.npf"))?;
    assert!(
        std::str::from_utf8(&date_bytes)
            .unwrap_or("")
            .contains("2026"),
        "date.npf should contain DateTime year: {:?}",
        String::from_utf8_lossy(&date_bytes)
    );
    assert!(save_dir.path().join("0001/cmt.npf").is_file());
    assert!(save_dir.path().join("0001/time.npf").is_file());
    let thum_bytes = fs::read(save_dir.path().join("0001/thum.npf"))?;
    let thum = decode_npsi(&thum_bytes)?;
    assert_eq!((thum.width, thum.height), (100, 75));

    // Close sys_save overlay via EXIT (returns to sys_menu.nss), then close sys_menu via mnuCANCEL.
    let exit_pt = choice_center(&vm, b"EXIT")?;
    vm.click(Some(exit_pt));
    advance_until_choice(&mut vm, 50, 200)?;
    let cancel_pt = choice_center(&vm, b"mnuCANCEL")?;
    vm.click(Some(cancel_pt));
    for _ in 0..80 {
        run_until_pause(&mut vm, 50_000)?;
        if !vm.is_overlay_active() {
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms() + 50);
        vm.advance_to(next.max(vm.guest_time_ms() + 1))?;
    }
    assert!(!vm.is_overlay_active());

    // Part 2: Verify `sys_backselect.nss` consuming the real chapter-start `Save(9999)` via
    // `Load(9999, true)` before `sys_load.nss` deletes slot 9999 on normal load (`sys_load.nss:372`).
    assert!(vm.host().save_exists(9999));
    assert!(vm.open_overlay(b"nss/sys_backselect.nss", true)?);
    advance_until_choice(&mut vm, 50, 100)?;
    let yes_pt = choice_center(&vm, b"WND/MSG_yes")?;
    vm.click(Some(yes_pt));
    for _ in 0..200 {
        run_until_pause(&mut vm, 50_000)?;
        if !vm.is_overlay_active() {
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms() + 50);
        vm.advance_to(next.max(vm.guest_time_ms() + 1))?;
    }
    assert!(!vm.is_overlay_active());
    assert!(
        !vm.host().save_exists(9999),
        "Load(9999, true) must delete slot 9999 after restore"
    );
    assert!(
        vm.gameplay_clock_ms() < saved_time,
        "restoring chapter-start Save(9999) should rewind gameplay clock ({} < {saved_time})",
        vm.gameplay_clock_ms()
    );

    // Part 3: Restart a BRAND-NEW VM pointing at `save_dir` and load mid-fade slot 2 via
    // `sys_load.nss`, verifying exact first resumed tick, partial opacity, CPU==Vulkan pixels,
    // and completion + auto-prune of `FadeDelete("色１", 3000, true)`!
    {
        let mut fresh_fade = Vm::with_host(
            &ctx,
            Arc::clone(&vfs),
            Box::new(DiskTestHost::new(save_dir.path(), Rc::clone(&requests))),
        );
        fresh_fade.load_common()?;
        assert!(fresh_fade.open_overlay(b"nss/sys_load.nss", true)?);
        advance_until_choice(&mut fresh_fade, 50, 200)?;
        let load_slot2_pt = choice_center(&fresh_fade, b"savenum_2")?;
        fresh_fade.click(Some(load_slot2_pt));
        for _ in 0..200 {
            run_until_pause(&mut fresh_fade, 50_000)?;
            if !fresh_fade.is_overlay_active() {
                break;
            }
            if fresh_fade.waiting_for_choice() {
                if let Ok(yes_pt) = choice_center(&fresh_fade, b"MSGWND/MSG_yes") {
                    fresh_fade.click(Some(yes_pt));
                    continue;
                }
            }
            let next = fresh_fade
                .next_deadline()
                .unwrap_or_else(|| fresh_fade.guest_time_ms() + 50);
            fresh_fade.advance_to(next.max(fresh_fade.guest_time_ms() + 1))?;
        }
        assert!(
            !fresh_fade.is_overlay_active(),
            "sys_load should have loaded mid-fade slot 2"
        );
        assert_eq!(fresh_fade.gameplay_clock_ms(), fade_saved_time);
        assert_eq!(position_key(&fresh_fade), fade_saved_pos);
        assert_eq!(
            fresh_fade
                .active_scene()
                .unwrap()
                .rectangle(&fade_rect_name)
                .expect("mid-fade 色１ present on first resumed tick")
                .opacity,
            fade_saved_opacity
        );
        let resumed_fade_pixels = assert_cpu_matches_vulkan(&fresh_fade, &mut gpu)?;
        assert_eq!(resumed_fade_pixels, fade_expected_pixels);

        // Advance past the remaining fade duration, let `Request("色１", Disused)` run, then tick
        // one frame so `advance_to_scaled` auto-prunes the unlocked idle `色１`.
        let done_t = fresh_fade.guest_time_ms() + 3_500;
        fresh_fade.advance_to(done_t)?;
        run_until_pause(&mut fresh_fade, 50_000)?;
        let prune_t = fresh_fade.guest_time_ms() + 1;
        fresh_fade.advance_to(prune_t)?;
        assert!(
            fresh_fade
                .active_scene()
                .unwrap()
                .rectangle(&fade_rect_name)
                .is_none(),
            "resumed FadeDelete(\"色１\", 3000, true) should finish and auto-prune 色１"
        );
    }

    // Part 4: Restart a BRAND-NEW VM pointing at `save_dir` (`play` restart equivalence!)
    // and load mid-dialogue slot 1 through the real `sys_load.nss` menu!
    let mut fresh = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(DiskTestHost::new(save_dir.path(), Rc::clone(&requests))),
    );
    fresh.load_common()?;
    assert!(fresh.open_overlay(b"nss/sys_load.nss", true)?);
    advance_until_choice(&mut fresh, 50, 200)?;

    // Hover slot 1 so `MouseOver` displays `ReadFile` date/cmt/time + `thum.npf` thumbnail, then click it.
    let load_slot1_pt = choice_center(&fresh, b"savenum_1")?;
    fresh.pointer(Some(load_slot1_pt));
    assert_cpu_matches_vulkan(&fresh, &mut gpu)?;
    fresh.click(Some(load_slot1_pt));
    // Step through load confirmation dialog (`MSGWND/MSG_yes`) -> `Load(1)`.
    for _ in 0..200 {
        run_until_pause(&mut fresh, 50_000)?;
        if !fresh.is_overlay_active() {
            break;
        }
        if fresh.waiting_for_choice() {
            if let Ok(yes_pt) = choice_center(&fresh, b"MSGWND/MSG_yes") {
                fresh.click(Some(yes_pt));
                continue;
            }
        }
        let next = fresh
            .next_deadline()
            .unwrap_or_else(|| fresh.guest_time_ms() + 50);
        fresh.advance_to(next.max(fresh.guest_time_ms() + 1))?;
    }
    assert!(
        !fresh.is_overlay_active(),
        "sys_load should have loaded slot 1"
    );

    // Verify first resumed tick, guest time, PC, CPU/Vulkan pixels, and live voice cursor!
    assert_eq!(fresh.gameplay_clock_ms(), saved_time);
    assert_eq!(position_key(&fresh), saved_pos);
    let resumed_pixels = assert_cpu_matches_vulkan(&fresh, &mut gpu)?;
    assert_eq!(resumed_pixels, expected_pixels);

    let resumed_voice = fresh
        .active_scene()
        .unwrap()
        .texts()
        .into_iter()
        .find(|txt| txt.active_voice.is_some() && fresh.host().audio().is_playing(txt.sound_id()))
        .expect("voice should be playing immediately after Load(1)");
    let (_, resumed_pos_ms) = fresh
        .host()
        .audio()
        .playback_state(resumed_voice.sound_id());
    assert!(
        resumed_pos_ms.abs_diff(saved_voice_pos) <= 50,
        "resumed voice cursor {resumed_pos_ms}ms should match saved {saved_voice_pos}ms"
    );
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn installed_phase5_config_and_backlog_voice_replay() -> Result<()> {
    let vfs = Vfs::mount(installed_game_root())?;
    let save_dir = tempdir()?;
    let requests = Rc::new(RefCell::new(Vec::new()));
    let (_ctx, mut vm) = boot_to_title(&vfs, save_dir.path(), &requests, false)?;
    let mut gpu = Vulkan::new()?;

    let start_pt = choice_center(&vm, &encode_cp932("タイトル開始"))?;
    vm.click(Some(start_pt));

    // Advance real prologue dialogue until we have >= 3 voiced lines and >= 6 rows in backlog.
    for _ in 0..3500 {
        run_until_pause(&mut vm, 50_000)?;
        let voiced_entries = vm
            .backlog
            .entries
            .iter()
            .filter(|e| e.voice_path.is_some())
            .count();
        if voiced_entries >= 3 && vm.backlog.rows() >= 6 {
            break;
        }
        if vm.waiting_for_text_input() {
            vm.key_pressed();
            continue;
        }
        let next = vm.guest_time_ms() + 50;
        vm.advance_to(next)?;
    }
    assert!(
        vm.backlog.rows() >= 6,
        "expected >=6 backlog rows, got {}",
        vm.backlog.rows()
    );

    // 1. Test `sys_config.nss`: Tab 1 MessageSpeed slider, Tab 2 BGM/VOICE volume sliders, Tab 3 URL `System("OPEN:...")`.
    assert!(vm.open_overlay(b"nss/sys_config.nss", true)?);
    advance_until_choice(&mut vm, 50, 200)?;

    // Keyboard focus traversal on Tab 1: hover `TAB1_select_GameSpeed1`, navigate DOWN to
    // `TAB1_select_MessageSpeed`, press RIGHT to step the disabled slider (warping cursor)!
    let gs1_pt = choice_center(&vm, b"TAB1_select_GameSpeed1")?;
    vm.pointer(Some(gs1_pt));
    let nav_to_slider = vm.navigate(b"DOWN");
    assert!(
        nav_to_slider.is_some(),
        "DOWN from TAB1_select_GameSpeed1 should focus TAB1_select_MessageSpeed"
    );
    let pos_before_key = vm
        .active_scene()
        .unwrap()
        .scrollbar(b"TAB1_select_MessageSpeed")
        .unwrap()
        .position;
    let slider_step_warp = vm.navigate(b"RIGHT");
    assert!(
        slider_step_warp.is_some(),
        "RIGHT on focused TAB1_select_MessageSpeed should step slider and warp cursor"
    );
    advance_until_choice(&mut vm, 50, 50)?;
    let pos_after_key = vm
        .active_scene()
        .unwrap()
        .scrollbar(b"TAB1_select_MessageSpeed")
        .unwrap()
        .position;
    assert_eq!(pos_after_key, pos_before_key + 1);

    // Drag TAB1_select_MessageSpeed (x1=505..646, y=356).
    let (msg_x, msg_y) = {
        let bar = vm
            .active_scene()
            .unwrap()
            .scrollbar(b"TAB1_select_MessageSpeed")
            .unwrap();
        (bar.x + 4, bar.y + 4)
    };
    vm.pointer_press(Some((msg_x, msg_y)));
    advance_until_choice(&mut vm, 50, 50)?;
    vm.pointer(Some((640, msg_y)));
    advance_until_choice(&mut vm, 50, 50)?;
    vm.pointer_release(Some((640, msg_y)));
    let fast_speed = match vm.variables.get(b"#SYSTEM_text_speed") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected #SYSTEM_text_speed: {other:?}"),
    };
    assert!(
        fast_speed < 200.0,
        "dragging MessageSpeed right should lower #SYSTEM_text_speed, got {fast_speed}"
    );

    // Switch to Tab 2 while focus was on Tab 1's scrollbar: keyboard navigation MUST NOT deadlock
    // on the now-hidden Tab 1 scrollbar (`navigate_in` visibility fix)!
    let tab2_pt = choice_center(&vm, b"TAB2_select_tab")?;
    vm.click(Some(tab2_pt));
    advance_until_choice(&mut vm, 50, 100)?;
    assert!(
        vm.navigate(b"TAB").is_some(),
        "keyboard TAB after switching from Tab 1 scrollbar to Tab 2 must not deadlock"
    );

    // Drag TAB2_select_VolumeBGM (x1=510..650, y=194).
    let (bgm_x, bgm_y) = {
        let bar = vm
            .active_scene()
            .unwrap()
            .scrollbar(b"TAB2_select_VolumeBGM")
            .unwrap();
        (bar.x + 4, bar.y + 4)
    };
    vm.pointer_press(Some((bgm_x, bgm_y)));
    advance_until_choice(&mut vm, 50, 50)?;
    vm.pointer(Some((550, bgm_y)));
    advance_until_choice(&mut vm, 50, 50)?;
    vm.pointer_release(Some((550, bgm_y)));
    let bgm_vol = match vm.variables.get(b"#SYSTEM_sound_volume_bgm") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected #SYSTEM_sound_volume_bgm: {other:?}"),
    };
    assert!(
        (100.0..=500.0).contains(&bgm_vol),
        "dragging VolumeBGM left should reduce volume into 100..500, got {bgm_vol}"
    );
    assert_eq!(vm.system().sound_volume_bgm, bgm_vol as i32);

    // Toggle Tab 2 character voice checkbox (`TAB2_select_Character_TAKUMI`) -> sets
    // `#voice_skip_拓巳 = 1`, then EXIT `sys_config.nss` runs `cfgCharacterVoice()` (line 746,
    // including semicolon-less `#SYSTEM_voice_enable_list=""` at line 992) removing CP932 `"拓巳"`.
    let takumi_bytes = encode_cp932("拓巳");
    let voice_skip_takumi = encode_cp932("#voice_skip_拓巳");
    let takumi_pt = choice_center(&vm, b"TAB2_select_Character_TAKUMI")?;
    vm.click(Some(takumi_pt));
    advance_until_choice(&mut vm, 50, 100)?;
    assert_eq!(
        vm.variables.get(&voice_skip_takumi),
        Some(&Value::Number(1.0)),
        "clicking TAB2_select_Character_TAKUMI should toggle #voice_skip_拓巳 on"
    );
    let cfg_exit_first = choice_center(&vm, b"EXIT")?;
    vm.click(Some(cfg_exit_first));
    for _ in 0..80 {
        run_until_pause(&mut vm, 50_000)?;
        if !vm.is_overlay_active() {
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms() + 50);
        vm.advance_to(next.max(vm.guest_time_ms() + 1))?;
    }
    assert!(!vm.is_overlay_active());
    let voice_list_muted = match vm.variables.get(b"#SYSTEM_voice_enable_list") {
        Some(Value::Text(bytes)) => bytes.clone(),
        other => bail!("unexpected #SYSTEM_voice_enable_list: {other:?}"),
    };
    assert!(
        !voice_list_muted
            .windows(takumi_bytes.len())
            .any(|w| w == takumi_bytes.as_slice()),
        "exiting sys_config after toggling TAKUMI voice checkbox should remove 拓巳 from #SYSTEM_voice_enable_list"
    );

    // Re-open `sys_config.nss` (starts on Tab 1) and click `TAB1_select_default` -> runs
    // `cfgDefault()` resetting `#SYSTEM_text_speed`, `#SYSTEM_sound_volume_bgm`, `#voice_skip_拓巳`,
    // restoring 拓巳 in `#SYSTEM_voice_enable_list`, and writing `common.json` via `Save(0)`!
    assert!(vm.open_overlay(b"nss/sys_config.nss", true)?);
    advance_until_choice(&mut vm, 50, 200)?;
    let default_pt = choice_center(&vm, b"TAB1_select_default")?;
    vm.click(Some(default_pt));
    advance_until_choice(&mut vm, 50, 100)?;
    assert_eq!(
        vm.variables.get(b"#SYSTEM_text_speed"),
        Some(&Value::Number(500.0))
    );
    assert_eq!(
        vm.variables.get(b"#SYSTEM_sound_volume_bgm"),
        Some(&Value::Number(600.0))
    );
    assert_eq!(
        vm.variables.get(&voice_skip_takumi),
        Some(&Value::Number(0.0))
    );
    let voice_list_restored = match vm.variables.get(b"#SYSTEM_voice_enable_list") {
        Some(Value::Text(bytes)) => bytes.clone(),
        other => bail!("unexpected restored #SYSTEM_voice_enable_list: {other:?}"),
    };
    assert!(
        voice_list_restored
            .windows(takumi_bytes.len())
            .any(|w| w == takumi_bytes.as_slice()),
        "cfgDefault should restore 拓巳 in #SYSTEM_voice_enable_list"
    );
    assert!(
        save_dir.path().join("common.json").is_file(),
        "cfgDefault Save(0) should write common.json"
    );

    // Switch to Tab 3 and click `TAB3_select_url` -> emits `HostRequest::OpenExternal`.
    let tab3_pt = choice_center(&vm, b"TAB3_select_tab")?;
    vm.click(Some(tab3_pt));
    advance_until_choice(&mut vm, 50, 100)?;
    let url_pt = choice_center(&vm, b"TAB3_select_url")?;
    vm.click(Some(url_pt));
    advance_until_choice(&mut vm, 50, 100)?;
    assert!(
        requests.borrow().iter().any(|r| matches!(
            r,
            HostRequest::OpenExternal(url) if url.starts_with(b"https://www.nitroplus.co.jp/")
        )),
        "expected OpenExternal from TAB3_select_url, got {:?}",
        *requests.borrow()
    );

    // Close sys_config via EXIT.
    let cfg_exit_pt = choice_center(&vm, b"EXIT")?;
    vm.click(Some(cfg_exit_pt));
    for _ in 0..80 {
        run_until_pause(&mut vm, 50_000)?;
        if !vm.is_overlay_active() {
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms() + 50);
        vm.advance_to(next.max(vm.guest_time_ms() + 1))?;
    }
    assert!(!vm.is_overlay_active());

    // 2. Test `sys_backlog.nss`: open via gameplay mouse-wheel up, verify CPU==Vulkan rendering,
    //    click speaker icon for live voice replay, scroll, and close cleanly!
    vm.mouse_wheel(1)?;
    assert!(
        vm.is_overlay_active(),
        "mouse wheel up should launch sys_backlog.nss"
    );
    advance_until_choice(&mut vm, 50, 200)?;

    let _ = assert_cpu_matches_vulkan(&vm, &mut gpu)?;
    let voice_btn = {
        let bv = vm
            .active_scene()
            .unwrap()
            .backlog_view(b"backlog")
            .expect("BacklogView created by sys_backlog.nss");
        assert!(bv.visible_row_count > 0);
        assert!(
            !bv.visible_voices.is_empty(),
            "expected at least one visible voiced backlog row"
        );
        bv.visible_voices[0].clone()
    };

    // Click speaker icon -> live voice replay in SoftwareAudio.
    vm.click(Some((voice_btn.x + 4, voice_btn.y + 4)));
    let replay_sid = vm
        .active_scene()
        .unwrap()
        .backlog_view(b"backlog")
        .unwrap()
        .replay_sound_id()
        .expect("backlog replay sound active");
    assert!(vm.host().audio().is_playing(replay_sid));

    // Close backlog by scrolling down past newest row (`BacklogLine() == 0` -> `sub_404E60`).
    vm.mouse_wheel(-1)?;
    for _ in 0..80 {
        run_until_pause(&mut vm, 50_000)?;
        if !vm.is_overlay_active() {
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms() + 50);
        vm.advance_to(next.max(vm.guest_time_ms() + 1))?;
    }
    assert!(!vm.is_overlay_active());
    assert!(!vm.host().audio().is_playing(replay_sid));

    // Re-open `sys_backlog.nss` via PageUp and close cleanly via right-click (`0x459DB0`).
    vm.page_key(ScrollbarStep::Prev)?;
    assert!(vm.is_overlay_active(), "PageUp should open sys_backlog.nss");
    advance_until_choice(&mut vm, 50, 200)?;
    vm.right_click()?;
    for _ in 0..80 {
        run_until_pause(&mut vm, 50_000)?;
        if !vm.is_overlay_active() {
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms() + 50);
        vm.advance_to(next.max(vm.guest_time_ms() + 1))?;
    }
    assert!(
        !vm.is_overlay_active(),
        "right-click should close sys_backlog.nss cleanly"
    );
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn installed_phase5_extra_gallery_sound_and_tips() -> Result<()> {
    let vfs = Vfs::mount(installed_game_root())?;
    let save_dir = tempdir()?;
    let requests = Rc::new(RefCell::new(Vec::new()));
    let (_ctx, mut vm) = boot_to_title(&vfs, save_dir.path(), &requests, true)?;
    let mut gpu = Vulkan::new()?;

    // Unlock real shipped CG & TIPS flags (including long TIPS #5 `#TIPS_デジャヴ／ジャメヴュ`
    // whose 22-line body exceeds 430px and spawns `tps_ITEM_BAR`!).
    vm.variables.set(
        &encode_cp932("#ev001_01_1_INT01近づく梨深_a"),
        Value::Number(1.0),
    )?;
    for flag in [
        "#TIPS_ＭＭＯＲＰＧ",
        "#TIPS_ＲＭＴ",
        "#TIPS_ＳＮＳ",
        "#TIPS_デジャヴ／ジャメヴュ",
    ] {
        vm.variables.set(&encode_cp932(flag), Value::Number(1.0))?;
    }

    // Click EXTRA (`タイトル特別`) on title screen so all `@CH01`..`@CH30` BGM tracks are loaded!
    let extra_pt = choice_center(&vm, &encode_cp932("タイトル特別"))?;
    vm.click(Some(extra_pt));
    advance_until_choice(&mut vm, 50, 300)?;
    let _ = assert_cpu_matches_vulkan(&vm, &mut gpu)?;

    // 1. Extra Gallery (`extra_gallery.nss`)
    let cg_pt = choice_center(&vm, b"ext_CG")?;
    vm.click(Some(cg_pt));
    advance_until_choice(&mut vm, 50, 250)?;
    let _ = assert_cpu_matches_vulkan(&vm, &mut gpu)?;

    // Click unlocked CG #1 thumbnail -> opens full-screen CG viewer (`show_img`), assert CPU==Vulkan,
    // then dismiss pan + viewer back to the gallery grid!
    let cg1_pt = choice_center(&vm, b"CG_1")?;
    vm.click(Some(cg1_pt));
    let mut saw_show_img = false;
    for _ in 0..120 {
        run_until_pause(&mut vm, 50_000)?;
        if vm.active_scene().unwrap().texture(b"show_img").is_some() {
            saw_show_img = true;
            let _ = assert_cpu_matches_vulkan(&vm, &mut gpu)?;
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms() + 50);
        vm.advance_to(next.max(vm.guest_time_ms() + 1))?;
    }
    assert!(
        saw_show_img,
        "clicking unlocked CG_1 should display show_img"
    );
    // Step through `WaitKey()` + pan completion (`Move("show_img", 3000, ...)` + `wait_show`) back to gallery choice.
    for _ in 0..200 {
        run_until_pause(&mut vm, 50_000)?;
        if vm.waiting_for_choice() {
            break;
        }
        vm.key_pressed();
        let next = vm.guest_time_ms() + 400;
        vm.advance_to(next)?;
    }
    assert!(
        vm.waiting_for_choice(),
        "dismissing CG viewer should return to gallery select"
    );

    // Page Next then Exit back to extra_menu.
    let next_pt = choice_center(&vm, b"NEXT")?;
    vm.click(Some(next_pt));
    advance_until_choice(&mut vm, 50, 150)?;
    let gal_exit_pt = choice_center(&vm, b"EXIT")?;
    vm.click(Some(gal_exit_pt));
    advance_until_choice(&mut vm, 50, 250)?;

    // 2. Extra Sound Library (`extra_sound.nss`)
    let snd_pt = choice_center(&vm, b"ext_SOUNDLIBRARY")?;
    vm.click(Some(snd_pt));
    advance_until_choice(&mut vm, 50, 250)?;
    let _ = assert_cpu_matches_vulkan(&vm, &mut gpu)?;

    // Press PLAY -> verify BGM track plays.
    let play_pt = choice_center(&vm, b"PLAY")?;
    vm.click(Some(play_pt));
    advance_until_choice(&mut vm, 50, 150)?;
    let any_bgm_playing = vm
        .active_scene()
        .unwrap()
        .sounds()
        .objects()
        .into_iter()
        .any(|s| s.category == Category::Bgm && vm.host().audio().is_playing(s.sound_id()));
    assert!(any_bgm_playing, "PLAY in extra_sound.nss should play BGM");

    // Drag SL_VOL scrollbar (x1=388..456, y=107) and verify `#SYSTEM_sound_volume_bgm` updates!
    let (vol_x, vol_y) = {
        let bar = vm.active_scene().unwrap().scrollbar(b"SL_VOL").unwrap();
        (bar.x + 2, bar.y + 2)
    };
    vm.pointer_press(Some((vol_x, vol_y)));
    run_until_pause(&mut vm, 2_000)?;
    vm.pointer(Some((405, vol_y)));
    run_until_pause(&mut vm, 2_000)?;
    vm.pointer_release(Some((405, vol_y)));
    advance_until_choice(&mut vm, 50, 100)?;
    let sl_vol = match vm.variables.get(b"#SYSTEM_sound_volume_bgm") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected #SYSTEM_sound_volume_bgm in extra_sound: {other:?}"),
    };
    assert!(
        (100.0..=500.0).contains(&sl_vol),
        "dragging SL_VOL should update #SYSTEM_sound_volume_bgm, got {sl_vol}"
    );

    // Exit extra_sound back to extra_menu.
    let snd_exit_pt = choice_center(&vm, b"EXIT")?;
    vm.click(Some(snd_exit_pt));
    advance_until_choice(&mut vm, 50, 250)?;

    // 3. Extra TIPS (`extra_tips.nss`)
    let tips_pt = choice_center(&vm, b"ext_TIPS")?;
    vm.click(Some(tips_pt));
    advance_until_choice(&mut vm, 50, 300)?;
    let _ = assert_cpu_matches_vulkan(&vm, &mut gpu)?;

    // Click long unlocked TIPS #5 (`WND_title/tps_ITEM5`) -> body height >= 430 spawns disabled
    // `tps_ITEM_BAR` alongside self-enabled `tps_TITLE_BAR`!
    let item5_pt = choice_center(&vm, b"WND_title/tps_ITEM5")?;
    vm.click(Some(item5_pt));
    advance_until_choice(&mut vm, 50, 150)?;
    let _ = assert_cpu_matches_vulkan(&vm, &mut gpu)?;
    assert_eq!(
        vm.variables.get(b"$itemcursor"),
        Some(&Value::Number(1.0)),
        "long TIPS #5 should enable $itemcursor and create tps_ITEM_BAR"
    );
    {
        let scene = vm.active_scene().unwrap();
        assert!(scene.scrollbar(b"tps_TITLE_BAR").unwrap().enabled);
        assert!(
            !scene.scrollbar(b"tps_ITEM_BAR").unwrap().enabled,
            "tps_ITEM_BAR has no SetScrollbar and must stay disabled"
        );
    }

    // Mouse wheel down scrolls self-enabled `tps_TITLE_BAR` WITHOUT scrolling disabled `tps_ITEM_BAR`!
    let item_y_init = vm
        .active_scene()
        .unwrap()
        .scrollbar(b"tps_ITEM_BAR")
        .unwrap()
        .y;
    let title_y_before = vm
        .active_scene()
        .unwrap()
        .scrollbar(b"tps_TITLE_BAR")
        .unwrap()
        .y;
    vm.mouse_wheel(-1)?;
    advance_until_choice(&mut vm, 50, 100)?;
    vm.page_key(ScrollbarStep::Next)?;
    advance_until_choice(&mut vm, 50, 100)?;
    let title_y_after = vm
        .active_scene()
        .unwrap()
        .scrollbar(b"tps_TITLE_BAR")
        .unwrap()
        .y;
    assert!(
        title_y_after > title_y_before,
        "wheel + PageDown should advance tps_TITLE_BAR ({title_y_before} -> {title_y_after})"
    );
    assert_eq!(
        vm.active_scene()
            .unwrap()
            .scrollbar(b"tps_ITEM_BAR")
            .unwrap()
            .y,
        item_y_init,
        "wheel + PageDown must NOT move disabled tps_ITEM_BAR"
    );
    let tps_pos = match vm.variables.get(b"$tpsTitlePos") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $tpsTitlePos: {other:?}"),
    };
    assert!(
        tps_pos > 0.0,
        "TIPS title list should have scrolled, got {tps_pos}"
    );

    // Track-clicking disabled `tps_ITEM_BAR` below the thumb steps it WITHOUT warping cursor,
    // and dragging it updates `$tpsItemPos` and moves `@WND_comment/*`!
    let (item_bar_x, item_bar_y) = {
        let bar = vm
            .active_scene()
            .unwrap()
            .scrollbar(b"tps_ITEM_BAR")
            .unwrap();
        (bar.x + 2, bar.y)
    };
    let track_click_pt = (item_bar_x, item_bar_y + 180);
    vm.click(Some(track_click_pt));
    assert_eq!(
        vm.last_cursor(),
        track_click_pt,
        "track-clicking disabled tps_ITEM_BAR must NOT warp cursor"
    );
    advance_until_choice(&mut vm, 50, 100)?;
    let item_pos_after_track = match vm.variables.get(b"$tpsItemPos") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $tpsItemPos after track click: {other:?}"),
    };
    assert!(
        item_pos_after_track > 0.0,
        "track-clicking tps_ITEM_BAR should scroll article, got {item_pos_after_track}"
    );
    let (drag_x, drag_y) = {
        let bar = vm
            .active_scene()
            .unwrap()
            .scrollbar(b"tps_ITEM_BAR")
            .unwrap();
        (bar.x + 2, bar.y + 2)
    };
    vm.pointer_press(Some((drag_x, drag_y)));
    advance_until_choice(&mut vm, 50, 50)?;
    vm.pointer(Some((drag_x, 260)));
    advance_until_choice(&mut vm, 50, 50)?;
    vm.pointer_release(Some((drag_x, 260)));
    let item_pos_after_drag = match vm.variables.get(b"$tpsItemPos") {
        Some(Value::Number(n)) => *n,
        other => bail!("unexpected $tpsItemPos after drag: {other:?}"),
    };
    assert!(
        item_pos_after_drag > item_pos_after_track,
        "dragging tps_ITEM_BAR should scroll article further ({item_pos_after_track} -> {item_pos_after_drag})"
    );

    // Exit extra_tips and extra_menu back to title screen cleanly.
    let tips_exit_pt = choice_center(&vm, b"tps_EXIT")?;
    vm.click(Some(tips_exit_pt));
    advance_until_choice(&mut vm, 50, 250)?;
    let menu_exit_pt = choice_center(&vm, b"ext_EXIT")?;
    vm.click(Some(menu_exit_pt));
    advance_until_choice(&mut vm, 50, 300)?;
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn installed_config_tab3_and_menu_display_settings_round_trip() -> Result<()> {
    let vfs = Vfs::mount(installed_game_root())?;
    let save_dir = tempdir()?;
    let requests = Rc::new(RefCell::new(Vec::new()));
    let (_ctx, mut vm) = boot_to_title(&vfs, save_dir.path(), &requests, false)?;

    // Verify `[ウィンドウ] title` from the installed `system/system.ini` is loaded.
    assert!(
        !vm.config().window_title.is_empty(),
        "installed system.ini should populate [ウィンドウ] title"
    );

    // Open `sys_config.nss` and switch to Tab 3 ("Настройки экрана").
    assert!(vm.open_overlay(b"nss/sys_config.nss", true)?);
    advance_until_choice(&mut vm, 50, 200)?;
    let tab3_pt = choice_center(&vm, b"TAB3_select_tab")?;
    vm.click(Some(tab3_pt));
    advance_until_choice(&mut vm, 50, 100)?;
    requests.borrow_mut().clear();

    // 1. Click `Исходное` (`TAB3_select_FixedAspectON`): with HAL enabled and no prior
    //    `#old_video_aspect_fixed`, selects mode 1 (Hardware interpolation).
    let aspect_on = choice_center(&vm, b"TAB3_select_FixedAspectON")?;
    vm.click(Some(aspect_on));
    advance_until_choice(&mut vm, 50, 100)?;
    assert_eq!(vm.system().video_aspect_fixed, 1);
    assert_eq!(
        vm.variables.get(b"#SYSTEM_video_aspect_fixed"),
        Some(&Value::Number(1.0))
    );
    assert!(requests
        .borrow()
        .contains(&HostRequest::SetVideoAspectMode(1)));
    requests.borrow_mut().clear();

    // 2. Click `По соседним пикселям` (`TAB3_select_FixedAspect2`) -> mode 2 (Nearest).
    let aspect_2 = choice_center(&vm, b"TAB3_select_FixedAspect2")?;
    vm.click(Some(aspect_2));
    advance_until_choice(&mut vm, 50, 100)?;
    assert_eq!(vm.system().video_aspect_fixed, 2);
    assert!(requests
        .borrow()
        .contains(&HostRequest::SetVideoAspectMode(2)));
    requests.borrow_mut().clear();

    // 3. Click `Билинейная интерполяция` (`TAB3_select_FixedAspect3`) -> mode 3 (Bilinear).
    let aspect_3 = choice_center(&vm, b"TAB3_select_FixedAspect3")?;
    vm.click(Some(aspect_3));
    advance_until_choice(&mut vm, 50, 100)?;
    assert_eq!(vm.system().video_aspect_fixed, 3);
    assert!(requests
        .borrow()
        .contains(&HostRequest::SetVideoAspectMode(3)));
    requests.borrow_mut().clear();

    // 4. Enter fullscreen via shortcut (`F` / `Alt+Enter`), then click `По размеру экрана`
    //    (`TAB3_select_FixedAspectOFF`): saves `#old_video_aspect_fixed = 3`, sets mode 0,
    //    waits 1000ms (because `#SYSTEM_window_full == true`), and emits SetVideoAspectMode(0).
    vm.toggle_fullscreen();
    assert!(vm.system().window_full);
    assert_eq!(
        vm.variables.get(b"#SYSTEM_window_full"),
        Some(&Value::Number(1.0))
    );
    assert!(requests
        .borrow()
        .contains(&HostRequest::SetFullscreen(true)));
    requests.borrow_mut().clear();

    let aspect_off = choice_center(&vm, b"TAB3_select_FixedAspectOFF")?;
    vm.click(Some(aspect_off));
    advance_until_choice(&mut vm, 50, 100)?;
    assert_eq!(vm.system().video_aspect_fixed, 0);
    assert_eq!(
        vm.variables.get(b"#old_video_aspect_fixed"),
        Some(&Value::Number(3.0))
    );
    assert!(requests
        .borrow()
        .contains(&HostRequest::SetVideoAspectMode(0)));
    requests.borrow_mut().clear();

    // 5. Clicking `Исходное` again restores `#old_video_aspect_fixed` (mode 3).
    let aspect_on = choice_center(&vm, b"TAB3_select_FixedAspectON")?;
    vm.click(Some(aspect_on));
    advance_until_choice(&mut vm, 50, 100)?;
    assert_eq!(vm.system().video_aspect_fixed, 3);
    assert!(requests
        .borrow()
        .contains(&HostRequest::SetVideoAspectMode(3)));
    requests.borrow_mut().clear();

    // 6. Clicking `TAB3_select_url` while fullscreen exits fullscreen and emits OpenExternal.
    let url_pt = choice_center(&vm, b"TAB3_select_url")?;
    vm.click(Some(url_pt));
    advance_until_choice(&mut vm, 50, 100)?;
    assert!(!vm.system().window_full);
    assert!(requests
        .borrow()
        .contains(&HostRequest::SetFullscreen(false)));
    assert!(requests.borrow().iter().any(|r| matches!(
        r,
        HostRequest::OpenExternal(url) if url.starts_with(b"https://www.nitroplus.co.jp/")
    )));
    requests.borrow_mut().clear();

    // 7. Select mode 2, close Config (calls `Save(0)` -> writes `common.json`), and verify
    //    `sys_menu.nss` `mnuFULL` stays in lockstep with `vm.toggle_fullscreen()`.
    let aspect_2 = choice_center(&vm, b"TAB3_select_FixedAspect2")?;
    vm.click(Some(aspect_2));
    advance_until_choice(&mut vm, 50, 100)?;
    let exit_pt = choice_center(&vm, b"EXIT")?;
    vm.click(Some(exit_pt));
    for _ in 0..80 {
        run_until_pause(&mut vm, 50_000)?;
        if !vm.is_overlay_active() {
            break;
        }
        let next = vm
            .next_deadline()
            .unwrap_or_else(|| vm.guest_time_ms() + 50);
        vm.advance_to(next.max(vm.guest_time_ms() + 1))?;
    }
    assert!(!vm.is_overlay_active());

    assert!(vm.open_overlay(b"nss/sys_menu.nss", true)?);
    advance_until_choice(&mut vm, 50, 200)?;
    requests.borrow_mut().clear();
    vm.toggle_fullscreen();
    assert!(vm.system().window_full);
    let mnu_full = choice_center(&vm, b"mnuFULL")?;
    vm.click(Some(mnu_full));
    advance_until_choice(&mut vm, 50, 100)?;
    assert!(!vm.system().window_full);
    assert_eq!(
        *requests.borrow(),
        vec![
            HostRequest::SetFullscreen(true),
            HostRequest::SetFullscreen(false)
        ]
    );

    // 8. Reload `common.json` into a fresh VM (matching `PlayerSession::build`) ->
    //    `#SYSTEM_video_aspect_fixed == 2` is restored and emitted to the host.
    let fresh_requests = Rc::new(RefCell::new(Vec::new()));
    let fresh_ctx = ScriptContext::load(&vfs, b"nss/boot.nss", b"main")?;
    let mut fresh_vm = Vm::with_host(
        &fresh_ctx,
        Arc::clone(&vfs),
        Box::new(DiskTestHost::with_display_profile(
            save_dir.path(),
            Rc::clone(&fresh_requests),
            DisplayProfile {
                direct3d_hal: false,
                ..DisplayProfile::default()
            },
        )),
    );
    assert!(fresh_vm.load_common()?);
    assert_eq!(fresh_vm.system().video_aspect_fixed, 2);
    assert_eq!(
        fresh_vm.variables.get(b"#SYSTEM_video_aspect_fixed"),
        Some(&Value::Number(2.0))
    );
    assert!(fresh_requests
        .borrow()
        .contains(&HostRequest::SetVideoAspectMode(2)));

    // 9. With `direct3d_hal: false`, clicking `TAB3_select_FixedAspect1` in real `sys_config.nss`
    //    rejects hardware interpolation (`EnableDirect3DHAL() == 0`) and restores mode 2.
    fresh_vm.variables.set(b"$Logo", Value::Number(1.0))?;
    advance_until_choice(&mut fresh_vm, 50, 300)?;
    assert!(fresh_vm.open_overlay(b"nss/sys_config.nss", true)?);
    advance_until_choice(&mut fresh_vm, 50, 200)?;
    let tab3_pt = choice_center(&fresh_vm, b"TAB3_select_tab")?;
    fresh_vm.click(Some(tab3_pt));
    advance_until_choice(&mut fresh_vm, 50, 100)?;
    fresh_requests.borrow_mut().clear();

    let aspect_1 = choice_center(&fresh_vm, b"TAB3_select_FixedAspect1")?;
    fresh_vm.click(Some(aspect_1));
    advance_until_choice(&mut fresh_vm, 50, 100)?;
    assert_eq!(
        fresh_vm.system().video_aspect_fixed,
        2,
        "TAB3_select_FixedAspect1 with direct3d_hal=false must restore prior mode 2"
    );
    assert_eq!(
        fresh_vm.variables.get(b"#SYSTEM_video_aspect_fixed"),
        Some(&Value::Number(2.0))
    );
    Ok(())
}
