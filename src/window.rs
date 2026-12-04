//! Linux presentation and input for the native 800 × 600 game canvas.

mod adapter;

use crate::render::{
    instance::{VulkanInstance, API},
    FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH,
};
use adapter::Surface;
use anyhow::{ensure, Context, Result};
use ash::vk::{self, Handle};
use sdl3::{
    event::{Event, WindowEvent},
    keyboard::{Keycode, Mod, Scancode},
    mouse::MouseButton,
    properties::Properties,
    render::WindowCanvas,
    sys::{blendmode, pixels, properties, render, surface},
    video::{Window, WindowContext},
    EventPump,
};
use std::{
    collections::VecDeque,
    ffi::{CStr, CString},
    ptr::{self, NonNull},
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKey {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Tab,
    Confirm,
    Auto,
    TextErase,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Native pixel position, or None outside the game canvas.
    PointerMoved(Option<(i32, i32)>),
    /// Primary button press. A press in a letterbox bar has no native position.
    PointerPressed(Option<(i32, i32)>),
    /// Primary button release.
    PointerReleased(Option<(i32, i32)>),
    /// Vertical mouse wheel delta (`> 0` = scroll up, `< 0` = scroll down).
    MouseWheel(i32),
    /// Right mouse button press (native `0x459DB0`: cancel skip / close backlog / menu / `$SYSTEM_r_button_down`).
    RightClick,
    KeyPressed(WindowKey),
    /// Hold/release fast-skip (Ctrl).
    SkipHold(bool),
    /// Toggle fullscreen mode (`F`, native `RES 132` `0x8010`, or `Alt+Enter`).
    ToggleFullscreen,
    /// External window-manager fullscreen state change (`EnterFullscreen` / `LeaveFullscreen`).
    FullscreenChanged(bool),
    /// Window close request (`WM_CLOSE` / `Escape`, native `0x459A00` / `0x459000`).
    CloseRequested,
    /// Immediate process quit (`SDL_EVENT_QUIT`).
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PresentationConfig {
    logical_presentation: render::SDL_RendererLogicalPresentation,
    scale_mode: surface::SDL_ScaleMode,
}

fn normalize_video_aspect_mode(mode: i32) -> i32 {
    if matches!(mode, 1..=3) {
        mode
    } else {
        0
    }
}

/// Compute effective SDL3 logical presentation and texture scale mode from `(fullscreen, mode)`.
///
/// Matches native `ChäoS; HEAd.exe` (`0x468CB6`, `0x468D26`, `0x472460`, `0x4727A0`, `0x472B00`,
/// `0x472F70`):
/// - Windowed mode ignores `#SYSTEM_video_aspect_fixed`; resized desktop windows always keep
///   4:3 letterboxing with smooth linear scaling (pixel-exact at native 800 × 600).
/// - Fullscreen mode applies `#SYSTEM_video_aspect_fixed`:
///   - `0` ("По размеру экрана"): stretched across the fullscreen output with linear filtering.
///   - `1` ("Аппаратная интерполяция", D3D9 HAL `D3DTEXF_LINEAR`): 4:3 letterbox + linear.
///   - `2` ("По соседним пикселям", nearest-neighbor): 4:3 letterbox + nearest.
///   - `3` ("Билинейная интерполяция", MMX 4-tap bilinear): 4:3 letterbox + linear.
fn presentation_config(fullscreen: bool, video_aspect_mode: i32) -> PresentationConfig {
    if !fullscreen {
        return PresentationConfig {
            logical_presentation: render::SDL_LOGICAL_PRESENTATION_LETTERBOX,
            scale_mode: surface::SDL_SCALEMODE_LINEAR,
        };
    }
    match normalize_video_aspect_mode(video_aspect_mode) {
        0 => PresentationConfig {
            logical_presentation: render::SDL_LOGICAL_PRESENTATION_STRETCH,
            scale_mode: surface::SDL_SCALEMODE_LINEAR,
        },
        2 => PresentationConfig {
            logical_presentation: render::SDL_LOGICAL_PRESENTATION_LETTERBOX,
            scale_mode: surface::SDL_SCALEMODE_NEAREST,
        },
        1 | 3 => PresentationConfig {
            logical_presentation: render::SDL_LOGICAL_PRESENTATION_LETTERBOX,
            scale_mode: surface::SDL_SCALEMODE_LINEAR,
        },
        _ => unreachable!(),
    }
}

/// Map physical scancode to its corresponding virtual key ONLY when SDL3 produced no ASCII/named
/// `Keycode` (e.g., Cyrillic/Japanese/non-Latin layouts where `SDL_Keycode` is a non-ASCII Unicode
/// codepoint). On Latin layouts (QWERTY/AZERTY/DVORAK/QWERTZ) `keycode` is always `Some(...)` and
/// takes precedence. Matches native Windows `FVIRTKEY` (`RES 132`) layout-independent shortcuts.
fn fallback_keycode_from_scancode(scancode: Option<Scancode>) -> Option<Keycode> {
    match scancode? {
        Scancode::F => Some(Keycode::F),
        Scancode::A => Some(Keycode::A),
        Scancode::H => Some(Keycode::H),
        Scancode::Space => Some(Keycode::Space),
        Scancode::Return => Some(Keycode::Return),
        Scancode::KpEnter => Some(Keycode::KpEnter),
        Scancode::Escape => Some(Keycode::Escape),
        Scancode::Up => Some(Keycode::Up),
        Scancode::Down => Some(Keycode::Down),
        Scancode::Left => Some(Keycode::Left),
        Scancode::Right => Some(Keycode::Right),
        Scancode::PageUp => Some(Keycode::PageUp),
        Scancode::PageDown => Some(Keycode::PageDown),
        Scancode::Home => Some(Keycode::Home),
        Scancode::End => Some(Keycode::End),
        Scancode::Tab => Some(Keycode::Tab),
        Scancode::LCtrl => Some(Keycode::LCtrl),
        Scancode::RCtrl => Some(Keycode::RCtrl),
        Scancode::LAlt => Some(Keycode::LAlt),
        Scancode::RAlt => Some(Keycode::RAlt),
        Scancode::LShift => Some(Keycode::LShift),
        Scancode::RShift => Some(Keycode::RShift),
        Scancode::LGui => Some(Keycode::LGui),
        Scancode::RGui => Some(Keycode::RGui),
        _ => None,
    }
}

fn classify_key_down(
    keycode: Option<Keycode>,
    scancode: Option<Scancode>,
    keymod: Mod,
) -> Option<InputEvent> {
    const ALT: Mod = Mod::LALTMOD.union(Mod::RALTMOD);
    const CTRL: Mod = Mod::LCTRLMOD.union(Mod::RCTRLMOD);
    const SHIFT: Mod = Mod::LSHIFTMOD.union(Mod::RSHIFTMOD);
    const GUI: Mod = Mod::LGUIMOD.union(Mod::RGUIMOD);
    let mods = keymod & (ALT | CTRL | SHIFT | GUI);
    let effective_key = keycode.or_else(|| fallback_keycode_from_scancode(scancode));

    match effective_key {
        Some(Keycode::Escape) if !mods.intersects(ALT | GUI) => Some(InputEvent::CloseRequested),
        Some(Keycode::LCtrl | Keycode::RCtrl) if !mods.intersects(ALT | GUI) => {
            Some(InputEvent::SkipHold(true))
        }
        // Ignore standalone modifier/lock presses so holding `Alt` for `Alt+Enter` (or `AltGr`)
        // does not fall through to `WindowKey::Other` and advance dialogue or wake `WaitKey`.
        Some(
            Keycode::LAlt
            | Keycode::RAlt
            | Keycode::Mode
            | Keycode::LShift
            | Keycode::RShift
            | Keycode::LGui
            | Keycode::RGui
            | Keycode::CapsLock
            | Keycode::NumLockClear
            | Keycode::ScrollLock,
        ) => None,
        // Standard `Alt+Enter` fullscreen toggle (must precede `WindowKey::Confirm`).
        Some(Keycode::Return | Keycode::KpEnter)
            if mods.intersects(ALT) && !mods.intersects(CTRL | SHIFT | GUI) =>
        {
            Some(InputEvent::ToggleFullscreen)
        }
        // Native `ChäoS; HEAd.exe` `RES 132` accelerator (`VK_F`, no modifiers -> `WM_COMMAND 0x8010`).
        Some(Keycode::F) if mods.is_empty() => Some(InputEvent::ToggleFullscreen),
        // Ignore OS/window-manager Alt/Super chords (`Alt+Tab`, `Alt+F4`, `Super+*`).
        _ if mods.intersects(ALT | GUI) => None,
        other => Some(InputEvent::KeyPressed(match other {
            Some(Keycode::Up) => WindowKey::Up,
            Some(Keycode::Down) => WindowKey::Down,
            Some(Keycode::Left) => WindowKey::Left,
            Some(Keycode::Right) => WindowKey::Right,
            Some(Keycode::PageUp) => WindowKey::PageUp,
            Some(Keycode::PageDown) => WindowKey::PageDown,
            Some(Keycode::Home) => WindowKey::Home,
            Some(Keycode::End) => WindowKey::End,
            Some(Keycode::Tab) => WindowKey::Tab,
            Some(Keycode::Return | Keycode::KpEnter) => WindowKey::Confirm,
            Some(Keycode::A) => WindowKey::Auto,
            Some(Keycode::H | Keycode::Space) => WindowKey::TextErase,
            _ => WindowKey::Other,
        })),
    }
}

pub struct WindowInput {
    /// Monotonic wall time since the window opened.
    pub elapsed: Duration,
    pub events: Vec<InputEvent>,
}

struct FrameTexture(NonNull<render::SDL_Texture>);

impl FrameTexture {
    fn as_ptr(&self) -> *mut render::SDL_Texture {
        self.0.as_ptr()
    }
}

impl Drop for FrameTexture {
    fn drop(&mut self) {
        unsafe { render::SDL_DestroyTexture(self.0.as_ptr()) }
    }
}

/// Grace period for an asynchronous window manager (X11/Wayland) to confirm a programmatic
/// `SDL_SetWindowFullscreen` request before reconciling against `SDL_GetWindowFlags`.
const PENDING_FULLSCREEN_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Default)]
struct FullscreenTracker {
    active: bool,
    pending: VecDeque<(bool, Instant)>,
}

impl FullscreenTracker {
    fn active(&self) -> bool {
        self.active
    }

    fn record_request(&mut self, target: bool, now: Instant) {
        if self.active != target {
            self.active = target;
            self.pending.push_back((target, now));
        }
    }

