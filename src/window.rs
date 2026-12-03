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
    keyboard::Keycode,
    mouse::MouseButton,
    properties::Properties,
    render::WindowCanvas,
    sys::{blendmode, pixels, properties, render, surface},
    video::{Window, WindowContext},
    EventPump,
};
use std::{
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
    /// Window close request (`WM_CLOSE` / `Escape`, native `0x459A00` / `0x459000`).
    CloseRequested,
    /// Immediate process quit (`SDL_EVENT_QUIT`).
    Quit,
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
            .build()?;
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
        let mut canvas =
            create_canvas(window, &instance, &surface).context("creating the Vulkan renderer")?;
        let device_name = device_name(&canvas, &instance)?;
        canvas.set_logical_size(
            FRAME_WIDTH,
            FRAME_HEIGHT,
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX,
        )?;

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
            checked(render::SDL_SetTextureScaleMode(
                frame.as_ptr(),
                surface::SDL_SCALEMODE_NEAREST,
            ))?;
            checked(render::SDL_SetRenderDrawColor(canvas.raw(), 0, 0, 0, 255))?;
            frame
        };
        Ok(Self {
            frame,
            canvas,
            _surface: surface,
            _instance: instance,
            _window: window_context,
            events,
            device_name,
            started: Instant::now(),
        })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool) -> Result<()> {
        unsafe {
            checked(sdl3::sys::video::SDL_SetWindowFullscreen(
                self.canvas.window().raw(),
                fullscreen,
            ))
        }
    }

    pub fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
        unsafe {
            checked(if visible {
                sdl3::sys::mouse::SDL_ShowCursor()
            } else {
                sdl3::sys::mouse::SDL_HideCursor()
            })
        }
    }

    pub fn set_video_aspect_mode(&mut self, mode: i32) -> Result<()> {
        let presentation = if mode == 0 {
            render::SDL_LOGICAL_PRESENTATION_STRETCH
        } else {
            render::SDL_LOGICAL_PRESENTATION_LETTERBOX
        };
        self.canvas
            .set_logical_size(FRAME_WIDTH, FRAME_HEIGHT, presentation)
            .map_err(Into::into)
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
                    win_event: WindowEvent::MouseLeave,
                    ..
                } if window_id == id => InputEvent::PointerMoved(None),
                Event::Window {
                    window_id,
                    win_event: WindowEvent::FocusLost,
                    ..
                } if window_id == id => {
                    events.push(InputEvent::PointerReleased(None));
                    events.push(InputEvent::PointerMoved(None));
                    InputEvent::SkipHold(false)
                }
                Event::MouseMotion {
                    window_id, x, y, ..
                } if window_id == id => InputEvent::PointerMoved(self.native_point(x, y)?),
                Event::MouseButtonDown {
                    window_id,
                    mouse_btn: MouseButton::Left,
                    x,
                    y,
                    ..
                } if window_id == id => InputEvent::PointerPressed(self.native_point(x, y)?),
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
                } if window_id == id => InputEvent::RightClick,
                Event::MouseWheel { window_id, y, .. } if window_id == id && y != 0.0 => {
                    InputEvent::MouseWheel(if y > 0.0 { 1 } else { -1 })
                }
                Event::KeyDown {
                    window_id,
                    keycode: Some(Keycode::Escape),
                    repeat: false,
                    ..
                } if window_id == id => InputEvent::CloseRequested,
                Event::KeyDown {
                    window_id,
                    keycode: Some(Keycode::LCtrl | Keycode::RCtrl),
                    repeat: false,
                    ..
                } if window_id == id => InputEvent::SkipHold(true),
                Event::KeyUp {
                    window_id,
                    keycode: Some(Keycode::LCtrl | Keycode::RCtrl),
                    ..
                } if window_id == id => InputEvent::SkipHold(false),
                Event::KeyDown {
                    window_id,
                    keycode,
                    repeat: false,
                    ..
                } if window_id == id => InputEvent::KeyPressed(match keycode {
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
                }),
                _ => continue,
            };
            events.push(input);
        }
        Ok(WindowInput {
            elapsed: self.started.elapsed(),
            events,
        })
    }

    /// Move the system pointer to a native game pixel after keyboard focus changes.
    pub fn warp_pointer(&mut self, point: (i32, i32)) -> Result<()> {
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
            sdl3::sys::mouse::SDL_WarpMouseInWindow(self.canvas.window().raw(), x, y);
        }
        Ok(())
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
            "no Vulkan 1.1 device can present to this window"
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
        GameWindow::new("NSS emulator window test")
    }

    fn open_test_window() -> Result<GameWindow> {
        if env_nonempty("SDL_VIDEODRIVER") || env_nonempty("SDL_VIDEO_DRIVER") {
            return GameWindow::new("NSS emulator window test");
        }
        // Prefer offscreen so headless runs and desktop test suites do not flash a window,
        // falling back to the platform display if offscreen lacks Vulkan surface support.
        match open_with_driver(c"offscreen") {
            Ok(window) => Ok(window),
            Err(err) if env_nonempty("DISPLAY") || env_nonempty("WAYLAND_DISPLAY") => {
                GameWindow::new("NSS emulator window test")
                    .with_context(|| format!("offscreen also failed: {err:#}"))
            }
            Err(err) => Err(err),
        }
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
}
