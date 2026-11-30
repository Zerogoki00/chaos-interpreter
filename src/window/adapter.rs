use crate::render::instance::{VulkanInstance, API};
use anyhow::{Context, Result};
use ash::{khr, vk};
use sdl3::video::Window;

/// The renderer borrows this surface. Its swapchain must be retired first.
pub(super) struct Surface {
    api: khr::surface::Instance,
    pub handle: vk::SurfaceKHR,
}

pub(super) struct Adapter {
    pub device: vk::PhysicalDevice,
    pub graphics: u32,
    pub present: u32,
    software: bool,
}

impl Surface {
    pub fn new(window: &Window, driver: &VulkanInstance) -> Result<Self> {
        let api = khr::surface::Instance::new(&driver.entry, &driver.instance);
        let handle = unsafe { window.vulkan_create_surface(driver.instance.handle())? };
        Ok(Self { api, handle })
    }

    /// Keep loader order among compatible hardware, with CPU drivers as fallback.
    pub fn adapters(&self, driver: &VulkanInstance) -> Result<Vec<Adapter>> {
        let instance = &driver.instance;
        let mut adapters = Vec::new();
        unsafe {
            for device in instance.enumerate_physical_devices()? {
                let properties = instance.get_physical_device_properties(device);
                if properties.api_version < API {
                    continue;
                }
                let extensions = instance.enumerate_device_extension_properties(device)?;
                if !extensions
                    .iter()
                    .any(|ext| ext.extension_name_as_c_str() == Ok(khr::swapchain::NAME))
                {
                    continue;
                }
                let mut graphics = None;
                let mut present = None;
                for (index, family) in instance
                    .get_physical_device_queue_family_properties(device)
                    .iter()
                    .enumerate()
                {
                    if family.queue_count == 0 {
                        continue;
                    }
                    let index =
                        u32::try_from(index).context("Vulkan queue family index overflow")?;
                    let draws = family.queue_flags.contains(vk::QueueFlags::GRAPHICS);
                    let displays =
                        self.api
                            .get_physical_device_surface_support(device, index, self.handle)?;
                    if draws && displays {
                        graphics = Some(index);
                        present = Some(index);
                        break;
                    }
                    if draws {
                        graphics.get_or_insert(index);
                    }
                    if displays {
                        present.get_or_insert(index);
                    }
                }
                if let (Some(graphics), Some(present)) = (graphics, present) {
                    // Surface formats and modes require a queue that supports this surface.
                    if self
                        .api
                        .get_physical_device_surface_formats(device, self.handle)?
                        .is_empty()
                        || self
                            .api
                            .get_physical_device_surface_present_modes(device, self.handle)?
                            .is_empty()
                    {
                        continue;
                    }
                    adapters.push(Adapter {
                        device,
                        graphics,
                        present,
                        software: properties.device_type == vk::PhysicalDeviceType::CPU,
                    });
                }
            }
        }
        adapters.sort_by_key(|a| a.software);
        Ok(adapters)
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe { self.api.destroy_surface(self.handle, None) }
    }
}