    /// Process a compositor `EnterFullscreen` (`true`) or `LeaveFullscreen` (`false`) event.
    ///
    /// - If it matches an in-flight programmatic request, acknowledge that request (and any
    ///   earlier skipped requests) without bouncing `active` or presentation while newer requests
    ///   remain pending.
    /// - Otherwise (external WM toggle or explicit compositor reversal), apply the new state via
    ///   `apply` before committing `active`, returning `Some(entered)` on state change.
    fn on_wm_event(
        &mut self,
        entered: bool,
        apply: impl FnOnce(bool) -> Result<()>,
    ) -> Result<Option<bool>> {
        if let Some(idx) = self
            .pending
            .iter()
            .position(|&(target, _)| target == entered)
        {
            self.pending.drain(..=idx);
            return Ok(None);
        }
        if self.active == entered {
            self.pending.clear();
            return Ok(None);
        }
        apply(entered)?;
        self.pending.clear();
        self.active = entered;
        Ok(Some(entered))
    }

    /// Prune expired programmatic requests; when all pending requests have expired without
    /// compositor acknowledgement and the actual SDL window flag disagrees with `active`
    /// (e.g. compositor denied fullscreen), reconcile `active` and presentation to `actual`.
    fn reconcile_timeouts(
        &mut self,
        now: Instant,
        actual_window_fullscreen: bool,
        apply: impl FnOnce(bool) -> Result<()>,
    ) -> Result<Option<bool>> {
        if self.pending.is_empty() {
            return Ok(None);
        }
        let expired = self
            .pending
            .iter()
            .take_while(|&&(_, ts)| now.saturating_duration_since(ts) >= PENDING_FULLSCREEN_TIMEOUT)
            .count();
        if expired == 0 {
            return Ok(None);
        }
        if expired < self.pending.len() {
            self.pending.drain(..expired);
            return Ok(None);
        }
        if actual_window_fullscreen != self.active {
            apply(actual_window_fullscreen)?;
            self.pending.clear();
            self.active = actual_window_fullscreen;
            return Ok(Some(actual_window_fullscreen));
        }
        self.pending.clear();
        Ok(None)
    }
}

/// Native idle mouse-cursor auto-hide timeout (`ChäoS; HEAd.exe` `0x455E3C`: `0x1388` = 5,000 ms).
const CURSOR_IDLE_HIDE_TIMEOUT: Duration = Duration::from_millis(5_000);

/// Tracks native cursor visibility (`0x455D90..0x455F60`, `0x465F1A`, `0x466D80`, `0x468BEE`).
///
/// The cursor starts visible (`0x455DE7`). `$SYSTEM_show_cursor` (`pinned`) suppresses idle
/// auto-hide and immediately shows a hidden cursor when set `true`, while setting it `false`
/// never hides the cursor immediately — it only permits auto-hiding after 5 seconds of pointer
/// inactivity during normal unlocked gameplay (`auto_hide_allowed`).
#[derive(Debug)]
struct CursorVisibilityTracker {
    visible: bool,
    pinned: bool,
    auto_hide_allowed: bool,
    last_activity: Instant,
    last_motion_pos: Option<(i32, i32)>,
}

impl CursorVisibilityTracker {
    fn new(now: Instant) -> Self {
        Self {
            visible: true,
            pinned: false,
            auto_hide_allowed: false,
            last_activity: now,
            last_motion_pos: None,
        }
    }

    fn visible(&self) -> bool {
        self.visible
    }

    fn can_auto_hide(&self) -> bool {
        self.auto_hide_allowed && !self.pinned
    }

    fn ensure_visible(&mut self, apply: impl FnOnce(bool) -> Result<()>) -> Result<()> {
        if !self.visible {
            apply(true)?;
            self.visible = true;
        }
        Ok(())
    }

    fn set_pinned(
        &mut self,
        pinned: bool,
        now: Instant,
        apply: impl FnOnce(bool) -> Result<()>,
    ) -> Result<()> {
        if pinned {
            self.ensure_visible(apply)?;
            self.last_activity = now;
        } else if self.pinned {
            self.last_activity = now;
        }
        self.pinned = pinned;
        Ok(())
    }

    fn set_auto_hide_allowed(
        &mut self,
        allowed: bool,
        now: Instant,
        apply: impl FnOnce(bool) -> Result<()>,
    ) -> Result<()> {
        if !allowed {
            self.ensure_visible(apply)?;
        } else if !self.auto_hide_allowed {
            self.last_activity = now;
        }
        self.auto_hide_allowed = allowed;
        Ok(())
    }

    fn on_pointer_motion(
        &mut self,
        pos: (i32, i32),
        now: Instant,
        apply: impl FnOnce(bool) -> Result<()>,
    ) -> Result<()> {
        if self.last_motion_pos == Some(pos) {
            return Ok(());
        }
        self.ensure_visible(apply)?;
        self.last_motion_pos = Some(pos);
        self.last_activity = now;
        Ok(())
    }

    fn on_pointer_activity(
        &mut self,
        now: Instant,
        apply: impl FnOnce(bool) -> Result<()>,
    ) -> Result<()> {
        self.ensure_visible(apply)?;
        self.last_activity = now;
        Ok(())
    }

    fn tick(&mut self, now: Instant, apply: impl FnOnce(bool) -> Result<()>) -> Result<()> {
        if self.visible
            && self.can_auto_hide()
            && now.saturating_duration_since(self.last_activity) >= CURSOR_IDLE_HIDE_TIMEOUT
        {
            apply(false)?;
            self.visible = false;
        }
        Ok(())
    }
}

fn apply_sdl_cursor_visible(visible: bool) -> Result<()> {
    unsafe {
        checked(if visible {
            sdl3::sys::mouse::SDL_ShowCursor()
        } else {
            sdl3::sys::mouse::SDL_HideCursor()
        })
    }
}

pub struct GameWindow {
    // Drop the texture and swapchain before the surface and instance.
    // The SDL window keeps its Vulkan
    // loader available until instance destruction, including on setup failure.
    frame: FrameTexture,
    canvas: WindowCanvas,
    _surface: Surface,
    _instance: VulkanInstance,
    _window: Arc<WindowContext>,
    events: EventPump,
    device_name: String,
    started: Instant,
    fullscreen: FullscreenTracker,
    cursor: CursorVisibilityTracker,
    video_aspect_mode: i32,
}

impl Drop for GameWindow {
    fn drop(&mut self) {
        // Restore SDL cursor visibility on shutdown (matching native `0x455F46`) while the SDL
        // video subsystem and window are still alive (Drop runs before field drops).
        if !self.cursor.visible() {
            unsafe {
                let _ = sdl3::sys::mouse::SDL_ShowCursor();
            }
        }
    }
}

impl GameWindow {
    /// Open a resizable Vulkan 1.1 window on the SDL video thread.
    pub fn new(title: &str) -> Result<Self> {
        unsafe {
            // Keep WindowEvent::CloseRequested separate from Event::Quit so guest close
            // confirmation scripts (`sys_close.nss`) can intercept the window close button.
            sdl3::sys::hints::SDL_SetHint(
                sdl3::sys::hints::SDL_HINT_QUIT_ON_LAST_WINDOW_CLOSE,
                c"0".as_ptr(),
            );
        }
        let sdl = sdl3::init().context("initializing SDL")?;
        let events = sdl.event_pump()?;
        let window = sdl
            .video()?
            .window(title, FRAME_WIDTH, FRAME_HEIGHT)
            .resizable()
            .high_pixel_density()
            .vulkan()
            .build()
            .context(
                "creating SDL3 Vulkan window (ensure DISPLAY or WAYLAND_DISPLAY is available and a Vulkan 1.1 driver is installed)",
            )?;
        let extensions = window
            .vulkan_instance_extensions()?
            .into_iter()
            .map(CString::new)
            .collect::<Result<Vec<_>, _>>()?;
        let window_context = window.context();
        let get_proc = window
            .subsystem()
            .vulkan_get_proc_address_function()
            .context("SDL Vulkan loader has no vkGetInstanceProcAddr")?;
        let functions = ash::StaticFn {
            get_instance_proc_addr: get_proc,
        };
        let entry = unsafe { ash::Entry::from_static_fn(functions) };
        let instance = VulkanInstance::new(entry, &extensions)?;
        let surface = Surface::new(&window, &instance)?;
        let canvas =
            create_canvas(window, &instance, &surface).context("creating the Vulkan renderer")?;
        let device_name = device_name(&canvas, &instance)?;

        let frame = unsafe {
            let frame = FrameTexture(
                NonNull::new(render::SDL_CreateTexture(
                    canvas.raw(),
                    pixels::SDL_PIXELFORMAT_BGRA32,
                    render::SDL_TEXTUREACCESS_STREAMING,
                    FRAME_WIDTH as i32,
                    FRAME_HEIGHT as i32,
                ))
                .ok_or_else(sdl3::get_error)?,
            );
            checked(render::SDL_SetTextureBlendMode(
                frame.as_ptr(),
                blendmode::SDL_BLENDMODE_NONE,
            ))?;
            checked(render::SDL_SetRenderDrawColor(canvas.raw(), 0, 0, 0, 255))?;
            frame
        };
        let started = Instant::now();
        let mut game_window = Self {
            frame,
            canvas,
            _surface: surface,
            _instance: instance,
            _window: window_context,
            events,
            device_name,
            started,
            fullscreen: FullscreenTracker::default(),
            cursor: CursorVisibilityTracker::new(started),
            video_aspect_mode: 0,
        };
        apply_sdl_cursor_visible(true)?;
        game_window.apply_presentation()?;
        Ok(game_window)
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool) -> Result<()> {
        let now = Instant::now();
        let prev_active = self.fullscreen.active();
        unsafe {
            checked(sdl3::sys::video::SDL_SetWindowFullscreen(
                self.canvas.window().raw(),
                fullscreen,
            ))?;
        }
        if let Err(err) = self.apply_presentation_for(fullscreen, self.video_aspect_mode) {
            unsafe {
                let _ = sdl3::sys::video::SDL_SetWindowFullscreen(
                    self.canvas.window().raw(),
                    prev_active,
                );
            }
            return Err(err);
        }
        self.fullscreen.record_request(fullscreen, now);
        Ok(())
    }

    /// Apply guest `$SYSTEM_show_cursor` (`0x468BEE` / `0x455E3C`): `true` pins the cursor visible
    /// and immediately wakes an auto-hidden cursor; `false` releases the pin without hiding the
    /// cursor immediately (allowing 5-second idle auto-hide during unlocked gameplay).
    pub fn set_cursor_visible(&mut self, pinned: bool) -> Result<()> {
        self.cursor
            .set_pinned(pinned, Instant::now(), apply_sdl_cursor_visible)
    }

