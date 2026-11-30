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
    Confirm,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Native pixel position, or None outside the game canvas.
    PointerMoved(Option<(i32, i32)>),
    /// Primary button press. A press in a letterbox bar has no native position.
    PointerPressed(Option<(i32, i32)>),
    KeyPressed(WindowKey),
    Quit,
}

pub struct WindowInput {
    /// Monotonic wall time since the window opened.
    pub elapsed: Duration,
    pub events: Vec<InputEvent>,
}

pub struct GameWindow {
    // Drop the texture and swapchain before the surface and instance.
    // The SDL window keeps its Vulkan
    // loader available until instance destruction, including on setup failure.
    frame: NonNull<render::SDL_Texture>,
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
            let frame = NonNull::new(render::SDL_CreateTexture(
                canvas.raw(),
                pixels::SDL_PIXELFORMAT_BGRA32,
                render::SDL_TEXTUREACCESS_STREAMING,
                FRAME_WIDTH as i32,
                FRAME_HEIGHT as i32,
            ))
            .ok_or_else(sdl3::get_error)?;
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
                } if window_id == id => InputEvent::Quit,
                Event::Window {
                    window_id,
                    win_event: WindowEvent::MouseLeave | WindowEvent::FocusLost,
                    ..
                } if window_id == id => InputEvent::PointerMoved(None),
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
                    Some(Keycode::Return | Keycode::KpEnter | Keycode::Space) => WindowKey::Confirm,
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
