use anyhow::{Context, Result};
use chaos_interpreter::host::{
    DiskSaveStore, DisplayProfile, HeadlessHost, Host, HostRequest, WallDateTime,
};
use chaos_interpreter::script::vm::{Action, Step, Vm};
use chaos_interpreter::script::ScriptContext;
use chaos_interpreter::sound::{AudioBackend, SoftwareAudio};
use chaos_interpreter::vfs::{display_bytes, Vfs};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Interactive host supplying real wall/monotonic clocks, live audio output, atomic disk saves,
/// and request forwarding for `play()`.
struct PlayerHost {
    started: Instant,
    audio: Box<dyn AudioBackend>,
    saves: DiskSaveStore,
    display_profile: DisplayProfile,
    requests: Rc<RefCell<Vec<HostRequest>>>,
}

impl PlayerHost {
    #[cfg(test)]
    fn new(save_dir: PathBuf, requests: Rc<RefCell<Vec<HostRequest>>>) -> Self {
        Self::with_audio_and_profile(
            save_dir,
            requests,
            Box::new(SoftwareAudio::new()),
            DisplayProfile::default(),
        )
    }

    fn with_audio_and_profile(
        save_dir: PathBuf,
        requests: Rc<RefCell<Vec<HostRequest>>>,
        audio: Box<dyn AudioBackend>,
        display_profile: DisplayProfile,
    ) -> Self {
        Self {
            started: Instant::now(),
            audio,
            saves: DiskSaveStore::new(save_dir),
            display_profile,
            requests,
        }
    }
}

impl Host for PlayerHost {
    fn wall_datetime(&self) -> WallDateTime {
        WallDateTime::now_local()
    }

    fn unix_time_secs(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() as i64)
    }

    fn milli_time_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn display_profile(&self) -> DisplayProfile {
        self.display_profile
    }

    fn audio(&self) -> &dyn AudioBackend {
        self.audio.as_ref()
    }

    fn audio_mut(&mut self) -> &mut dyn AudioBackend {
        self.audio.as_mut()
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

    fn on_request(&mut self, request: HostRequest) {
        self.requests.borrow_mut().push(request);
    }
}

fn validate_external_url(target: &[u8]) -> Option<&str> {
    let url = std::str::from_utf8(target).ok()?.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    if url
        .bytes()
        .any(|b| b <= 0x1F || b == 0x7F || b.is_ascii_whitespace())
    {
        return None;
    }
    Some(url)
}

trait WindowControl {
    fn set_fullscreen(&mut self, fullscreen: bool) -> Result<()>;
    fn set_cursor_visible(&mut self, visible: bool) -> Result<()>;
    fn set_cursor_auto_hide_allowed(&mut self, _allowed: bool) -> Result<()> {
        Ok(())
    }
    fn set_video_aspect_mode(&mut self, mode: i32) -> Result<()>;
    fn open_external(&mut self, _url: &str) -> Result<()> {
        Ok(())
    }
    #[cfg(target_os = "linux")]
    fn warp_pointer(&mut self, point: (i32, i32)) -> Result<()>;
}

#[cfg(target_os = "linux")]
fn spawn_reaped_child(
    command: &mut std::process::Command,
) -> Option<std::thread::JoinHandle<std::io::Result<std::process::ExitStatus>>> {
    use std::process::Stdio;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    std::thread::Builder::new()
        .name("xdg-open-reaper".into())
        .spawn(move || child.wait())
        .ok()
}

#[cfg(target_os = "linux")]
impl WindowControl for chaos_interpreter::window::GameWindow {
    fn set_fullscreen(&mut self, fullscreen: bool) -> Result<()> {
        Self::set_fullscreen(self, fullscreen)
    }

    fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
        Self::set_cursor_visible(self, visible)
    }

    fn set_cursor_auto_hide_allowed(&mut self, allowed: bool) -> Result<()> {
        Self::set_cursor_auto_hide_allowed(self, allowed)
    }

    fn set_video_aspect_mode(&mut self, mode: i32) -> Result<()> {
        Self::set_video_aspect_mode(self, mode)
    }

    fn open_external(&mut self, url: &str) -> Result<()> {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        let _ = spawn_reaped_child(&mut command);
        Ok(())
    }

    fn warp_pointer(&mut self, point: (i32, i32)) -> Result<()> {
        Self::warp_pointer(self, point)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostAction {
    Continue,
    Reset,
    Exit,
}

fn handle_host_requests(
    requests: &Rc<RefCell<Vec<HostRequest>>>,
    mut window: Option<&mut dyn WindowControl>,
    trace: bool,
) -> Result<HostAction> {
    let mut action = HostAction::Continue;
    for request in requests.borrow_mut().drain(..) {
        if trace {
            println!("host request: {request:?}");
        }
        match request {
            HostRequest::SetFullscreen(full) => {
                if let Some(win) = window.as_deref_mut() {
                    win.set_fullscreen(full)?;
                }
            }
            HostRequest::SetCursorVisible(visible) => {
                if let Some(win) = window.as_deref_mut() {
                    win.set_cursor_visible(visible)?;
                }
            }
            HostRequest::SetVideoAspectMode(mode) => {
                if let Some(win) = window.as_deref_mut() {
                    win.set_video_aspect_mode(mode)?;
                }
            }
            HostRequest::OpenExternal(target) => {
                if let (Some(url), Some(win)) =
                    (validate_external_url(&target), window.as_deref_mut())
                {
                    win.open_external(url)?;
                }
            }
            HostRequest::Exit => action = HostAction::Exit,
            HostRequest::Reset if action != HostAction::Exit => action = HostAction::Reset,
            HostRequest::Reset => {}
        }
    }
    Ok(action)
}

/// Execute complete guest statements until the scheduler suspends or the caller's budget expires.
fn execute_ready(vm: &mut Vm, budget: usize, trace: bool) -> Result<usize> {
    for completed in 0..budget {
        let Some(step) = vm.step()? else {
            return Ok(completed);
        };
        if trace {
            trace_step(vm, step);
        }
    }
    Ok(budget)
}

fn print_position(vm: &Vm, reason: &str) {
    if let Some((frame, pc)) = vm.position() {
        println!(
            "{reason} in {} / {} at byte {pc}.",
            display_bytes(&vm.file(frame).path),
            display_bytes(&vm.frame(frame).name)
        );
    } else {
        println!("NSS execution complete.");
    }
}

pub fn run(context: &ScriptContext, vfs: Arc<Vfs>, limit: usize, trace: bool) -> Result<()> {
    let mut vm = Vm::with_host(context, vfs, Box::new(HeadlessHost::with_software_audio()));
    let mut remaining = limit;
    while remaining > 0 {
        remaining -= execute_ready(&mut vm, remaining, trace)?;
        if remaining == 0 {
            break;
        }
        if vm.waiting_for_choice() {
            print_position(&vm, "Waiting for selection");
            return Ok(());
        }
        let Some(deadline) = vm.next_deadline() else {
            print_position(&vm, "Waiting for input");
            return Ok(());
        };
        vm.advance_to(deadline)?;
    }
    print_position(&vm, &format!("Paused after {limit} steps"));
    Ok(())
}

#[cfg(target_os = "linux")]
fn deliver_frame_input_step(
    vm: &mut Vm,
    elapsed_ms: u64,
    events: &[chaos_interpreter::window::InputEvent],
    mut budget: usize,
    trace: bool,
    mut on_step: impl FnMut(Option<(i32, i32)>) -> Result<HostAction>,
) -> Result<HostAction> {
    use chaos_interpreter::window::{InputEvent, WindowKey};

    if events.contains(&InputEvent::Quit) {
        let _ = vm.save_common();
        return Ok(HostAction::Exit);
    }
    vm.advance_to(elapsed_ms)?;
    budget -= execute_ready(vm, budget, trace)?;
    match on_step(None)? {
        HostAction::Continue => {}
        action => return Ok(action),
    }
    for &event in events {
        let mut warp_target = None;
        match event {
            InputEvent::Quit => {
                let _ = vm.save_common();
                return Ok(HostAction::Exit);
            }
            InputEvent::CloseRequested => {
                if !vm.close_requested()? {
                    let _ = vm.save_common();
                    return Ok(HostAction::Exit);
                }
            }
            InputEvent::PointerMoved(point) => vm.pointer(point),
            InputEvent::PointerPressed(point) => vm.pointer_press(point),
            InputEvent::PointerReleased(point) => vm.pointer_release(point),
            InputEvent::MouseWheel(delta) => vm.mouse_wheel(delta)?,
            InputEvent::RightClick => vm.right_click()?,
            InputEvent::KeyPressed(key) => match key {
                WindowKey::Up
                | WindowKey::Down
                | WindowKey::Left
                | WindowKey::Right
                | WindowKey::Tab => {
                    let direction: &[u8] = match key {
                        WindowKey::Up => b"UP",
                        WindowKey::Down => b"DOWN",
                        WindowKey::Left => b"LEFT",
                        WindowKey::Tab => b"TAB",
                        _ => b"RIGHT",
                    };
                    warp_target = vm.navigate(direction);
                }
                WindowKey::PageUp => vm.page_key(chaos_interpreter::scene::ScrollbarStep::Prev)?,
                WindowKey::PageDown => {
                    vm.page_key(chaos_interpreter::scene::ScrollbarStep::Next)?
                }
                WindowKey::Home => vm.page_key(chaos_interpreter::scene::ScrollbarStep::Home)?,
                WindowKey::End => vm.page_key(chaos_interpreter::scene::ScrollbarStep::End)?,
                WindowKey::Confirm => vm.confirm(),
                WindowKey::Auto => vm.toggle_auto(),
                WindowKey::TextErase => vm.toggle_text_erase(),
                WindowKey::Other => vm.key_pressed(),
            },
            InputEvent::SkipHold(active) => vm.set_skip(active),
            InputEvent::ToggleFullscreen => vm.toggle_fullscreen(),
            InputEvent::FullscreenChanged(full) => vm.sync_fullscreen_state(full),
        }
        if let Some(point) = warp_target {
            match on_step(Some(point))? {
                HostAction::Continue => {}
                action => return Ok(action),
            }
        }
        if budget > 0 {
            budget -= execute_ready(vm, budget, trace)?;
        }
        match on_step(None)? {
            HostAction::Continue => {}
            action => return Ok(action),
        }
    }
    Ok(HostAction::Continue)
}

#[cfg(all(target_os = "linux", test))]
fn deliver_frame_input(
    vm: &mut Vm,
    elapsed_ms: u64,
    events: &[chaos_interpreter::window::InputEvent],
    budget: usize,
    trace: bool,
    mut warp: impl FnMut((i32, i32)) -> Result<()>,
) -> Result<bool> {
    let action = deliver_frame_input_step(vm, elapsed_ms, events, budget, trace, |point| {
        if let Some(point) = point {
            warp(point)?;
        }
        Ok(HostAction::Continue)
    })?;
    Ok(action == HostAction::Continue)
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameStatus {
    Present,
    Reset,
    Exit,
}

#[cfg(target_os = "linux")]
fn open_player_audio(live_sdl: bool) -> (Box<dyn AudioBackend>, Option<String>) {
    if live_sdl {
        match chaos_interpreter::sound::SdlAudio::open() {
            Ok(sdl) => {
                let driver = sdl.driver_name().to_string();
                return (Box::new(sdl), Some(driver));
            }
            Err(err) => {
                eprintln!(
                    "warning: failed to open SDL3 audio stream ({err:#}); falling back to silent software timing"
                );
            }
        }
    }
    (Box::new(SoftwareAudio::new()), None)
}

#[cfg(target_os = "linux")]
type AudioOpener = Box<dyn FnMut() -> (Box<dyn AudioBackend>, Option<String>)>;

#[cfg(target_os = "linux")]
struct PlayerSession<'a> {
    context: &'a ScriptContext,
    save_dir: PathBuf,
    display_profile: DisplayProfile,
    trace: bool,
    open_audio: AudioOpener,
    audio_driver: Option<String>,
    requests: Rc<RefCell<Vec<HostRequest>>>,
    vm: Vm,
    last_elapsed_ms: u64,
}

#[cfg(target_os = "linux")]
impl<'a> PlayerSession<'a> {
    #[cfg(test)]
    fn new(
        context: &'a ScriptContext,
        vfs: Arc<Vfs>,
        save_dir: PathBuf,
        trace: bool,
        window: &mut dyn WindowControl,
    ) -> Result<Self> {
        Self::build(
            context,
            vfs,
            save_dir,
            DisplayProfile::default(),
            trace,
            Box::new(|| open_player_audio(false)),
            window,
        )
    }

    fn with_live_audio(
        context: &'a ScriptContext,
        vfs: Arc<Vfs>,
        save_dir: PathBuf,
        max_texture_size: u32,
        trace: bool,
        window: &mut dyn WindowControl,
    ) -> Result<Self> {
        Self::build(
            context,
            vfs,
            save_dir,
            DisplayProfile {
                direct3d_hal: true,
                max_texture_size,
            },
            trace,
            Box::new(|| open_player_audio(true)),
            window,
        )
    }

    fn build(
        context: &'a ScriptContext,
        vfs: Arc<Vfs>,
        save_dir: PathBuf,
        display_profile: DisplayProfile,
        trace: bool,
        mut open_audio: AudioOpener,
        window: &mut dyn WindowControl,
    ) -> Result<Self> {
        let requests = Rc::new(RefCell::new(Vec::new()));
        let (audio, audio_driver) = open_audio();
        let mut vm = Vm::with_host(
            context,
            Arc::clone(&vfs),
            Box::new(PlayerHost::with_audio_and_profile(
                save_dir.clone(),
                Rc::clone(&requests),
                audio,
                display_profile,
            )),
        );
        if let Err(err) = vm.load_common() {
            eprintln!("warning: failed to load common variables: {err:#}");
        }
        handle_host_requests(&requests, Some(window), trace)?;
        window.set_cursor_auto_hide_allowed(vm.cursor_auto_hide_allowed())?;
        Ok(Self {
            context,
            save_dir,
            display_profile,
            trace,
            open_audio,
            audio_driver,
            requests,
            vm,
            last_elapsed_ms: 0,
        })
    }

    fn vm(&self) -> &Vm {
        &self.vm
    }

    fn vm_mut(&mut self) -> &mut Vm {
        &mut self.vm
    }

    fn reset(&mut self, window: &mut dyn WindowControl) -> Result<()> {
        let (prev_full, prev_cursor, prev_aspect) = {
            let sys = self.vm().system();
            (sys.window_full, sys.show_cursor, sys.video_aspect_fixed)
        };
        let save_dir = self.save_dir.clone();
        let requests = Rc::clone(&self.requests);
        let display_profile = self.display_profile;
        let mut next_driver = None;
        let open_audio = &mut self.open_audio;
        let context = self.context;
        // Drop the previous `Host` (and its live `SdlAudio` stream) before opening a replacement
        // audio stream, while preserving `$` scenario variables (such as `$Logo = 1`) and the
        // cached `FontEngine` across `Reset()`.
        self.vm.restart_with_host(context, || {
            let (audio, driver) = open_audio();
            next_driver = driver;
            Box::new(PlayerHost::with_audio_and_profile(
                save_dir,
                requests,
                audio,
                display_profile,
            ))
        })?;
        self.audio_driver = next_driver;
        // Drop queued startup requests and apply exact window diffs against pre-Reset state.
        self.requests.borrow_mut().clear();
        let next = self.vm().system();
        if next.video_aspect_fixed != prev_aspect {
            window.set_video_aspect_mode(next.video_aspect_fixed)?;
        }
        if next.window_full != prev_full {
            window.set_fullscreen(next.window_full)?;
        }
        if next.show_cursor != prev_cursor {
            window.set_cursor_visible(next.show_cursor)?;
        }
        window.set_cursor_auto_hide_allowed(self.vm().cursor_auto_hide_allowed())?;
        Ok(())
    }

    fn step_frame(
        &mut self,
        elapsed_ms: u64,
        events: &[chaos_interpreter::window::InputEvent],
        window: &mut dyn WindowControl,
    ) -> Result<FrameStatus> {
        let delta_ms = elapsed_ms.saturating_sub(self.last_elapsed_ms);
        self.last_elapsed_ms = elapsed_ms;
        let next_guest_ms = self.vm().guest_time_ms().saturating_add(delta_ms);
        let trace = self.trace;
        let requests = Rc::clone(&self.requests);
        // Keep pumping the window even when the guest enters a loop with no waits, flushing
        // queued display/window updates after each step so `warp_pointer` always maps against the
        // latest fullscreen/aspect presentation and post-Reset/Exit events are not delivered.
        let action =
            deliver_frame_input_step(self.vm_mut(), next_guest_ms, events, 512, trace, |point| {
                let action = handle_host_requests(&requests, Some(window), trace)?;
                if action != HostAction::Continue {
                    return Ok(action);
                }
                if let Some(point) = point {
                    window.warp_pointer(point)?;
                }
                Ok(HostAction::Continue)
            })?;
        match action {
            HostAction::Continue => {
                window.set_cursor_auto_hide_allowed(self.vm().cursor_auto_hide_allowed())?;
                if self.vm().position().is_none() {
                    Ok(FrameStatus::Exit)
                } else {
                    Ok(FrameStatus::Present)
                }
            }
            HostAction::Exit => Ok(FrameStatus::Exit),
            HostAction::Reset => {
                self.reset(window)?;
                Ok(FrameStatus::Reset)
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn window_title_for_vfs(vfs: &Vfs) -> String {
    chaos_interpreter::config::SystemConfig::load(vfs)
        .ok()
        .map(|cfg| display_bytes(&cfg.window_title).replace('\0', ""))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Chaos Interpreter".to_string())
}

#[cfg(target_os = "linux")]
pub fn play(context: &ScriptContext, vfs: Arc<Vfs>, save_dir: PathBuf, trace: bool) -> Result<()> {
    use chaos_interpreter::render::{Vulkan, FRAME_CLEAR};
    use chaos_interpreter::window::GameWindow;
    use std::time::Duration;

    let mut gpu = Vulkan::new().context(
        "initializing Vulkan 1.1 compositor (ensure vulkan-icd-loader and a Vulkan 1.1 GPU driver are installed; run `chaos-interpreter verify-pixels --cpu-only` for headless CPU verification)",
    )?;
    let title = window_title_for_vfs(&vfs);
    let mut window = GameWindow::new(&title)?;
    println!(
        "Vulkan compositor on {}, presenting on {}.",
        gpu.device_name(),
        window.device_name()
    );
    let mut session = PlayerSession::with_live_audio(
        context,
        vfs,
        save_dir,
        gpu.max_texture_size(),
        trace,
        &mut window,
    )?;
    if let Some(driver) = &session.audio_driver {
        println!(
            "Audio output via SDL3 ({driver}) at {} Hz stereo.",
            chaos_interpreter::sound::MIXER_SAMPLE_RATE
        );
    }
    loop {
        let frame_start = Instant::now();
        let input = window.poll_input()?;
        let elapsed_ms = input.elapsed.as_millis() as u64;
        match session.step_frame(elapsed_ms, &input.events, &mut window)? {
            FrameStatus::Exit => {
                let _ = session.vm_mut().save_common();
                if session.vm().position().is_none() {
                    println!("NSS execution complete.");
                }
                return Ok(());
            }
            FrameStatus::Reset => {
                gpu.clear_caches();
                continue;
            }
            FrameStatus::Present => {}
        }
        let layers = session
            .vm()
            .active_scene()
            .expect("game VM owns its scene")
            .layers();
        window.present(gpu.compose(FRAME_CLEAR, &layers)?)?;
        std::thread::sleep(Duration::from_micros(16_667).saturating_sub(frame_start.elapsed()));
    }
}

fn trace_step(vm: &Vm, step: Step) {
    println!("{}", format_step(vm, step));
}

fn format_step(vm: &Vm, step: Step) -> String {
    let name = display_bytes(&vm.frame(step.frame).name);
    let path = display_bytes(&vm.file(step.frame).path);
    let effect = match step.action {
        Action::Command { name, args } => {
            let args = args
                .iter()
                .map(|arg| display_bytes(arg))
                .collect::<Vec<_>>();
            format!("{}({})", display_bytes(&name), args.join(", "))
        }
        Action::Select => "select".into(),
        Action::SelectedCase(name) => format!("case {}", display_bytes(&name)),
        Action::Assign(key, value) => format!("{} = {value}", display_bytes(&key)),
        Action::Call(callee) => {
            format!("call {}", display_bytes(&vm.frame(callee).name))
        }
        Action::CallChapter(callee) => format!(
            "call_chapter {}->{}",
            display_bytes(&vm.file(callee).path),
            display_bytes(&vm.frame(callee).name)
        ),
        Action::CallScene(callee) => {
            format!("call_scene {}", display_bytes(&vm.frame(callee).name))
        }
        Action::CallCut(callee) => {
            format!("call_cut {}", display_bytes(&vm.frame(callee).name))
        }
        Action::ShiftScene(callee) => {
            format!("shift_scene {}", display_bytes(&vm.frame(callee).name))
        }
        Action::ShiftCut(callee) => {
            format!("shift_cut {}", display_bytes(&vm.frame(callee).name))
        }
        Action::Branch(taken) => format!("branch {taken}"),
        Action::Return => "return".into(),
        Action::Skip => "skip".into(),
        Action::Request { target, verb } => {
            format!(
                "Request({:?}, {:?})",
                display_bytes(&target),
                display_bytes(&verb)
            )
        }
        Action::CreateColor(args) => {
            let [name, priority, x, y, width, height, color] = args.operands().map(display_bytes);
            format!("CreateColor({name:?}, {priority}, {x}, {y}, {width}, {height}, {color})")
        }
        Action::CreateTexture(args) => {
            let [name, priority, x, y, image] = args.operands().map(display_bytes);
            format!("CreateTexture({name:?}, {priority}, {x}, {y}, {image:?})")
        }
        Action::LoadFont(args) => {
            let [name, face, size, fill, outline, weight, direction, roster] =
                args.operands().map(display_bytes);
            format!("LoadFont({name:?}, {face:?}, {size}, {fill}, {outline}, {weight}, {direction}, {roster:?})")
        }
        Action::Fade(args) => {
            let mut operands = vec![format!("{:?}", display_bytes(&args.target))];
            for value in args.parameters().into_iter().flatten() {
                operands.push(display_bytes(value).into_owned());
            }
            format!("Fade({})", operands.join(", "))
        }
        Action::CreateSound {
            name,
            category,
            path,
        } => {
            let source = match vm.last_step_sound(&name) {
                Some(sound) => sound
                    .asset
                    .as_ref()
                    .map_or_else(|| "silent".into(), ToString::to_string),
                None => "no object".into(),
            };
            format!(
                "CreateSound({:?}, {}, {:?})  object source: {source}",
                display_bytes(&name),
                display_bytes(&category),
                display_bytes(&path)
            )
        }
        Action::SetVolume {
            target,
            duration_ms,
            volume,
            ease,
        } => {
            let ease = ease
                .as_deref()
                .map(|value| format!(", {}", display_bytes(value)))
                .unwrap_or_default();
            format!(
                "SetVolume({:?}, {duration_ms}, {volume}{ease})",
                display_bytes(&target)
            )
        }
        Action::SetAlias { target, alias } => {
            format!(
                "SetAlias({:?}, {:?})",
                display_bytes(&target),
                display_bytes(&alias)
            )
        }
        Action::SetLoopPoint {
            target,
            start_ms,
            end_ms,
        } => {
            format!(
                "SetLoopPoint({:?}, {start_ms}, {end_ms})",
                display_bytes(&target)
            )
        }
    };
    format!("{path} / {name} @{}  {effect}", step.pc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chaos_interpreter::script::vm::Value;
    use std::fs;
    use tempfile::tempdir;

    #[cfg(target_os = "linux")]
    #[test]
    fn deliver_frame_input_steps_between_events_in_the_same_frame() -> Result<()> {
        use chaos_interpreter::window::{InputEvent, WindowKey};

        let dir = tempdir()?;
        fs::write(
            dir.path().join("test.nss"),
            br#"
chapter main {
    CreateChoice("a");
    CreateColor("a/MouseUsual/hit", 1, 0, 0, 8, 8, WHITE);
    WaitKey();
    $first = 1;
    WaitKey();
    $second = 1;
    select {
        case a: { $picked = 1; }
    }
}
"#,
        )?;
        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
        let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));

        let keep_running = deliver_frame_input(
            &mut vm,
            0,
            &[
                InputEvent::KeyPressed(WindowKey::Other),
                InputEvent::KeyPressed(WindowKey::Other),
                InputEvent::PointerPressed(Some((2, 2))),
            ],
            512,
            false,
            |_| Ok(()),
        )?;
        assert!(keep_running);
        assert_eq!(vm.variables.get(b"$first"), Some(&Value::Number(1.0)));
        assert_eq!(vm.variables.get(b"$second"), Some(&Value::Number(1.0)));
        assert_eq!(vm.variables.get(b"$picked"), Some(&Value::Number(1.0)));
        assert!(vm.position().is_none());

        let keep_running =
            deliver_frame_input(&mut vm, 0, &[InputEvent::Quit], 512, false, |_| Ok(()))?;
        assert!(!keep_running);

        // Quit anywhere in the frame exits cleanly without advancing guest time, executing
        // pending statements, or firing earlier same-frame events (e.g. moving toward close).
        fs::write(
            dir.path().join("pending.nss"),
            b"\nchapter main { Draw(); }\n",
        )?;
        let pending_ctx = ScriptContext::load(&vfs, b"pending.nss", b"main")?;
        let mut pending_vm = Vm::with_vfs(&pending_ctx, Arc::clone(&vfs));
        let initial_pc = pending_vm.position();
        let keep_running =
            deliver_frame_input(&mut pending_vm, 0, &[InputEvent::Quit], 512, false, |_| {
                Ok(())
            })?;
        assert!(!keep_running);
        assert_eq!(pending_vm.position(), initial_pc);

        let keep_running = deliver_frame_input(
            &mut pending_vm,
            100,
            &[
                InputEvent::PointerMoved(Some((2, 2))),
                InputEvent::PointerMoved(None),
                InputEvent::Quit,
            ],
            512,
            false,
            |_| Ok(()),
        )?;
        assert!(!keep_running);
        assert_eq!(pending_vm.position(), initial_pc);

        // With active timed actions and waits, a frame containing Quit does not advance the clock.
        fs::write(
            dir.path().join("timed.nss"),
            br#"
chapter main {
    CreateColor("box", 1, 0, 0, 8, 8, WHITE);
    Fade("box", 100, 0, null, false);
    Wait(50);
    Draw();
}
"#,
        )?;
        let timed_ctx = ScriptContext::load(&vfs, b"timed.nss", b"main")?;
        let mut timed_vm = Vm::with_vfs(&timed_ctx, Arc::clone(&vfs));
        assert!(deliver_frame_input(
            &mut timed_vm,
            0,
            &[],
            512,
            false,
            |_| Ok(())
        )?);
        assert_eq!(timed_vm.next_deadline(), Some(50));
        assert_eq!(
            timed_vm.scene().unwrap().rectangle(b"box").unwrap().opacity,
            255
        );
        let keep_running = deliver_frame_input(
            &mut timed_vm,
            100,
            &[InputEvent::PointerMoved(Some((2, 2))), InputEvent::Quit],
            512,
            false,
            |_| Ok(()),
        )?;
        assert!(!keep_running);
        assert_eq!(timed_vm.next_deadline(), Some(50));
        assert_eq!(
            timed_vm.scene().unwrap().rectangle(b"box").unwrap().opacity,
            255
        );

        // Key/click events followed by Quit in the same frame neither confirm choices,
        // warp the pointer, nor mutate focus.
        fs::write(
            dir.path().join("nav.nss"),
            br#"
chapter main {
    CreateChoice("a");
    CreateColor("a/MouseUsual/hit", 1, 0, 0, 8, 8, WHITE);
    CreateChoice("b");
    CreateColor("b/MouseUsual/hit", 1, 20, 0, 8, 8, WHITE);
    SetNextFocus("a/MouseUsual/hit", "b/MouseUsual/hit", DOWN);
    select {
        case a: { $picked = 1; }
        case b: { $picked = 2; }
    }
}
"#,
        )?;
        let nav_ctx = ScriptContext::load(&vfs, b"nav.nss", b"main")?;
        let mut nav_vm = Vm::with_vfs(&nav_ctx, vfs);
        let keep_running = deliver_frame_input(&mut nav_vm, 0, &[], 512, false, |_| Ok(()))?;
        assert!(keep_running);
        assert!(nav_vm.waiting_for_choice());
        let mut warped = false;
        let keep_running = deliver_frame_input(
            &mut nav_vm,
            16,
            &[
                InputEvent::PointerPressed(Some((2, 2))),
                InputEvent::KeyPressed(WindowKey::Down),
                InputEvent::Quit,
            ],
            512,
            false,
            |_| {
                warped = true;
                Ok(())
            },
        )?;
        assert!(!keep_running);
        assert!(!warped);
        assert!(nav_vm.waiting_for_choice());
        assert_eq!(nav_vm.variables.get(b"$picked"), None);
        assert_eq!(nav_vm.scene().unwrap().focused_choice(), None);
        Ok(())
    }

    #[test]
    fn format_step_reports_create_sound_in_the_executing_chapter_manager() -> Result<()> {
        let dir = tempdir()?;
        fs::write(dir.path().join("root.wav"), b"root")?;
        fs::write(dir.path().join("child.wav"), b"child")?;
        fs::write(
            dir.path().join("root.nss"),
            br#"
chapter main {
    CreateSound("bgm", BGM, "root");
    CreateSound("only_root", BGM, "root");
    call_chapter child.nss;
}
"#,
        )?;
        fs::write(
            dir.path().join("child.nss"),
            br#"
chapter main {
    CreateSound("bgm", BGM, "child");
    CreateSound("only_root", BGM, "missing");
}
"#,
        )?;
        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
        let mut vm = Vm::with_vfs(&ctx, vfs);
        let mut lines = Vec::new();
        while let Some(step) = vm.step()? {
            if matches!(step.action, Action::CreateSound { .. }) {
                lines.push(format_step(&vm, step));
            }
        }
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("root.wav"), "{}", lines[0]);
        assert!(lines[1].contains("root.wav"), "{}", lines[1]);
        assert!(lines[2].contains("child.wav"), "{}", lines[2]);
        assert!(
            lines[3].contains("object source: no object"),
            "{}",
            lines[3]
        );
        Ok(())
    }

    #[test]
    fn player_host_provides_wall_clocks_and_handles_requests() -> Result<()> {
        #[derive(Default)]
        struct MockWindow {
            fullscreen: Option<bool>,
            cursor_visible: Option<bool>,
            aspect_mode: Option<i32>,
        }
        impl WindowControl for MockWindow {
            fn set_fullscreen(&mut self, fullscreen: bool) -> Result<()> {
                self.fullscreen = Some(fullscreen);
                Ok(())
            }
            fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
                self.cursor_visible = Some(visible);
                Ok(())
            }
            fn set_video_aspect_mode(&mut self, mode: i32) -> Result<()> {
                self.aspect_mode = Some(mode);
                Ok(())
            }
            #[cfg(target_os = "linux")]
            fn warp_pointer(&mut self, _point: (i32, i32)) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempdir()?;
        let queue = Rc::new(RefCell::new(Vec::new()));
        let mut host = PlayerHost::new(dir.path().join("saves"), Rc::clone(&queue));
        assert!(host.unix_time_secs() > 1_577_836_800);
        assert!(host.wall_datetime().year >= 2020);
        assert!(host.milli_time_ms() < 60_000);
        assert!(host.display_profile().direct3d_hal);

        assert!(!host.save_exists(9999));
        host.write_save(9999, b"payload")?;
        assert!(host.save_exists(9999));
        assert_eq!(host.read_save(9999)?, Some(b"payload".to_vec()));
        host.delete_save(9999)?;
        assert!(!host.save_exists(9999));

        let mut win = MockWindow::default();
        host.on_request(HostRequest::SetFullscreen(true));
        host.on_request(HostRequest::SetCursorVisible(false));
        host.on_request(HostRequest::SetVideoAspectMode(2));
        assert_eq!(
            handle_host_requests(&queue, Some(&mut win), false)?,
            HostAction::Continue
        );
        assert!(queue.borrow().is_empty());
        assert_eq!(win.fullscreen, Some(true));
        assert_eq!(win.cursor_visible, Some(false));
        assert_eq!(win.aspect_mode, Some(2));

        host.on_request(HostRequest::Reset);
        assert_eq!(
            handle_host_requests(&queue, Some(&mut win), false)?,
            HostAction::Reset
        );

        host.on_request(HostRequest::Reset);
        host.on_request(HostRequest::Exit);
        assert_eq!(
            handle_host_requests(&queue, Some(&mut win), false)?,
            HostAction::Exit
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn player_session_handles_startup_common_load_clock_rollback_reset_and_exit() -> Result<()> {
        use chaos_interpreter::save::{
            CommonSnapshot, GuestBytes, SavedValue, SavedVar, SCHEMA_VERSION,
        };

        #[derive(Default)]
        struct RecordingWindow {
            fullscreen: Vec<bool>,
            cursor: Vec<bool>,
            aspect: Vec<i32>,
        }
        impl WindowControl for RecordingWindow {
            fn set_fullscreen(&mut self, fullscreen: bool) -> Result<()> {
                self.fullscreen.push(fullscreen);
                Ok(())
            }
            fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
                self.cursor.push(visible);
                Ok(())
            }
            fn set_video_aspect_mode(&mut self, mode: i32) -> Result<()> {
                self.aspect.push(mode);
                Ok(())
            }
            fn warp_pointer(&mut self, _point: (i32, i32)) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempdir()?;
        let save_dir = tempdir()?;
        // Pre-seed common.json with fullscreen=true so startup applies it before frame 1.
        let store = DiskSaveStore::new(save_dir.path().to_path_buf());
        let seeded = CommonSnapshot {
            schema_version: SCHEMA_VERSION,
            common: vec![SavedVar {
                name: GuestBytes(b"#SYSTEM_window_full".to_vec()),
                value: SavedValue::Number(1.0),
            }],
            read_text: Vec::new(),
        };
        store.write_common(&seeded.to_json_bytes()?)?;

        fs::write(
            dir.path().join("flow.nss"),
            br#"
chapter main {
    Wait(50);
    if (#stage == 0) {
        Save(1);
        Wait(200);
        if (#reloaded == 0) {
            #reloaded = 1;
            Load(1, false);
        }
        // After Load(1) rolls guest time back from 250ms to 50ms, Wait(200) runs again to 250ms.
        #stage = 1;
        // Set scenario-only window overrides, then Reset -- window must reconcile back!
        $SYSTEM_show_cursor = true;
        $SYSTEM_video_aspect_fixed = 2;
        Save(0);
        Reset();
    }
    if (#stage == 1) {
        Exit();
    }
}
"#,
        )?;
        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"flow.nss", b"main")?;
        let mut win = RecordingWindow::default();
        let mut session = PlayerSession::new(
            &ctx,
            Arc::clone(&vfs),
            save_dir.path().to_path_buf(),
            false,
            &mut win,
        )?;
        // Startup common.json immediately applied SetFullscreen(true).
        assert_eq!(win.fullscreen, vec![true]);

        // Frame 1 (t=0): reaches Wait(50).
        assert_eq!(session.step_frame(0, &[], &mut win)?, FrameStatus::Present);
        // Frame 2 (t=50): completes Wait(50), executes Save(1), parks at Wait(200) (until 250).
        assert_eq!(session.step_frame(50, &[], &mut win)?, FrameStatus::Present);
        assert!(store.save_exists(1));
        // Frame 3 (t=260): completes Wait(200), executes Load(1) rolling guest_time_ms back to 50!
        assert_eq!(
            session.step_frame(260, &[], &mut win)?,
            FrameStatus::Present
        );
        assert_eq!(session.vm().guest_time_ms(), 50);
        // Frame 4 (t=276, delta=+16): guest clock advances monotonically from 50 -> 66 (no backwards error!).
        assert_eq!(
            session.step_frame(276, &[], &mut win)?,
            FrameStatus::Present
        );
        assert_eq!(session.vm().guest_time_ms(), 66);
        // Frame 5 (t=476, delta=+200 -> guest 266 >= 250): wakes Wait(200), sets cursor=true & aspect=2, calls Reset()!
        assert_eq!(session.step_frame(476, &[], &mut win)?, FrameStatus::Reset);
        // Reset reconciled scenario-only cursor=true -> false and aspect=2 -> 0, while keeping common fullscreen=true!
        assert_eq!(win.cursor, vec![true, false]);
        assert_eq!(win.aspect, vec![2, 0]);
        assert_eq!(win.fullscreen, vec![true]);
        // Frame 6 & 7: freshly reset VM loads #stage=1 from common.json, waits 50ms, and executes Exit().
        assert_eq!(
            session.step_frame(476, &[], &mut win)?,
            FrameStatus::Present
        );
        assert_eq!(session.step_frame(530, &[], &mut win)?, FrameStatus::Exit);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn player_session_reset_drops_previous_audio_backend_before_opening_replacement() -> Result<()>
    {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct NoopWindow;
        impl WindowControl for NoopWindow {
            fn set_fullscreen(&mut self, _fullscreen: bool) -> Result<()> {
                Ok(())
            }
            fn set_cursor_visible(&mut self, _visible: bool) -> Result<()> {
                Ok(())
            }
            fn set_video_aspect_mode(&mut self, _mode: i32) -> Result<()> {
                Ok(())
            }
            fn warp_pointer(&mut self, _point: (i32, i32)) -> Result<()> {
                Ok(())
            }
        }

        struct ExclusiveAudio {
            active: Arc<AtomicUsize>,
        }
        impl Drop for ExclusiveAudio {
            fn drop(&mut self) {
                self.active.fetch_sub(1, Ordering::SeqCst);
            }
        }
        impl AudioBackend for ExclusiveAudio {}

        let dir = tempdir()?;
        let save_dir = tempdir()?;
        fs::write(
            dir.path().join("reset.nss"),
            b"\nchapter main {\n    if (#done == 0) { #done = 1; Save(0); Reset(); }\n    Exit();\n}\n",
        )?;
        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"reset.nss", b"main")?;
        let mut win = NoopWindow;

        let active = Arc::new(AtomicUsize::new(0));
        let opens = Arc::new(AtomicUsize::new(0));
        let active_open = Arc::clone(&active);
        let opens_open = Arc::clone(&opens);
        let mut session = PlayerSession::build(
            &ctx,
            Arc::clone(&vfs),
            save_dir.path().to_path_buf(),
            DisplayProfile::default(),
            false,
            Box::new(move || {
                let prev = active_open.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    prev, 0,
                    "previous AudioBackend must be dropped before opening replacement"
                );
                opens_open.fetch_add(1, Ordering::SeqCst);
                (
                    Box::new(ExclusiveAudio {
                        active: Arc::clone(&active_open),
                    }),
                    Some("exclusive-test".to_string()),
                )
            }),
            &mut win,
        )?;
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!(active.load(Ordering::SeqCst), 1);

        assert_eq!(session.step_frame(0, &[], &mut win)?, FrameStatus::Reset);
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        assert_eq!(active.load(Ordering::SeqCst), 1);

        assert_eq!(session.step_frame(16, &[], &mut win)?, FrameStatus::Exit);
        drop(session);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn player_host_user_files_open_external_close_requested_right_click_and_reset_preserves_logo(
    ) -> Result<()> {
        use chaos_interpreter::window::InputEvent;

        #[derive(Default)]
        struct CaptureWindow {
            opened_urls: Vec<String>,
        }
        impl WindowControl for CaptureWindow {
            fn set_fullscreen(&mut self, _fullscreen: bool) -> Result<()> {
                Ok(())
            }
            fn set_cursor_visible(&mut self, _visible: bool) -> Result<()> {
                Ok(())
            }
            fn set_video_aspect_mode(&mut self, _mode: i32) -> Result<()> {
                Ok(())
            }
            fn open_external(&mut self, url: &str) -> Result<()> {
                self.opened_urls.push(url.to_string());
                Ok(())
            }
            fn warp_pointer(&mut self, _point: (i32, i32)) -> Result<()> {
                Ok(())
            }
        }

        // 1. PlayerHost user files, custom DisplayProfile, and OpenExternal validation.
        let save_dir = tempdir()?;
        let queue = Rc::new(RefCell::new(Vec::new()));
        let mut host = PlayerHost::with_audio_and_profile(
            save_dir.path().to_path_buf(),
            Rc::clone(&queue),
            Box::new(SoftwareAudio::new()),
            DisplayProfile {
                direct3d_hal: true,
                max_texture_size: 4096,
            },
        );
        assert_eq!(host.display_profile().max_texture_size, 4096);
        assert_eq!(host.display_profile().clamped_max_texture_size(), 2048);
        host.write_user_file(b"save/0001/thum.npf", b"NPSI_TEST")?;
        assert_eq!(
            host.read_user_file(b"save/0001/thum.npf")?,
            Some(b"NPSI_TEST".to_vec())
        );

        let mut win = CaptureWindow::default();
        host.on_request(HostRequest::OpenExternal(
            b"https://example.com/ok".to_vec(),
        ));
        host.on_request(HostRequest::OpenExternal(b"file:///etc/passwd".to_vec()));
        host.on_request(HostRequest::OpenExternal(b"http://bad\nurl".to_vec()));
        host.on_request(HostRequest::OpenExternal(b"http://bad url".to_vec()));
        assert_eq!(
            handle_host_requests(&queue, Some(&mut win), false)?,
            HostAction::Continue
        );
        assert_eq!(win.opened_urls, vec!["https://example.com/ok"]);

        // 2. CloseRequested triggers `sys_close` overlay if configured, or flushes common & exits if not;
        //    RightClick cancels skip or opens `sys_menu`; Reset preserves `$Logo = 1`!
        let dir = tempdir()?;
        fs::write(
            dir.path().join("sys_close.nss"),
            b"\nchapter main {\n    $close_ran = 1;\n    Exit();\n}\n",
        )?;
        fs::write(
            dir.path().join("main.nss"),
            br#"
chapter main {
    if ($Logo == 0) {
        $Logo = 1;
        #common_marker = 7;
        Reset();
    }
    $SYSTEM_script_close = "sys_close.nss";
    WaitKey();
}
"#,
        )?;
        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
        let mut session = PlayerSession::new(
            &ctx,
            Arc::clone(&vfs),
            save_dir.path().to_path_buf(),
            false,
            &mut win,
        )?;
        // First run sets `$Logo = 1` and executes `Reset()`.
        assert_eq!(session.step_frame(0, &[], &mut win)?, FrameStatus::Reset);
        // After Reset(), `$Logo` is preserved as `1` (native `0x4546D0` -> `0x451070`)!
        assert_eq!(
            session.vm().variables.get(b"$Logo"),
            Some(&Value::Number(1.0))
        );
        assert_eq!(
            session.vm().variables.get(b"#common_marker"),
            Some(&Value::Number(7.0))
        );
        // Re-runs main, skips `if ($Logo == 0)`, sets `$SYSTEM_script_close`, parks at `WaitKey()`.
        assert_eq!(session.step_frame(16, &[], &mut win)?, FrameStatus::Present);
        // CloseRequested launches `sys_close.nss` overlay which sets `$close_ran = 1` and calls `Exit()`.
        assert_eq!(
            session.step_frame(32, &[InputEvent::CloseRequested], &mut win)?,
            FrameStatus::Exit
        );
        assert_eq!(
            session.vm().variables.get(b"$close_ran"),
            Some(&Value::Number(1.0))
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_reaped_child_reaps_exited_process_and_handles_missing_binary() {
        let mut ok_cmd = std::process::Command::new("sh");
        ok_cmd.arg("-c").arg("exit 0");
        let handle = spawn_reaped_child(&mut ok_cmd).expect("sh should spawn");
        let status = handle
            .join()
            .expect("reaper thread should not panic")
            .expect("child.wait should succeed");
        assert!(status.success());

        let mut missing_cmd = std::process::Command::new("/nonexistent-nss-open-external-binary");
        assert!(spawn_reaped_child(&mut missing_cmd).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fullscreen_shortcuts_wm_sync_and_window_title_keep_vm_and_window_consistent() -> Result<()> {
        use chaos_interpreter::window::InputEvent;

        #[derive(Default)]
        struct TrackingWindow {
            fullscreen_calls: Vec<bool>,
            aspect_calls: Vec<i32>,
        }
        impl WindowControl for TrackingWindow {
            fn set_fullscreen(&mut self, fullscreen: bool) -> Result<()> {
                self.fullscreen_calls.push(fullscreen);
                Ok(())
            }
            fn set_cursor_visible(&mut self, _visible: bool) -> Result<()> {
                Ok(())
            }
            fn set_video_aspect_mode(&mut self, mode: i32) -> Result<()> {
                self.aspect_calls.push(mode);
                Ok(())
            }
            fn warp_pointer(&mut self, _point: (i32, i32)) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempdir()?;
        let save_dir = tempdir()?;
        fs::create_dir_all(dir.path().join("system"))?;
        fs::write(
            dir.path().join("system/system.ini"),
            chaos_interpreter::vfs::guest_bytes(
                "[ウィンドウ]\r\ntitle = Chaos;HEad Title\r\n[スクリプト]\r\nstart = main.nss\r\n",
            )?,
        )?;
        fs::write(
            dir.path().join("main.nss"),
            br#"
chapter main {
    CreateChoice("toggle");
    CreateColor("toggle/MouseUsual/hit", 1, 0, 0, 20, 20, WHITE);
    WaitKey();
    $woke = 1;
    select {
        case toggle: {
            #SYSTEM_window_full = !#SYSTEM_window_full;
        }
    }
    WaitKey();
}
"#,
        )?;
        let vfs = Vfs::mount(dir.path())?;
        assert_eq!(window_title_for_vfs(&vfs), "Chaos;HEad Title");

        // Missing or empty title falls back to "Chaos Interpreter".
        let empty_dir = tempdir()?;
        let empty_vfs = Vfs::mount(empty_dir.path())?;
        assert_eq!(window_title_for_vfs(&empty_vfs), "Chaos Interpreter");

        let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
        let mut win = TrackingWindow::default();
        let mut session = PlayerSession::new(
            &ctx,
            Arc::clone(&vfs),
            save_dir.path().to_path_buf(),
            false,
            &mut win,
        )?;
        assert_eq!(session.step_frame(0, &[], &mut win)?, FrameStatus::Present);
        assert_eq!(session.vm().variables.get(b"$woke"), None);

        // ToggleFullscreen (`F` / `Alt+Enter`) enters fullscreen, updates `#SYSTEM_window_full`,
        // forwards `SetFullscreen(true)`, and does NOT wake `WaitKey()`.
        assert_eq!(
            session.step_frame(16, &[InputEvent::ToggleFullscreen], &mut win)?,
            FrameStatus::Present
        );
        assert!(session.vm().system().window_full);
        assert_eq!(
            session.vm().variables.get(b"#SYSTEM_window_full"),
            Some(&Value::Number(1.0))
        );
        assert_eq!(win.fullscreen_calls, vec![true]);
        assert_eq!(session.vm().variables.get(b"$woke"), None);

        // Wake `WaitKey()` with an ordinary key, then click the `mnuFULL`-style choice
        // (`#SYSTEM_window_full = !#SYSTEM_window_full`): must cleanly toggle back to windowed.
        assert_eq!(
            session.step_frame(
                32,
                &[
                    InputEvent::KeyPressed(chaos_interpreter::window::WindowKey::Other),
                    InputEvent::PointerPressed(Some((5, 5))),
                ],
                &mut win,
            )?,
            FrameStatus::Present
        );
        assert_eq!(
            session.vm().variables.get(b"$woke"),
            Some(&Value::Number(1.0))
        );
        assert!(!session.vm().system().window_full);
        assert_eq!(
            session.vm().variables.get(b"#SYSTEM_window_full"),
            Some(&Value::Number(0.0))
        );
        assert_eq!(win.fullscreen_calls, vec![true, false]);

        // External WM FullscreenChanged syncs VM & `#SYSTEM_window_full` without echoing
        // `SetFullscreen` back to the window.
        assert_eq!(
            session.step_frame(48, &[InputEvent::FullscreenChanged(true)], &mut win)?,
            FrameStatus::Present
        );
        assert!(session.vm().system().window_full);
        assert_eq!(
            session.vm().variables.get(b"#SYSTEM_window_full"),
            Some(&Value::Number(1.0))
        );
        assert_eq!(win.fullscreen_calls, vec![true, false]);

        // Quit in the same frame as ToggleFullscreen exits cleanly without flipping state first.
        assert_eq!(
            session.step_frame(
                64,
                &[InputEvent::ToggleFullscreen, InputEvent::Quit],
                &mut win,
            )?,
            FrameStatus::Exit
        );
        assert!(session.vm().system().window_full);
        assert_eq!(
            session.vm().variables.get(b"#SYSTEM_window_full"),
            Some(&Value::Number(1.0))
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn same_frame_fullscreen_toggle_updates_window_before_warp_and_stops_on_reset() -> Result<()> {
        use chaos_interpreter::window::{InputEvent, WindowKey};

        #[derive(Default)]
        struct OrderedWindow {
            ops: Vec<String>,
        }
        impl WindowControl for OrderedWindow {
            fn set_fullscreen(&mut self, fullscreen: bool) -> Result<()> {
                self.ops.push(format!("fullscreen:{fullscreen}"));
                Ok(())
            }
            fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
                self.ops.push(format!("cursor:{visible}"));
                Ok(())
            }
            fn set_video_aspect_mode(&mut self, mode: i32) -> Result<()> {
                self.ops.push(format!("aspect:{mode}"));
                Ok(())
            }
            fn warp_pointer(&mut self, point: (i32, i32)) -> Result<()> {
                self.ops.push(format!("warp:{},{}", point.0, point.1));
                Ok(())
            }
        }

        let dir = tempdir()?;
        let save_dir = tempdir()?;
        fs::write(
            dir.path().join("nav_reset.nss"),
            br#"
chapter main {
    if (#done_reset == 1) {
        WaitKey();
    }
    CreateChoice("a");
    CreateColor("a/MouseUsual/hit", 1, 10, 10, 20, 20, WHITE);
    CreateChoice("b");
    CreateColor("b/MouseUsual/hit", 1, 100, 100, 20, 20, WHITE);
    SetNextFocus("a/MouseUsual/hit", "b/MouseUsual/hit", DOWN);
    SetNextFocus("b/MouseUsual/hit", "a/MouseUsual/hit", DOWN);
    select {
        case a: {
            #done_reset = 1;
            $SYSTEM_video_aspect_fixed = 2;
            Reset();
        }
        case b: {
            #SYSTEM_video_aspect_fixed = 2;
        }
    }
    WaitKey();
}
"#,
        )?;
        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"nav_reset.nss", b"main")?;
        let mut win = OrderedWindow::default();
        let mut session = PlayerSession::new(
            &ctx,
            Arc::clone(&vfs),
            save_dir.path().to_path_buf(),
            false,
            &mut win,
        )?;
        assert_eq!(session.step_frame(0, &[], &mut win)?, FrameStatus::Present);

        // 1. Same-frame ToggleFullscreen + Down arrow: `set_fullscreen(true)` must be applied to
        //    the window BEFORE `warp_pointer` so pointer mapping uses the new fullscreen geometry.
        assert_eq!(
            session.step_frame(
                16,
                &[
                    InputEvent::ToggleFullscreen,
                    InputEvent::KeyPressed(WindowKey::Down),
                ],
                &mut win,
            )?,
            FrameStatus::Present
        );
        assert_eq!(win.ops, vec!["fullscreen:true", "warp:110,110"]);
        win.ops.clear();

        // 2. Click choice `a` (which sets scenario `$SYSTEM_video_aspect_fixed = 2` and calls
        //    `Reset()`) with a trailing `ToggleFullscreen` in the SAME frame: the trailing event
        //    must NOT run on the torn-down VM, fullscreen toggled via `F` persists via `Reset()`'s
        //    `save_common()`, and scenario-only aspect=2 reverts cleanly to 0.
        assert_eq!(
            session.step_frame(
                32,
                &[
                    InputEvent::PointerPressed(Some((20, 20))),
                    InputEvent::ToggleFullscreen,
                ],
                &mut win,
            )?,
            FrameStatus::Reset
        );
        assert_eq!(win.ops, vec!["aspect:2", "aspect:0"]);
        assert!(session.vm().system().window_full);
        assert_eq!(
            session.vm().variables.get(b"#SYSTEM_window_full"),
            Some(&Value::Number(1.0))
        );
        assert_eq!(session.vm().system().video_aspect_fixed, 0);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn player_session_tracks_cursor_auto_hide_across_locks_choices_and_overlays() -> Result<()> {
        use chaos_interpreter::window::InputEvent;

        #[derive(Default)]
        struct CursorWindow {
            pinned: Vec<bool>,
            auto_hide: Vec<bool>,
        }
        impl WindowControl for CursorWindow {
            fn set_fullscreen(&mut self, _fullscreen: bool) -> Result<()> {
                Ok(())
            }
            fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
                self.pinned.push(visible);
                Ok(())
            }
            fn set_cursor_auto_hide_allowed(&mut self, allowed: bool) -> Result<()> {
                self.auto_hide.push(allowed);
                Ok(())
            }
            fn set_video_aspect_mode(&mut self, _mode: i32) -> Result<()> {
                Ok(())
            }
            fn warp_pointer(&mut self, _point: (i32, i32)) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempdir()?;
        let save_dir = tempdir()?;
        fs::create_dir_all(dir.path().join("system"))?;
        fs::write(dir.path().join("system/system.ini"), b"[script]\r\n")?;
        fs::write(
            dir.path().join("menu.nss"),
            br#"
chapter main {
    $SYSTEM_menu_enable = true;
    WaitKey();
    $SYSTEM_menu_enable = false;
}
"#,
        )?;
        fs::write(
            dir.path().join("main.nss"),
            br#"
chapter main {
    $SYSTEM_script_menu = "menu.nss";
    $SYSTEM_menu_lock = true;
    WaitKey();
    $SYSTEM_menu_lock = false;
    WaitKey();
    // Mirrors `function_select.nss` / `function_karte.nss`: pin true during choice, then false.
    $SYSTEM_show_cursor = true;
    WaitKey();
    $SYSTEM_show_cursor = false;
    WaitKey();
}
"#,
        )?;
        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
        let mut win = CursorWindow::default();
        let mut session = PlayerSession::new(
            &ctx,
            Arc::clone(&vfs),
            save_dir.path().to_path_buf(),
            false,
            &mut win,
        )?;
        // Title / menu-locked screen disables auto-hide.
        assert_eq!(session.step_frame(0, &[], &mut win)?, FrameStatus::Present);
        assert_eq!(win.auto_hide.last().copied(), Some(false));

        // Unlocked gameplay allows 5s auto-hide.
        assert_eq!(
            session.step_frame(
                16,
                &[InputEvent::KeyPressed(
                    chaos_interpreter::window::WindowKey::Other
                )],
                &mut win,
            )?,
            FrameStatus::Present
        );
        assert_eq!(win.auto_hide.last().copied(), Some(true));

        // Choice enters (`$SYSTEM_show_cursor = true`) -> pins cursor, disables auto-hide.
        assert_eq!(
            session.step_frame(
                32,
                &[InputEvent::KeyPressed(
                    chaos_interpreter::window::WindowKey::Other
                )],
                &mut win,
            )?,
            FrameStatus::Present
        );
        assert_eq!(win.pinned, vec![true]);
        assert_eq!(win.auto_hide.last().copied(), Some(false));

        // Choice ends (`$SYSTEM_show_cursor = false`) -> releases pin, allows auto-hide.
        assert_eq!(
            session.step_frame(
                48,
                &[InputEvent::KeyPressed(
                    chaos_interpreter::window::WindowKey::Other
                )],
                &mut win,
            )?,
            FrameStatus::Present
        );
        assert_eq!(win.pinned, vec![true, false]);
        assert_eq!(win.auto_hide.last().copied(), Some(true));

        // Right-click opens menu overlay -> disables auto-hide so cursor is guaranteed visible.
        assert_eq!(
            session.step_frame(64, &[InputEvent::RightClick], &mut win)?,
            FrameStatus::Present
        );
        assert!(session.vm().is_overlay_active());
        assert_eq!(win.auto_hide.last().copied(), Some(false));

        // Closing menu overlay returns to unlocked gameplay -> re-enables auto-hide.
        assert_eq!(
            session.step_frame(
                80,
                &[InputEvent::KeyPressed(
                    chaos_interpreter::window::WindowKey::Other
                )],
                &mut win,
            )?,
            FrameStatus::Present
        );
        assert!(!session.vm().is_overlay_active());
        assert_eq!(win.auto_hide.last().copied(), Some(true));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires a Vulkan 1.1 presentation device"]
    fn player_session_real_window_fullscreen_startup_and_reset_reconcile() -> Result<()> {
        use anyhow::Context;
        use chaos_interpreter::save::{
            CommonSnapshot, GuestBytes, SavedValue, SavedVar, SCHEMA_VERSION,
        };
        use chaos_interpreter::window::{GameWindow, InputEvent};

        struct ResetDriverHint;
        impl Drop for ResetDriverHint {
            fn drop(&mut self) {
                unsafe {
                    sdl3::sys::hints::SDL_ResetHint(sdl3::sys::hints::SDL_HINT_VIDEO_DRIVER);
                }
            }
        }
        fn env_nonempty(name: &str) -> bool {
            std::env::var_os(name).is_some_and(|value| !value.is_empty())
        }
        fn open_test_window(title: &str) -> Result<GameWindow> {
            if env_nonempty("SDL_VIDEODRIVER") || env_nonempty("SDL_VIDEO_DRIVER") {
                return GameWindow::new(title);
            }
            let offscreen = {
                let _reset = ResetDriverHint;
                unsafe {
                    sdl3::sys::hints::SDL_SetHintWithPriority(
                        sdl3::sys::hints::SDL_HINT_VIDEO_DRIVER,
                        c"offscreen".as_ptr(),
                        sdl3::sys::hints::SDL_HINT_OVERRIDE,
                    );
                }
                GameWindow::new(title)
            };
            match offscreen {
                Ok(window) => Ok(window),
                Err(err) if env_nonempty("DISPLAY") || env_nonempty("WAYLAND_DISPLAY") => {
                    GameWindow::new(title)
                        .with_context(|| format!("offscreen also failed: {err:#}"))
                }
                Err(err) => Err(err),
            }
        }

        let dir = tempdir()?;
        fs::write(
            dir.path().join("boot.nss"),
            br#"
chapter main {
    if (#did_reset == 0) {
        $SYSTEM_show_cursor = true;
        $SYSTEM_show_cursor = false;
        WaitKey();
        #did_reset = 1;
        $SYSTEM_video_aspect_fixed = 3;
        Reset();
    }
    WaitKey();
}
"#,
        )?;
        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;

        for aspect_mode in [0, 2] {
            let save_dir = tempdir()?;
            let store = DiskSaveStore::new(save_dir.path().to_path_buf());
            let seeded = CommonSnapshot {
                schema_version: SCHEMA_VERSION,
                common: vec![
                    SavedVar {
                        name: GuestBytes(b"#SYSTEM_window_full".to_vec()),
                        value: SavedValue::Number(1.0),
                    },
                    SavedVar {
                        name: GuestBytes(b"#SYSTEM_video_aspect_fixed".to_vec()),
                        value: SavedValue::Number(f64::from(aspect_mode)),
                    },
                ],
                read_text: Vec::new(),
            };
            store.write_common(&seeded.to_json_bytes()?)?;

            let mut window = open_test_window("startup fullscreen test")?;
            let mut session = PlayerSession::new(
                &ctx,
                Arc::clone(&vfs),
                save_dir.path().to_path_buf(),
                false,
                &mut window,
            )?;
            assert!(session.vm().system().window_full);
            assert_eq!(session.vm().system().video_aspect_fixed, aspect_mode);

            // Frame 1: polling the real GameWindow after startup SetFullscreen(true) must NOT
            // emit a spurious FullscreenChanged event or race with PlayerSession::build, and
            // `$SYSTEM_show_cursor = true; $SYSTEM_show_cursor = false;` must NOT hide the cursor.
            let polled = window.poll_input()?;
            assert!(
                !polled
                    .events
                    .iter()
                    .any(|e| matches!(e, InputEvent::FullscreenChanged(_))),
                "startup fullscreen (aspect={aspect_mode}) emitted spurious FullscreenChanged: {:?}",
                polled.events
            );
            assert_eq!(
                session.step_frame(16, &polled.events, &mut window)?,
                FrameStatus::Present
            );
            assert!(
                unsafe { sdl3::sys::mouse::SDL_CursorVisible() },
                "cursor must stay visible immediately after $SYSTEM_show_cursor = false"
            );
            window.present(&vec![0u8; chaos_interpreter::render::FRAME_BYTES])?;

            // Toggle fullscreen off via shortcut without saving common.json, then trigger Reset():
            // Reset() persists `#SYSTEM_window_full = 0` and reconciles scenario `$SYSTEM_video_aspect_fixed = 3`
            // back to the common `aspect_mode` cleanly on the real GameWindow.
            assert_eq!(
                session.step_frame(
                    32,
                    &[
                        InputEvent::ToggleFullscreen,
                        InputEvent::KeyPressed(chaos_interpreter::window::WindowKey::Other),
                    ],
                    &mut window,
                )?,
                FrameStatus::Reset
            );
            assert!(!session.vm().system().window_full);
            assert_eq!(session.vm().system().video_aspect_fixed, aspect_mode);
            assert!(unsafe { sdl3::sys::mouse::SDL_CursorVisible() });
            let after_reset = window.poll_input()?;
            assert!(
                !after_reset
                    .events
                    .iter()
                    .any(|e| matches!(e, InputEvent::FullscreenChanged(_))),
                "post-Reset poll emitted spurious FullscreenChanged: {:?}",
                after_reset.events
            );
        }
        Ok(())
    }
}