    /// Update whether native 5-second idle mouse-cursor auto-hide (`0x466D80` && `!show_cursor`) is
    /// permitted for the current VM state. Entering an overlay/menu/lock immediately shows an
    /// auto-hidden cursor; leaving resets the 5-second idle timer.
    pub fn set_cursor_auto_hide_allowed(&mut self, allowed: bool) -> Result<()> {
        self.cursor
            .set_auto_hide_allowed(allowed, Instant::now(), apply_sdl_cursor_visible)
    }

    pub fn set_video_aspect_mode(&mut self, mode: i32) -> Result<()> {
        let normalized = normalize_video_aspect_mode(mode);
        self.apply_presentation_for(self.fullscreen.active(), normalized)?;
        self.video_aspect_mode = normalized;
        Ok(())
    }

    fn apply_presentation(&mut self) -> Result<()> {
        self.apply_presentation_for(self.fullscreen.active(), self.video_aspect_mode)
    }

    fn apply_presentation_for(&mut self, fullscreen: bool, video_aspect_mode: i32) -> Result<()> {
        let prev = presentation_config(self.fullscreen.active(), self.video_aspect_mode);
        let next = presentation_config(fullscreen, video_aspect_mode);
        apply_presentation_config(&mut self.canvas, &self.frame, prev, next)
    }

    fn on_window_fullscreen_event(&mut self, entered: bool) -> Result<Option<InputEvent>> {
        let prev = presentation_config(self.fullscreen.active(), self.video_aspect_mode);
        let aspect = self.video_aspect_mode;
        let canvas = &mut self.canvas;
        let frame = &self.frame;
        Ok(self
            .fullscreen
            .on_wm_event(entered, |next_full| {
                apply_presentation_config(
                    canvas,
                    frame,
                    prev,
                    presentation_config(next_full, aspect),
                )
            })?
            .map(InputEvent::FullscreenChanged))
    }

    fn window_fullscreen_flag(&self) -> bool {
        unsafe {
            (sdl3::sys::video::SDL_GetWindowFlags(self.canvas.window().raw())
                & sdl3::sys::video::SDL_WINDOW_FULLSCREEN)
                .0
                != 0
        }
    }

    fn reconcile_expired_fullscreen(
        &mut self,
        now: Instant,
        actual_window_fullscreen: bool,
    ) -> Result<Option<InputEvent>> {
        let prev = presentation_config(self.fullscreen.active(), self.video_aspect_mode);
        let aspect = self.video_aspect_mode;
        let canvas = &mut self.canvas;
        let frame = &self.frame;
        Ok(self
            .fullscreen
            .reconcile_timeouts(now, actual_window_fullscreen, |next_full| {
                apply_presentation_config(
                    canvas,
                    frame,
                    prev,
                    presentation_config(next_full, aspect),
                )
            })?
            .map(InputEvent::FullscreenChanged))
    }

    #[cfg(test)]
    fn logical_presentation(&self) -> Result<render::SDL_RendererLogicalPresentation> {
        let (mut w, mut h) = (0, 0);
        let mut mode = render::SDL_LOGICAL_PRESENTATION_DISABLED;
        unsafe {
            checked(render::SDL_GetRenderLogicalPresentation(
                self.canvas.raw(),
                &mut w,
                &mut h,
                &mut mode,
            ))?;
        }
        Ok(mode)
    }

    #[cfg(test)]
    fn texture_scale_mode(&self) -> Result<surface::SDL_ScaleMode> {
        let mut mode = surface::SDL_SCALEMODE_INVALID;
        unsafe {
            checked(render::SDL_GetTextureScaleMode(
                self.frame.as_ptr(),
                &mut mode,
            ))?;
        }
        Ok(mode)
    }

    /// Present one tightly packed, top-down 800 × 600 BGRA frame.
    pub fn present(&mut self, bgra: &[u8]) -> Result<()> {
        ensure!(
            bgra.len() == FRAME_BYTES,
            "expected an 800 × 600 BGRA frame, got {} bytes",
            bgra.len()
        );
        unsafe {
            checked(render::SDL_UpdateTexture(
                self.frame.as_ptr(),
                ptr::null(),
                bgra.as_ptr().cast(),
                (FRAME_WIDTH * 4) as i32,
            ))?;
            checked(render::SDL_RenderClear(self.canvas.raw()))?;
            checked(render::SDL_RenderTexture(
                self.canvas.raw(),
                self.frame.as_ptr(),
                ptr::null(),
                ptr::null(),
            ))?;
        }
        checked(self.canvas.present())
    }

    pub fn poll_input(&mut self) -> Result<WindowInput> {
        let id = self.canvas.window().id();
        let now = Instant::now();
        let mut events = Vec::new();
        while let Some(event) = self.events.poll_event() {
            let input = match event {
                Event::Quit { .. } => InputEvent::Quit,
                Event::Window {
                    window_id,
                    win_event: WindowEvent::CloseRequested,
                    ..
                } if window_id == id => InputEvent::CloseRequested,
                Event::Window {
                    window_id,
                    win_event: WindowEvent::EnterFullscreen,
                    ..
                } if window_id == id => match self.on_window_fullscreen_event(true)? {
                    Some(ev) => ev,
                    None => continue,
                },
                Event::Window {
                    window_id,
                    win_event: WindowEvent::LeaveFullscreen,
                    ..
                } if window_id == id => match self.on_window_fullscreen_event(false)? {
                    Some(ev) => ev,
                    None => continue,
                },
                Event::Window {
                    window_id,
                    win_event: WindowEvent::MouseLeave,
                    ..
                } if window_id == id => InputEvent::PointerMoved(None),
                Event::Window {
                    window_id,
                    win_event: WindowEvent::FocusLost,
                    ..
                } if window_id == id => {
                    self.cursor
                        .on_pointer_activity(now, apply_sdl_cursor_visible)?;
                    events.push(InputEvent::PointerReleased(None));
                    events.push(InputEvent::PointerMoved(None));
                    InputEvent::SkipHold(false)
                }
                Event::MouseMotion {
                    window_id, x, y, ..
                } if window_id == id => {
                    self.cursor.on_pointer_motion(
                        (x.round() as i32, y.round() as i32),
                        now,
                        apply_sdl_cursor_visible,
                    )?;
                    InputEvent::PointerMoved(self.native_point(x, y)?)
                }
                Event::MouseButtonDown {
                    window_id,
                    mouse_btn: MouseButton::Left,
                    x,
                    y,
                    ..
                } if window_id == id => {
                    self.cursor
                        .on_pointer_activity(now, apply_sdl_cursor_visible)?;
                    InputEvent::PointerPressed(self.native_point(x, y)?)
                }
                Event::MouseButtonUp {
                    window_id,
                    mouse_btn: MouseButton::Left,
                    x,
                    y,
                    ..
                } if window_id == id => InputEvent::PointerReleased(self.native_point(x, y)?),
                Event::MouseButtonDown {
                    window_id,
                    mouse_btn: MouseButton::Right,
                    ..
                } if window_id == id => {
                    self.cursor
                        .on_pointer_activity(now, apply_sdl_cursor_visible)?;
                    InputEvent::RightClick
                }
                Event::MouseWheel { window_id, y, .. } if window_id == id && y != 0.0 => {
                    self.cursor
                        .on_pointer_activity(now, apply_sdl_cursor_visible)?;
                    InputEvent::MouseWheel(if y > 0.0 { 1 } else { -1 })
                }
                Event::KeyUp {
                    window_id,
                    keycode: Some(Keycode::LCtrl | Keycode::RCtrl),
                    ..
                } if window_id == id => InputEvent::SkipHold(false),
                Event::KeyDown {
                    window_id,
                    keycode,
                    scancode,
                    keymod,
                    repeat: false,
                    ..
                } if window_id == id => match classify_key_down(keycode, scancode, keymod) {
                    Some(ev) => ev,
                    None => continue,
                },
                _ => continue,
            };
            events.push(input);
        }
        let now = Instant::now();
        self.cursor.tick(now, apply_sdl_cursor_visible)?;
        let actual_fullscreen = self.window_fullscreen_flag();
        if let Some(ev) = self.reconcile_expired_fullscreen(now, actual_fullscreen)? {
            events.push(ev);
        }
        Ok(WindowInput {
            elapsed: self.started.elapsed(),
            events,
        })
    }

    /// Move the system pointer to a native game pixel after keyboard focus changes.
    pub fn warp_pointer(&mut self, point: (i32, i32)) -> Result<()> {
        let (x, y) = self.window_point(point)?;
        unsafe {
            sdl3::sys::mouse::SDL_WarpMouseInWindow(self.canvas.window().raw(), x, y);
        }
        self.cursor
            .on_pointer_activity(Instant::now(), apply_sdl_cursor_visible)?;
        self.cursor.last_motion_pos = Some((x.round() as i32, y.round() as i32));
        Ok(())
    }

    fn window_point(&self, point: (i32, i32)) -> Result<(f32, f32)> {
        ensure!(
            (0..FRAME_WIDTH as i32).contains(&point.0)
                && (0..FRAME_HEIGHT as i32).contains(&point.1),
            "pointer target outside the game canvas"
        );
        let (mut x, mut y) = (0.0, 0.0);
        unsafe {
            checked(render::SDL_RenderCoordinatesToWindow(
                self.canvas.raw(),
                point.0 as f32 + 0.5,
                point.1 as f32 + 0.5,
                &mut x,
                &mut y,
            ))?;
        }
        Ok((x, y))
    }

    fn native_point(&self, x: f32, y: f32) -> Result<Option<(i32, i32)>> {
        let (mut native_x, mut native_y) = (0.0, 0.0);
        // SDL applies the current output pixel density and the same letterbox
        // transform used by SDL_RenderTexture, including after a window resize.
        unsafe {
            checked(render::SDL_RenderCoordinatesFromWindow(
                self.canvas.raw(),
                x,
                y,
                &mut native_x,
                &mut native_y,
            ))?;
        }
        Ok(((0.0..FRAME_WIDTH as f32).contains(&native_x)
            && (0.0..FRAME_HEIGHT as f32).contains(&native_y))
        .then_some((native_x as i32, native_y as i32)))
    }
}

fn apply_presentation_config(
    canvas: &mut WindowCanvas,
    frame: &FrameTexture,
    prev: PresentationConfig,
    next: PresentationConfig,
) -> Result<()> {
    canvas.set_logical_size(FRAME_WIDTH, FRAME_HEIGHT, next.logical_presentation)?;
    let scale_result = unsafe {
        checked(render::SDL_SetTextureScaleMode(
            frame.as_ptr(),
            next.scale_mode,
        ))
    };
    if let Err(err) = scale_result {
        let _ = canvas.set_logical_size(FRAME_WIDTH, FRAME_HEIGHT, prev.logical_presentation);
        return Err(err);
    }
    Ok(())
}

fn create_canvas(
    window: Window,
    instance: &VulkanInstance,
    surface: &Surface,
) -> Result<WindowCanvas> {
    unsafe {
        let props = properties::SDL_CreateProperties();
        ensure!(props != 0, "{}", sdl3::get_error());
        let _owner = Properties::from_ll(props);
        checked(properties::SDL_SetStringProperty(
            props,
            render::SDL_PROP_RENDERER_CREATE_NAME_STRING,
            c"vulkan".as_ptr(),
        ))?;
        checked(properties::SDL_SetPointerProperty(
            props,
            render::SDL_PROP_RENDERER_CREATE_WINDOW_POINTER,
            window.raw().cast(),
        ))?;
        checked(properties::SDL_SetPointerProperty(
            props,
            render::SDL_PROP_RENDERER_CREATE_VULKAN_INSTANCE_POINTER,
            instance.instance.handle().as_raw() as usize as *mut _,
        ))?;
        checked(properties::SDL_SetNumberProperty(
            props,
            render::SDL_PROP_RENDERER_CREATE_PRESENT_VSYNC_NUMBER,
            1,
        ))?;
        checked(properties::SDL_SetNumberProperty(
            props,
            render::SDL_PROP_RENDERER_CREATE_VULKAN_SURFACE_NUMBER,
            surface.handle.as_raw() as i64,
        ))?;
        let adapters = surface.adapters(instance)?;
        ensure!(
            !adapters.is_empty(),
            "no Vulkan 1.1 device can present to this window; ensure a Vulkan 1.1 GPU driver is installed and active for the current display session"
        );
        let mut last_error = None;
        for adapter in adapters {
            checked(properties::SDL_SetPointerProperty(
                props,
                render::SDL_PROP_RENDERER_CREATE_VULKAN_PHYSICAL_DEVICE_POINTER,
                adapter.device.as_raw() as usize as *mut _,
            ))?;
            checked(properties::SDL_SetNumberProperty(
                props,
                render::SDL_PROP_RENDERER_CREATE_VULKAN_GRAPHICS_QUEUE_FAMILY_INDEX_NUMBER,
                i64::from(adapter.graphics),
            ))?;
            checked(properties::SDL_SetNumberProperty(
                props,
                render::SDL_PROP_RENDERER_CREATE_VULKAN_PRESENT_QUEUE_FAMILY_INDEX_NUMBER,
                i64::from(adapter.present),
            ))?;
            if let Some(renderer) = NonNull::new(render::SDL_CreateRendererWithProperties(props)) {
                return Ok(WindowCanvas::from_window_and_renderer(
                    window,
                    renderer.as_ptr(),
                ));
            }
            last_error = Some(sdl3::get_error());
        }
        Err(last_error.unwrap().into())
    }
}

fn device_name(canvas: &WindowCanvas, instance: &VulkanInstance) -> Result<String> {
    unsafe {
        let props = render::SDL_GetRendererProperties(canvas.raw());
        let actual = properties::SDL_GetPointerProperty(
            props,
            render::SDL_PROP_RENDERER_VULKAN_INSTANCE_POINTER,
            ptr::null_mut(),
        );
        ensure!(
            actual as usize as u64 == instance.instance.handle().as_raw(),
            "renderer did not use the requested Vulkan 1.1 instance"
        );
        let physical = properties::SDL_GetPointerProperty(
            props,
            render::SDL_PROP_RENDERER_VULKAN_PHYSICAL_DEVICE_POINTER,
            ptr::null_mut(),
        );
        ensure!(
            !physical.is_null(),
            "renderer has no Vulkan physical device"
        );
        let device = vk::PhysicalDevice::from_raw(physical as usize as u64);
        let info = instance.instance.get_physical_device_properties(device);
        ensure!(
            info.api_version >= API,
            "Vulkan 1.1 physical device required"
        );
        Ok(CStr::from_ptr(info.device_name.as_ptr())
            .to_string_lossy()
            .into_owned())
    }
}

fn checked(success: bool) -> Result<()> {
    if success {
        Ok(())
    } else {
        Err(sdl3::get_error().into())
    }
}

#[cfg(test)]
// SDL3 init/quit, hints, and EventPump are process-global, so tests using SDL3 serialize here.
pub(crate) static SDL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    struct ResetVideoDriverHint;

    impl Drop for ResetVideoDriverHint {
        fn drop(&mut self) {
            unsafe {
                sdl3::sys::hints::SDL_ResetHint(sdl3::sys::hints::SDL_HINT_VIDEO_DRIVER);
            }
        }
    }

    fn env_nonempty(name: &str) -> bool {
        std::env::var_os(name).is_some_and(|value| !value.is_empty())
    }

    fn open_with_driver(driver: &CStr) -> Result<GameWindow> {
        let _reset = ResetVideoDriverHint;
        unsafe {
            sdl3::sys::hints::SDL_SetHintWithPriority(
                sdl3::sys::hints::SDL_HINT_VIDEO_DRIVER,
                driver.as_ptr(),
                sdl3::sys::hints::SDL_HINT_OVERRIDE,
            );
        }
        GameWindow::new("Chaos Interpreter window test")
    }

    fn open_test_window() -> Result<GameWindow> {
        if env_nonempty("SDL_VIDEODRIVER") || env_nonempty("SDL_VIDEO_DRIVER") {
            return GameWindow::new("Chaos Interpreter window test");
        }
        // Prefer offscreen so headless runs and desktop test suites do not flash a window,
        // falling back to the platform display if offscreen lacks Vulkan surface support.
        match open_with_driver(c"offscreen") {
            Ok(window) => Ok(window),
            Err(err) if env_nonempty("DISPLAY") || env_nonempty("WAYLAND_DISPLAY") => {
                GameWindow::new("Chaos Interpreter window test")
                    .with_context(|| format!("offscreen also failed: {err:#}"))
            }
            Err(err) => Err(err),
        }
    }

    #[test]
    fn presentation_config_scopes_aspect_and_scale_modes_to_fullscreen() {
        for mode in [-1, 0, 1, 2, 3, 4, 99] {
            assert_eq!(
                presentation_config(false, mode),
                PresentationConfig {
                    logical_presentation: render::SDL_LOGICAL_PRESENTATION_LETTERBOX,
                    scale_mode: surface::SDL_SCALEMODE_LINEAR,
                },
                "windowed mode must keep letterbox + linear regardless of aspect mode {mode}"
            );
        }
        assert_eq!(
            presentation_config(true, 0),
            PresentationConfig {
                logical_presentation: render::SDL_LOGICAL_PRESENTATION_STRETCH,
                scale_mode: surface::SDL_SCALEMODE_LINEAR,
            }
        );
        assert_eq!(
            presentation_config(true, 1),
            PresentationConfig {
                logical_presentation: render::SDL_LOGICAL_PRESENTATION_LETTERBOX,
                scale_mode: surface::SDL_SCALEMODE_LINEAR,
            }
        );
        assert_eq!(
            presentation_config(true, 2),
            PresentationConfig {
                logical_presentation: render::SDL_LOGICAL_PRESENTATION_LETTERBOX,
                scale_mode: surface::SDL_SCALEMODE_NEAREST,
            }
        );
        assert_eq!(
            presentation_config(true, 3),
            PresentationConfig {
                logical_presentation: render::SDL_LOGICAL_PRESENTATION_LETTERBOX,
                scale_mode: surface::SDL_SCALEMODE_LINEAR,
            }
        );
        for out_of_range in [-5, 4, 99] {
            assert_eq!(
                presentation_config(true, out_of_range),
                presentation_config(true, 0)
            );
        }
    }

    #[test]
    fn classify_key_down_handles_fullscreen_shortcuts_and_modifiers() {
        // Native `F` accelerator (with or without CapsLock/NumLock) toggles fullscreen.
        assert_eq!(
            classify_key_down(Some(Keycode::F), Some(Scancode::F), Mod::NOMOD),
            Some(InputEvent::ToggleFullscreen)
        );
        assert_eq!(
            classify_key_down(
                Some(Keycode::F),
                Some(Scancode::F),
                Mod::NUMMOD | Mod::CAPSMOD
            ),
            Some(InputEvent::ToggleFullscreen)
        );
        // Non-Latin keyboard layout (e.g., Russian Cyrillic 'а' on physical F key, where SDL3
        // yields `keycode: None, scancode: Some(Scancode::F)`) falls back to physical scancode,
        // matching Windows `FVIRTKEY` (`RES 132`) shortcuts.
        assert_eq!(
            classify_key_down(None, Some(Scancode::F), Mod::NOMOD),
            Some(InputEvent::ToggleFullscreen)
        );
        assert_eq!(
            classify_key_down(None, Some(Scancode::A), Mod::NOMOD),
            Some(InputEvent::KeyPressed(WindowKey::Auto))
        );
        assert_eq!(
            classify_key_down(None, Some(Scancode::H), Mod::NOMOD),
            Some(InputEvent::KeyPressed(WindowKey::TextErase))
        );
        // Latin layouts (e.g., AZERTY where physical Scancode::A emits Keycode::Q) always honor
        // the layout-mapped `keycode` over `scancode`.
        assert_eq!(
            classify_key_down(Some(Keycode::Q), Some(Scancode::A), Mod::NOMOD),
            Some(InputEvent::KeyPressed(WindowKey::Other))
        );
        // Modified `F` does not trigger the plain-F accelerator.
        assert_eq!(
            classify_key_down(Some(Keycode::F), Some(Scancode::F), Mod::LCTRLMOD),
            Some(InputEvent::KeyPressed(WindowKey::Other))
        );
        assert_eq!(
            classify_key_down(Some(Keycode::F), Some(Scancode::F), Mod::LSHIFTMOD),
            Some(InputEvent::KeyPressed(WindowKey::Other))
        );
        assert_eq!(
            classify_key_down(Some(Keycode::F), Some(Scancode::F), Mod::LALTMOD),
            None
        );

        // `Alt+Return` and `Alt+KpEnter` toggle fullscreen instead of confirming.
        assert_eq!(
            classify_key_down(Some(Keycode::Return), Some(Scancode::Return), Mod::LALTMOD),
            Some(InputEvent::ToggleFullscreen)
        );
        assert_eq!(
            classify_key_down(
                Some(Keycode::Return),
                Some(Scancode::Return),
                Mod::RALTMOD | Mod::NUMMOD
            ),
            Some(InputEvent::ToggleFullscreen)
        );
        assert_eq!(
            classify_key_down(
                Some(Keycode::KpEnter),
                Some(Scancode::KpEnter),
                Mod::LALTMOD
            ),
            Some(InputEvent::ToggleFullscreen)
        );
        // Extra Ctrl/Shift/Gui modifiers on Alt+Enter are ignored.
        assert_eq!(
            classify_key_down(
                Some(Keycode::Return),
                Some(Scancode::Return),
                Mod::LALTMOD | Mod::LCTRLMOD
            ),
            None
        );
        assert_eq!(
            classify_key_down(
                Some(Keycode::Return),
                Some(Scancode::Return),
                Mod::LALTMOD | Mod::LSHIFTMOD
            ),
            None
        );
        // Plain Enter confirms.
        assert_eq!(
            classify_key_down(Some(Keycode::Return), Some(Scancode::Return), Mod::NOMOD),
            Some(InputEvent::KeyPressed(WindowKey::Confirm))
        );
        assert_eq!(
            classify_key_down(Some(Keycode::KpEnter), Some(Scancode::KpEnter), Mod::NUMMOD),
            Some(InputEvent::KeyPressed(WindowKey::Confirm))
        );

        // Standalone modifiers/locks and OS Alt/Super chords never emit WindowKey::Other.
        for key in [
            Keycode::LAlt,
            Keycode::RAlt,
            Keycode::Mode,
            Keycode::LShift,
            Keycode::RShift,
            Keycode::LGui,
            Keycode::RGui,
            Keycode::CapsLock,
            Keycode::NumLockClear,
            Keycode::ScrollLock,
        ] {
            assert_eq!(classify_key_down(Some(key), None, Mod::NOMOD), None);
        }
        assert_eq!(
            classify_key_down(Some(Keycode::Tab), Some(Scancode::Tab), Mod::LALTMOD),
            None
        );
        assert_eq!(
            classify_key_down(Some(Keycode::F4), Some(Scancode::F4), Mod::LALTMOD),
            None
        );
        assert_eq!(
            classify_key_down(Some(Keycode::Escape), Some(Scancode::Escape), Mod::LALTMOD),
            None
        );
        assert_eq!(
            classify_key_down(
                Some(Keycode::LCtrl),
                Some(Scancode::LCtrl),
                Mod::LALTMOD | Mod::LCTRLMOD
            ),
            None
        );
        assert_eq!(
            classify_key_down(
                Some(Keycode::RCtrl),
                Some(Scancode::RCtrl),
                Mod::LGUIMOD | Mod::RCTRLMOD
            ),
            None
        );
        assert_eq!(
            classify_key_down(Some(Keycode::A), Some(Scancode::A), Mod::LGUIMOD),
            None
        );
        assert_eq!(
            classify_key_down(Some(Keycode::Escape), Some(Scancode::Escape), Mod::NOMOD),
            Some(InputEvent::CloseRequested)
        );
        assert_eq!(
            classify_key_down(Some(Keycode::LCtrl), Some(Scancode::LCtrl), Mod::LCTRLMOD),
            Some(InputEvent::SkipHold(true))
        );
    }

    #[test]
    fn cursor_visibility_tracker_matches_native_auto_hide_and_pin_semantics() -> Result<()> {
        let t0 = Instant::now();
        let mut tracker = CursorVisibilityTracker::new(t0);
        let mut ops = Vec::new();
        assert!(tracker.visible());

        // While auto_hide_allowed == false (title/menu/lock), cursor never hides.
        tracker.tick(t0 + Duration::from_secs(30), |v| {
            ops.push(v);
            Ok(())
        })?;
        assert!(tracker.visible());
        assert!(ops.is_empty());

        // Enabling auto-hide (entering normal unlocked gameplay) resets the 5s timer.
        let t1 = t0 + Duration::from_secs(30);
        tracker.set_auto_hide_allowed(true, t1, |v| {
            ops.push(v);
            Ok(())
        })?;
        tracker.tick(
            t1 + CURSOR_IDLE_HIDE_TIMEOUT - Duration::from_millis(1),
            |v| {
                ops.push(v);
                Ok(())
            },
        )?;
        assert!(tracker.visible());
        assert!(ops.is_empty());

        // Duplicate motion at the exact same pixel does NOT reset the idle timer.
        tracker.on_pointer_motion((100, 100), t1 + Duration::from_secs(1), |v| {
            ops.push(v);
            Ok(())
        })?;
        let t_move = t1 + Duration::from_secs(1);
        tracker.on_pointer_motion((100, 100), t_move + Duration::from_secs(4), |v| {
            ops.push(v);
            Ok(())
        })?;
        // At t_move + 5s (only 1s after the duplicate same-pixel motion), cursor hides!
        // Failed apply leaves tracker visible so a retry succeeds.
        assert!(tracker
            .tick(t_move + CURSOR_IDLE_HIDE_TIMEOUT, |_| anyhow::bail!(
                "simulated hide failure"
            ))
            .is_err());
        assert!(tracker.visible());
        tracker.tick(t_move + CURSOR_IDLE_HIDE_TIMEOUT, |v| {
            ops.push(v);
            Ok(())
        })?;
        assert!(!tracker.visible());
        assert_eq!(ops, vec![false]);

        // Duplicate same-pixel motion while hidden does NOT spuriously wake the cursor.
        let t_hidden = t_move + CURSOR_IDLE_HIDE_TIMEOUT + Duration::from_millis(100);
        tracker.on_pointer_motion((100, 100), t_hidden, |v| {
            ops.push(v);
            Ok(())
        })?;
        assert!(!tracker.visible());

        // Real pointer motion to a new pixel immediately wakes the cursor (atomic on failure).
        assert!(tracker
            .on_pointer_motion((101, 100), t_hidden, |_| anyhow::bail!("wake failed"))
            .is_err());
        assert!(!tracker.visible());
        tracker.on_pointer_motion((101, 100), t_hidden, |v| {
            ops.push(v);
            Ok(())
        })?;
        assert!(tracker.visible());
        assert_eq!(ops, vec![false, true]);

        // Let it auto-hide again, then `$SYSTEM_show_cursor = true` (`set_pinned(true)`) wakes it
        // immediately and keeps it visible past 5 seconds; `$SYSTEM_show_cursor = false` NEVER
        // immediately hides it, instead starting a fresh 5-second idle timer.
        let t_hide2 = t_hidden + CURSOR_IDLE_HIDE_TIMEOUT;
        tracker.tick(t_hide2, |v| {
            ops.push(v);
            Ok(())
        })?;
        assert!(!tracker.visible());
        let t_pin = t_hide2 + Duration::from_millis(200);
        tracker.set_pinned(true, t_pin, |v| {
            ops.push(v);
            Ok(())
        })?;
        assert!(tracker.visible());
        tracker.tick(t_pin + Duration::from_secs(20), |v| {
            ops.push(v);
            Ok(())
        })?;
        assert!(tracker.visible());

        let t_unpin = t_pin + Duration::from_secs(20);
        tracker.set_pinned(false, t_unpin, |v| {
            ops.push(v);
            Ok(())
        })?;
        assert!(
            tracker.visible(),
            "$SYSTEM_show_cursor=false must NOT immediately hide cursor"
        );
        tracker.tick(
            t_unpin + CURSOR_IDLE_HIDE_TIMEOUT - Duration::from_millis(1),
            |v| {
                ops.push(v);
                Ok(())
            },
        )?;
        assert!(tracker.visible());
        tracker.tick(t_unpin + CURSOR_IDLE_HIDE_TIMEOUT, |v| {
            ops.push(v);
            Ok(())
        })?;
        assert!(!tracker.visible());

        // Opening an overlay/menu (`set_auto_hide_allowed(false)`) immediately wakes cursor.
        let t_menu = t_unpin + CURSOR_IDLE_HIDE_TIMEOUT + Duration::from_millis(50);
        tracker.set_auto_hide_allowed(false, t_menu, |v| {
            ops.push(v);
            Ok(())
        })?;
        assert!(tracker.visible());
        assert_eq!(ops, vec![false, true, false, true, false, true]);
        Ok(())
    }

    #[test]
    fn fullscreen_tracker_handles_rapid_toggles_denials_and_errors() -> Result<()> {
        let t0 = Instant::now();
        let mut tracker = FullscreenTracker::default();
        assert!(!tracker.active());

        // No-op request does not queue pending work.
        tracker.record_request(false, t0);
        assert!(tracker.pending.is_empty());

        // Rapid double toggle (true -> false) before compositor answers: stale EnterFullscreen
        // from the first request must NOT bounce `active` back to true or emit a WM change.
        tracker.record_request(true, t0);
        tracker.record_request(false, t0 + Duration::from_millis(16));
        assert!(!tracker.active());
        assert_eq!(
            tracker.on_wm_event(true, |_| unreachable!("stale enter must not apply"))?,
            None
        );
        assert!(!tracker.active());
        assert_eq!(
            tracker.on_wm_event(false, |_| unreachable!("matching leave must not apply"))?,
            None
        );
        assert!(tracker.pending.is_empty());
        assert!(!tracker.active());

        // Rapid double toggle where compositor coalesces the intermediate EnterFullscreen and only
        // emits LeaveFullscreen clears the queue immediately.
        tracker.record_request(true, t0);
        tracker.record_request(false, t0 + Duration::from_millis(10));
        assert_eq!(
            tracker.on_wm_event(false, |_| unreachable!("coalesced leave"))?,
            None
        );
        assert!(tracker.pending.is_empty());

        // Compositor silently denies fullscreen: before timeout nothing changes; after timeout
        // `reconcile_timeouts` detects actual==false != active==true, invokes apply(false), and
        // reports Some(false).
        tracker.record_request(true, t0);
        assert_eq!(
            tracker.reconcile_timeouts(
                t0 + PENDING_FULLSCREEN_TIMEOUT - Duration::from_millis(1),
                false,
                |_| unreachable!("not expired yet"),
            )?,
            None
        );
        assert!(tracker.active());
        // Failed apply leaves tracker state untouched so a retry can succeed.
        assert!(tracker
            .reconcile_timeouts(t0 + PENDING_FULLSCREEN_TIMEOUT, false, |_| anyhow::bail!(
                "simulated apply failure"
            ))
            .is_err());
        assert!(tracker.active());
        assert!(!tracker.pending.is_empty());

        let mut applied = Vec::new();
        assert_eq!(
            tracker.reconcile_timeouts(t0 + PENDING_FULLSCREEN_TIMEOUT, false, |full| {
                applied.push(full);
                Ok(())
            })?,
            Some(false)
        );
        assert_eq!(applied, vec![false]);
        assert!(!tracker.active());
        assert!(tracker.pending.is_empty());

        // Explicit compositor reversal (LeaveFullscreen while EnterFullscreen is pending) rolls back.
        tracker.record_request(true, t0);
        assert_eq!(
            tracker.on_wm_event(false, |full| {
                applied.push(full);
                Ok(())
            })?,
            Some(false)
        );
        assert_eq!(applied, vec![false, false]);
        assert!(!tracker.active());
        assert!(tracker.pending.is_empty());

        // External WM toggle when no programmatic request is pending applies and reports change,
        // preserving state if `apply` fails.
        assert!(tracker
            .on_wm_event(true, |_| anyhow::bail!("apply failed"))
            .is_err());
        assert!(!tracker.active());
        assert_eq!(
            tracker.on_wm_event(true, |full| {
                applied.push(full);
                Ok(())
            })?,
            Some(true)
        );
        assert!(tracker.active());
        assert_eq!(
            tracker.on_wm_event(true, |_| unreachable!("duplicate enter"))?,
            None
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan 1.1 presentation device"]
    fn display_settings_apply_sdl_state_and_produce_distinct_rendered_pixels() -> Result<()> {
        let _guard = SDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut window = open_test_window()?;

        // Startup defaults: windowed (false) + aspect mode 0 -> LETTERBOX + LINEAR.
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);

        // Changing aspect mode while windowed updates stored mode without stretching or
        // switching windowed scaling to nearest.
        for mode in [0, 1, 2, 3, 99, 0] {
            window.set_video_aspect_mode(mode)?;
            assert_eq!(
                window.logical_presentation()?,
                render::SDL_LOGICAL_PRESENTATION_LETTERBOX
            );
            assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);
        }

        // Resize the test window to 16:9 (1600x900) so letterbox (1200x900 centered at x=200)
        // vs stretch (1600x900 at x=0) and 1.5x nearest vs bilinear scaling produce verifiable
        // viewport rects and pixel differences in readback.
        unsafe {
            checked(sdl3::sys::video::SDL_SetWindowSize(
                window.canvas.window().raw(),
                1600,
                900,
            ))?;
        }
        let _ = window.poll_input()?;

        // Build an 800x600 BGRA test frame with alternating 1px white/black vertical stripes.
        let mut stripes = vec![0u8; FRAME_BYTES];
        for y in 0..FRAME_HEIGHT as usize {
            for x in 0..FRAME_WIDTH as usize {
                let c = if x % 2 == 0 { 255u8 } else { 0u8 };
                let off = (y * FRAME_WIDTH as usize + x) * 4;
                stripes[off..off + 4].copy_from_slice(&[c, c, c, 255]);
            }
        }

        let render_and_inspect =
            |win: &mut GameWindow| -> Result<(sdl3::sys::rect::SDL_FRect, i32, bool)> {
                unsafe {
                    checked(render::SDL_UpdateTexture(
                        win.frame.as_ptr(),
                        ptr::null(),
                        stripes.as_ptr().cast(),
                        (FRAME_WIDTH * 4) as i32,
                    ))?;
                    checked(render::SDL_RenderClear(win.canvas.raw()))?;
                    checked(render::SDL_RenderTexture(
                        win.canvas.raw(),
                        win.frame.as_ptr(),
                        ptr::null(),
                        ptr::null(),
                    ))?;
                    let mut rect = sdl3::sys::rect::SDL_FRect::default();
                    checked(render::SDL_GetRenderLogicalPresentationRect(
                        win.canvas.raw(),
                        &mut rect,
                    ))?;
                    let surf = render::SDL_RenderReadPixels(win.canvas.raw(), ptr::null());
                    ensure!(
                        !surf.is_null(),
                        "SDL_RenderReadPixels failed: {}",
                        sdl3::get_error()
                    );
                    let converted =
                        surface::SDL_ConvertSurface(surf, pixels::SDL_PIXELFORMAT_RGBA32);
                    surface::SDL_DestroySurface(surf);
                    ensure!(
                        !converted.is_null(),
                        "SDL_ConvertSurface failed: {}",
                        sdl3::get_error()
                    );
                    let s = &*converted;
                    let w = s.w as usize;
                    let h = s.h as usize;
                    let pitch = s.pitch as usize;
                    let row = std::slice::from_raw_parts(
                        (s.pixels as *const u8).add((h / 2) * pitch),
                        w * 4,
                    );
                    // Check whether any pixel across the middle span has an interpolated gray value
                    // strictly between pure black (0) and pure white (255).
                    let has_interpolated = (w / 4..3 * w / 4).any(|x| {
                        let r = row[x * 4];
                        r > 5 && r < 250
                    });
                    let read_w = s.w;
                    surface::SDL_DestroySurface(converted);
                    checked(win.canvas.present())?;
                    Ok((rect, read_w, has_interpolated))
                }
            };

        let assert_4_3_letterbox = |rect: sdl3::sys::rect::SDL_FRect,
                                    out_w: i32,
                                    out_h: i32,
                                    label: &str| {
            let ratio = rect.w / rect.h;
            assert!(
                (ratio - (4.0 / 3.0)).abs() < 0.02,
                "{label}: expected 4:3 letterbox rect, got {rect:?}"
            );
            let out_ratio = out_w as f32 / out_h as f32;
            if (out_ratio - (4.0 / 3.0)).abs() > 0.05 {
                assert!(
                        rect.x > 0.5 || rect.y > 0.5,
                        "{label}: expected pillarbox/letterbox offset on non-4:3 ({out_w}x{out_h}) output, got {rect:?}"
                    );
            }
        };

        let output_size = |win: &GameWindow| -> Result<(i32, i32)> {
            let (mut out_w, mut out_h) = (0, 0);
            unsafe {
                checked(render::SDL_GetRenderOutputSize(
                    win.canvas.raw(),
                    &mut out_w,
                    &mut out_h,
                ))?;
            }
            Ok((out_w, out_h))
        };

        // 1. Windowed 16:9 (1600x900) with mode 0: stays 4:3 letterboxed (x=200, w=1200), linear.
        let (win_rect, win_w, win_interp) = render_and_inspect(&mut window)?;
        assert_4_3_letterbox(win_rect, 1600, 900, "windowed mode 0");
        assert_eq!(win_w, 1200);
        assert!(win_interp, "windowed scaling should use linear filtering");
        assert_eq!(
            window.native_point(50.0, 450.0)?,
            None,
            "left pillarbox bar in 16:9 windowed letterbox must map outside the 800x600 canvas"
        );

        // 2. Simulate WM fullscreen on the 16:9 1600x900 surface so we can verify exact
        //    1600x900 stretch vs 1200x900 letterbox AND 1.5x nearest vs linear pixel readback
        //    even when the offscreen virtual monitor's native fullscreen mode is 4:3 (1024x768).
        unsafe {
            let mut enter_fs = sdl3::sys::events::SDL_Event {
                window: sdl3::sys::events::SDL_WindowEvent {
                    r#type: sdl3::sys::events::SDL_EventType::WINDOW_ENTER_FULLSCREEN,
                    windowID: sdl3::sys::video::SDL_WindowID(window.canvas.window().id()),
                    ..Default::default()
                },
            };
            assert!(sdl3::sys::events::SDL_PushEvent(&mut enter_fs));
        }
        assert_eq!(
            window.poll_input()?.events,
            vec![InputEvent::FullscreenChanged(true)]
        );
        // Default mode 0 -> STRETCH + LINEAR fills the full 1600x900 16:9 surface!
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_STRETCH
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);
        let (stretch_rect, stretch_w, _) = render_and_inspect(&mut window)?;
        assert!(
            stretch_rect.x.abs() < 0.5 && stretch_rect.y.abs() < 0.5,
            "fullscreen mode 0 must stretch edge-to-edge, got {stretch_rect:?}"
        );
        assert_eq!(stretch_w, 1600);
        assert!((stretch_rect.w - 1600.0).abs() < 1.0 && (stretch_rect.h - 900.0).abs() < 1.0);
        assert_eq!(
            window.native_point(50.0, 450.0)?,
            Some((25, 300)),
            "16:9 stretched fullscreen must map x=50/1600 -> native x=25"
        );
        // Verify warp_pointer / window_point round-trip in 16:9 STRETCH fullscreen.
        for target in [(0, 0), (400, 300), (799, 599)] {
            let (wx, wy) = window.window_point(target)?;
            assert_eq!(window.native_point(wx, wy)?, Some(target));
            window.warp_pointer(target)?;
        }
        let (stretch_origin_x, _) = window.window_point((0, 0))?;
        assert!(
            stretch_origin_x < 2.0,
            "16:9 stretched native x=0 must map near left edge x=0, got {stretch_origin_x}"
        );

        // Mode 1 (Hardware interpolation): 4:3 LETTERBOX (1200x900 at x=200) + LINEAR.
        window.set_video_aspect_mode(1)?;
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);
        let (m1_rect, m1_w, m1_interp) = render_and_inspect(&mut window)?;
        assert_4_3_letterbox(m1_rect, 1600, 900, "fullscreen 16:9 mode 1");
        assert_eq!(m1_w, 1200);
        assert!(
            m1_interp,
            "mode 1 (hardware linear) must interpolate scaled stripes"
        );
        // Verify warp_pointer / window_point round-trip in 16:9 LETTERBOX fullscreen (x offset = 200).
        for target in [(0, 0), (400, 300), (799, 599)] {
            let (wx, wy) = window.window_point(target)?;
            assert_eq!(window.native_point(wx, wy)?, Some(target));
            window.warp_pointer(target)?;
        }
        let (letterbox_origin_x, _) = window.window_point((0, 0))?;
        assert!(
            (letterbox_origin_x - 200.75).abs() < 2.0,
            "16:9 letterboxed native x=0 must map near pillarbox edge x=200, got {letterbox_origin_x}"
        );

        // Switching from STRETCH (full-width bright white frame) to LETTERBOX must clear both
        // pillarbox bars (x < 200 and x >= 1400) to pure black instead of retaining stale pixels.
        window.set_video_aspect_mode(0)?;
        let white_frame = vec![255u8; FRAME_BYTES];
        window.present(&white_frame)?;
        window.set_video_aspect_mode(2)?;
        unsafe {
            checked(render::SDL_UpdateTexture(
                window.frame.as_ptr(),
                ptr::null(),
                white_frame.as_ptr().cast(),
                (FRAME_WIDTH * 4) as i32,
            ))?;
            checked(render::SDL_RenderClear(window.canvas.raw()))?;
            checked(render::SDL_RenderTexture(
                window.canvas.raw(),
                window.frame.as_ptr(),
                ptr::null(),
                ptr::null(),
            ))?;
            // Temporarily disable logical presentation so SDL_RenderReadPixels reads the full
            // 1600x900 backbuffer including both pillarbox margins.
            window.canvas.set_logical_size(
                FRAME_WIDTH,
                FRAME_HEIGHT,
                render::SDL_LOGICAL_PRESENTATION_DISABLED,
            )?;
            let full_surf = render::SDL_RenderReadPixels(window.canvas.raw(), ptr::null());
            ensure!(
                !full_surf.is_null(),
                "full-surface SDL_RenderReadPixels failed: {}",
                sdl3::get_error()
            );
            let converted = surface::SDL_ConvertSurface(full_surf, pixels::SDL_PIXELFORMAT_RGBA32);
            surface::SDL_DestroySurface(full_surf);
            ensure!(
                !converted.is_null(),
                "SDL_ConvertSurface failed: {}",
                sdl3::get_error()
            );
            let s = &*converted;
            assert_eq!((s.w, s.h), (1600, 900));
            let mid_row = std::slice::from_raw_parts(
                (s.pixels as *const u8).add((s.h as usize / 2) * s.pitch as usize),
                s.w as usize * 4,
            );
            assert_eq!(
                &mid_row[10 * 4..10 * 4 + 4],
                &[0, 0, 0, 255],
                "left pillarbox bar must be cleared black after STRETCH -> LETTERBOX"
            );
            assert_eq!(
                &mid_row[800 * 4..800 * 4 + 4],
                &[255, 255, 255, 255],
                "center 4:3 content must remain white"
            );
            assert_eq!(
                &mid_row[1590 * 4..1590 * 4 + 4],
                &[0, 0, 0, 255],
                "right pillarbox bar must be cleared black after STRETCH -> LETTERBOX"
            );
            surface::SDL_DestroySurface(converted);
            checked(window.canvas.present())?;
        }
        window.apply_presentation()?;

        // Mode 2 (Nearest-neighbor): 4:3 LETTERBOX (1200x900 at x=200) + NEAREST (zero grays!).
        window.set_video_aspect_mode(2)?;
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_NEAREST);
        let (m2_rect, m2_w, m2_interp) = render_and_inspect(&mut window)?;
        assert_4_3_letterbox(m2_rect, 1600, 900, "fullscreen 16:9 mode 2");
        assert_eq!(m2_w, 1200);
        assert!(
            !m2_interp,
            "mode 2 (nearest-neighbor) must not produce interpolated gray pixels"
        );

        // Mode 3 (Bilinear): 4:3 LETTERBOX (1200x900 at x=200) + LINEAR (interpolated grays).
        window.set_video_aspect_mode(3)?;
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);
        let (m3_rect, m3_w, m3_interp) = render_and_inspect(&mut window)?;
        assert_4_3_letterbox(m3_rect, 1600, 900, "fullscreen 16:9 mode 3");
        assert_eq!(m3_w, 1200);
        assert!(
            m3_interp,
            "mode 3 (bilinear) must interpolate scaled stripes"
        );

        // 3. Exercise real `SDL_SetWindowFullscreen` transitions (including mode persistence
        //    across windowed -> fullscreen and pixel-level nearest vs linear verification).
        window.set_video_aspect_mode(2)?;
        window.set_fullscreen(false)?;
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);

        window.set_fullscreen(true)?;
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_NEAREST);
        let (out_w, out_h) = output_size(&window)?;
        let (fs2_rect, _, fs2_interp) = render_and_inspect(&mut window)?;
        assert_4_3_letterbox(fs2_rect, out_w, out_h, "real fullscreen mode 2");
        assert!(
            !fs2_interp,
            "real fullscreen mode 2 must keep nearest-neighbor sampling"
        );

        window.set_video_aspect_mode(0)?;
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_STRETCH
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);
        window.set_fullscreen(false)?;
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan 1.1 presentation device"]
    fn open_present_and_drop_game_window() -> Result<()> {
        let _guard = SDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Verify failed setup unwinds SDL cleanly and ResetVideoDriverHint restores driver lookup.
        if !env_nonempty("SDL_VIDEODRIVER") && !env_nonempty("SDL_VIDEO_DRIVER") {
            assert!(open_with_driver(c"dummy").is_err());
        }
        let mut frame = vec![0u8; FRAME_BYTES];
        for (i, pixel) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *pixel = [(i % 251) as u8, ((i / 251) % 251) as u8, 0x40, 0xff];
        }
        for _ in 0..2 {
            let mut window = open_test_window()?;
            assert!(!window.device_name().is_empty());
            window.set_cursor_visible(false)?;
            window.set_cursor_visible(true)?;
            window.set_video_aspect_mode(0)?;
            window.set_video_aspect_mode(1)?;
            window.set_fullscreen(false)?;
            window.present(&frame)?;
            assert!(window.present(&[]).is_err());
            assert!(window.warp_pointer((-1, 0)).is_err());
            assert!(window.warp_pointer((FRAME_WIDTH as i32, 0)).is_err());
            assert!(window.warp_pointer((0, FRAME_HEIGHT as i32)).is_err());
            let first = window.poll_input()?;
            let second = window.poll_input()?;
            assert!(second.elapsed >= first.elapsed);
            drop(window);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan 1.1 presentation device"]
    fn poll_input_maps_close_requested_space_escape_and_right_click() -> Result<()> {
        use sdl3::sys::events::{
            SDL_Event, SDL_EventType, SDL_KeyboardEvent, SDL_MouseButtonEvent, SDL_PushEvent,
            SDL_QuitEvent, SDL_WindowEvent,
        };
        use sdl3::sys::keycode::{SDLK_ESCAPE, SDLK_RETURN, SDLK_SPACE};
        use sdl3::sys::mouse::SDL_BUTTON_RIGHT;

        let _guard = SDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut window = open_test_window()?;
        // Drain any initial window creation events.
        let _ = window.poll_input()?;
        let win_id = window.canvas.window().id();

        unsafe {
            let mut close_ev = SDL_Event {
                window: SDL_WindowEvent {
                    r#type: SDL_EventType::WINDOW_CLOSE_REQUESTED,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut close_ev));

            let mut esc_ev = SDL_Event {
                key: SDL_KeyboardEvent {
                    r#type: SDL_EventType::KEY_DOWN,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    scancode: sdl3::sys::scancode::SDL_Scancode::ESCAPE,
                    key: SDLK_ESCAPE,
                    down: true,
                    repeat: false,
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut esc_ev));

            let mut space_ev = SDL_Event {
                key: SDL_KeyboardEvent {
                    r#type: SDL_EventType::KEY_DOWN,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    scancode: sdl3::sys::scancode::SDL_Scancode::SPACE,
                    key: SDLK_SPACE,
                    down: true,
                    repeat: false,
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut space_ev));

            let mut enter_ev = SDL_Event {
                key: SDL_KeyboardEvent {
                    r#type: SDL_EventType::KEY_DOWN,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    scancode: sdl3::sys::scancode::SDL_Scancode::RETURN,
                    key: SDLK_RETURN,
                    down: true,
                    repeat: false,
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut enter_ev));

            let mut rclick_ev = SDL_Event {
                button: SDL_MouseButtonEvent {
                    r#type: SDL_EventType::MOUSE_BUTTON_DOWN,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    button: SDL_BUTTON_RIGHT as u8,
                    down: true,
                    clicks: 1,
                    x: 100.0,
                    y: 100.0,
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut rclick_ev));

            let mut lup_ev = SDL_Event {
                button: SDL_MouseButtonEvent {
                    r#type: SDL_EventType::MOUSE_BUTTON_UP,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    button: sdl3::sys::mouse::SDL_BUTTON_LEFT as u8,
                    down: false,
                    clicks: 1,
                    x: 100.0,
                    y: 100.0,
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut lup_ev));

            let mut wheel_up = SDL_Event {
                wheel: sdl3::sys::events::SDL_MouseWheelEvent {
                    r#type: SDL_EventType::MOUSE_WHEEL,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    y: 1.0,
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut wheel_up));

            let mut wheel_down = SDL_Event {
                wheel: sdl3::sys::events::SDL_MouseWheelEvent {
                    r#type: SDL_EventType::MOUSE_WHEEL,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    y: -1.0,
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut wheel_down));

            for (scancode, key) in [
                (
                    sdl3::sys::scancode::SDL_Scancode::PAGEUP,
                    sdl3::sys::keycode::SDLK_PAGEUP,
                ),
                (
                    sdl3::sys::scancode::SDL_Scancode::PAGEDOWN,
                    sdl3::sys::keycode::SDLK_PAGEDOWN,
                ),
                (
                    sdl3::sys::scancode::SDL_Scancode::HOME,
                    sdl3::sys::keycode::SDLK_HOME,
                ),
                (
                    sdl3::sys::scancode::SDL_Scancode::END,
                    sdl3::sys::keycode::SDLK_END,
                ),
                (
                    sdl3::sys::scancode::SDL_Scancode::TAB,
                    sdl3::sys::keycode::SDLK_TAB,
                ),
            ] {
                let mut ev = SDL_Event {
                    key: SDL_KeyboardEvent {
                        r#type: SDL_EventType::KEY_DOWN,
                        windowID: sdl3::sys::video::SDL_WindowID(win_id),
                        scancode,
                        key,
                        down: true,
                        repeat: false,
                        ..Default::default()
                    },
                };
                assert!(SDL_PushEvent(&mut ev));
            }

            let mut quit_ev = SDL_Event {
                quit: SDL_QuitEvent {
                    r#type: SDL_EventType::QUIT,
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut quit_ev));
        }

        let polled = window.poll_input()?;
        assert_eq!(
            polled.events,
            vec![
                InputEvent::CloseRequested,
                InputEvent::CloseRequested,
                InputEvent::KeyPressed(WindowKey::TextErase),
                InputEvent::KeyPressed(WindowKey::Confirm),
                InputEvent::RightClick,
                InputEvent::PointerReleased(Some((100, 100))),
                InputEvent::MouseWheel(1),
                InputEvent::MouseWheel(-1),
                InputEvent::KeyPressed(WindowKey::PageUp),
                InputEvent::KeyPressed(WindowKey::PageDown),
                InputEvent::KeyPressed(WindowKey::Home),
                InputEvent::KeyPressed(WindowKey::End),
                InputEvent::KeyPressed(WindowKey::Tab),
                InputEvent::Quit,
            ]
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan 1.1 presentation device"]
    fn poll_input_maps_fullscreen_shortcuts_and_wm_fullscreen_events() -> Result<()> {
        use sdl3::sys::events::{
            SDL_Event, SDL_EventType, SDL_KeyboardEvent, SDL_PushEvent, SDL_WindowEvent,
        };
        use sdl3::sys::keycode::{
            SDLK_F, SDLK_F4, SDLK_KP_ENTER, SDLK_LALT, SDLK_RETURN, SDL_KMOD_CAPS, SDL_KMOD_LALT,
            SDL_KMOD_LCTRL, SDL_KMOD_NUM,
        };
        use sdl3::sys::scancode::SDL_Scancode;

        let _guard = SDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut window = open_test_window()?;
        window.set_video_aspect_mode(2)?;
        let _ = window.poll_input()?;
        let win_id = window.canvas.window().id();

        unsafe {
            let push_key = |scancode, key, r#mod| {
                let mut ev = SDL_Event {
                    key: SDL_KeyboardEvent {
                        r#type: SDL_EventType::KEY_DOWN,
                        windowID: sdl3::sys::video::SDL_WindowID(win_id),
                        scancode,
                        key,
                        r#mod,
                        down: true,
                        repeat: false,
                        ..Default::default()
                    },
                };
                assert!(SDL_PushEvent(&mut ev));
            };

            // Standalone Alt and Alt+F4 are ignored.
            push_key(SDL_Scancode::LALT, SDLK_LALT, SDL_KMOD_LALT);
            push_key(SDL_Scancode::F4, SDLK_F4, SDL_KMOD_LALT);
            // Alt+Return and Alt+KpEnter trigger ToggleFullscreen (not Confirm).
            push_key(SDL_Scancode::RETURN, SDLK_RETURN, SDL_KMOD_LALT);
            push_key(
                SDL_Scancode::KP_ENTER,
                SDLK_KP_ENTER,
                SDL_KMOD_LALT | SDL_KMOD_NUM,
            );
            // Plain F (even with CapsLock) and non-Latin Cyrillic 'а' on physical F trigger ToggleFullscreen; Ctrl+F does not.
            push_key(SDL_Scancode::F, SDLK_F, SDL_KMOD_CAPS);
            push_key(
                SDL_Scancode::F,
                sdl3::sys::keycode::SDL_Keycode(0x0430),
                sdl3::sys::keycode::SDL_KMOD_NONE,
            );
            push_key(SDL_Scancode::F, SDLK_F, SDL_KMOD_LCTRL);

            // External WM EnterFullscreen updates presentation to stored mode 2 (NEAREST) and emits FullscreenChanged(true).
            let mut enter_fs = SDL_Event {
                window: SDL_WindowEvent {
                    r#type: SDL_EventType::WINDOW_ENTER_FULLSCREEN,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut enter_fs));
            // Duplicate EnterFullscreen is deduplicated.
            assert!(SDL_PushEvent(&mut enter_fs));
        }

        let polled = window.poll_input()?;
        assert_eq!(
            polled.events,
            vec![
                InputEvent::ToggleFullscreen,
                InputEvent::ToggleFullscreen,
                InputEvent::ToggleFullscreen,
                InputEvent::ToggleFullscreen,
                InputEvent::KeyPressed(WindowKey::Other),
                InputEvent::FullscreenChanged(true),
            ]
        );
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_NEAREST);

        unsafe {
            let mut leave_fs = SDL_Event {
                window: SDL_WindowEvent {
                    r#type: SDL_EventType::WINDOW_LEAVE_FULLSCREEN,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut leave_fs));
            assert!(SDL_PushEvent(&mut leave_fs));
        }

        let polled = window.poll_input()?;
        assert_eq!(polled.events, vec![InputEvent::FullscreenChanged(false)]);
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan 1.1 presentation device"]
    fn rapid_fullscreen_toggle_and_compositor_denial_reconcile_cleanly() -> Result<()> {
        use sdl3::sys::events::{SDL_Event, SDL_EventType, SDL_PushEvent, SDL_WindowEvent};

        let _guard = SDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut window = open_test_window()?;
        window.set_video_aspect_mode(2)?;
        let _ = window.poll_input()?;
        let win_id = window.canvas.window().id();

        // 1. Rapid double toggle (`set_fullscreen(true)` then `set_fullscreen(false)` before
        //    `poll_input` drains the first `EnterFullscreen`): must NOT emit spurious
        //    `FullscreenChanged(true)` / `FullscreenChanged(false)` or corrupt windowed mode.
        window.set_fullscreen(true)?;
        window.set_fullscreen(false)?;
        let polled = window.poll_input()?;
        assert!(
            !polled
                .events
                .iter()
                .any(|e| matches!(e, InputEvent::FullscreenChanged(_))),
            "rapid double toggle must not emit spurious FullscreenChanged events: {:?}",
            polled.events
        );
        assert!(!window.fullscreen.active());
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);

        // 2. Async stale `EnterFullscreen` arriving one frame after a double toggle is suppressed.
        let now = Instant::now();
        window.fullscreen.record_request(true, now);
        window
            .fullscreen
            .record_request(false, now + Duration::from_millis(16));
        unsafe {
            let mut stale_enter = SDL_Event {
                window: SDL_WindowEvent {
                    r#type: SDL_EventType::WINDOW_ENTER_FULLSCREEN,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut stale_enter));
        }
        assert!(window.poll_input()?.events.is_empty());
        assert!(!window.fullscreen.active());
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);
        unsafe {
            let mut matching_leave = SDL_Event {
                window: SDL_WindowEvent {
                    r#type: SDL_EventType::WINDOW_LEAVE_FULLSCREEN,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut matching_leave));
        }
        assert!(window.poll_input()?.events.is_empty());

        // 3. Compositor fullscreen denial: programmatic fullscreen request times out while
        //    SDL_GetWindowFlags still reports windowed -> rolls back presentation to windowed
        //    LETTERBOX + LINEAR and emits FullscreenChanged(false).
        window.set_video_aspect_mode(0)?;
        let req_time = Instant::now();
        window.apply_presentation_for(true, 0)?;
        window.fullscreen.record_request(true, req_time);
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_STRETCH
        );
        let reconciled = window.reconcile_expired_fullscreen(
            req_time + PENDING_FULLSCREEN_TIMEOUT,
            window.window_fullscreen_flag(),
        )?;
        assert_eq!(reconciled, Some(InputEvent::FullscreenChanged(false)));
        assert!(!window.fullscreen.active());
        assert_eq!(
            window.logical_presentation()?,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        );
        assert_eq!(window.texture_scale_mode()?, surface::SDL_SCALEMODE_LINEAR);
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan 1.1 presentation device"]
    fn cursor_auto_hide_wakes_on_input_pin_overlay_and_restores_on_drop() -> Result<()> {
        use sdl3::sys::events::{SDL_Event, SDL_EventType, SDL_MouseMotionEvent, SDL_PushEvent};

        let _guard = SDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut window = open_test_window()?;
        let win_id = window.canvas.window().id();
        let _ = window.poll_input()?;

        // Startup: SDL cursor is visible, and releasing `$SYSTEM_show_cursor` (`false`) must NOT
        // immediately hide it.
        assert!(unsafe { sdl3::sys::mouse::SDL_CursorVisible() });
        window.set_cursor_visible(true)?;
        window.set_cursor_visible(false)?;
        assert!(unsafe { sdl3::sys::mouse::SDL_CursorVisible() });

        // Enable auto-hide (unlocked gameplay) and advance clock past 5s -> SDL hides cursor.
        window.set_cursor_auto_hide_allowed(true)?;
        let future = Instant::now() + CURSOR_IDLE_HIDE_TIMEOUT;
        window.cursor.tick(future, apply_sdl_cursor_visible)?;
        assert!(!unsafe { sdl3::sys::mouse::SDL_CursorVisible() });

        // Moving the mouse (even in a letterbox margin) immediately wakes SDL cursor.
        unsafe {
            let mut motion = SDL_Event {
                motion: SDL_MouseMotionEvent {
                    r#type: SDL_EventType::MOUSE_MOTION,
                    windowID: sdl3::sys::video::SDL_WindowID(win_id),
                    x: 12.0,
                    y: 34.0,
                    ..Default::default()
                },
            };
            assert!(SDL_PushEvent(&mut motion));
        }
        let _ = window.poll_input()?;
        assert!(unsafe { sdl3::sys::mouse::SDL_CursorVisible() });

        // Hide again, then verify `warp_pointer` wakes cursor.
        window.cursor.tick(
            Instant::now() + CURSOR_IDLE_HIDE_TIMEOUT,
            apply_sdl_cursor_visible,
        )?;
        assert!(!unsafe { sdl3::sys::mouse::SDL_CursorVisible() });
        window.warp_pointer((100, 100))?;
        assert!(unsafe { sdl3::sys::mouse::SDL_CursorVisible() });

        // Hide again, then verify `$SYSTEM_show_cursor = true` (`set_cursor_visible(true)`) wakes it.
        window.cursor.tick(
            Instant::now() + CURSOR_IDLE_HIDE_TIMEOUT,
            apply_sdl_cursor_visible,
        )?;
        assert!(!unsafe { sdl3::sys::mouse::SDL_CursorVisible() });
        window.set_cursor_visible(true)?;
        assert!(unsafe { sdl3::sys::mouse::SDL_CursorVisible() });
        window.set_cursor_visible(false)?;

        // Hide again, then verify opening overlay/menu (`set_cursor_auto_hide_allowed(false)`) wakes it.
        window.cursor.tick(
            Instant::now() + CURSOR_IDLE_HIDE_TIMEOUT,
            apply_sdl_cursor_visible,
        )?;
        assert!(!unsafe { sdl3::sys::mouse::SDL_CursorVisible() });
        window.set_cursor_auto_hide_allowed(false)?;
        assert!(unsafe { sdl3::sys::mouse::SDL_CursorVisible() });

        // Hide one final time and drop GameWindow while keeping the SDL video subsystem alive ->
        // `Drop` must restore `SDL_ShowCursor()` (`0x455F46`) before releasing the window.
        let _video_keepalive = window.canvas.window().subsystem().clone();
        window.set_cursor_auto_hide_allowed(true)?;
        window.cursor.tick(
            Instant::now() + CURSOR_IDLE_HIDE_TIMEOUT,
            apply_sdl_cursor_visible,
        )?;
        assert!(!unsafe { sdl3::sys::mouse::SDL_CursorVisible() });
        drop(window);
        assert!(unsafe { sdl3::sys::mouse::SDL_CursorVisible() });
        Ok(())
    }
}
