use anyhow::{ensure, Context, Result};
use ash::{vk, Entry, Instance};
use std::ffi::CString;

pub(crate) const API: u32 = vk::API_VERSION_1_1;

/// Keeps the entry and its dispatch table available until instance destruction.
pub(crate) struct VulkanInstance {
    pub(crate) instance: Instance,
    pub(crate) entry: Entry,
}

impl VulkanInstance {
    pub(crate) fn load() -> Result<Self> {
        let entry = unsafe { Entry::load() }.context(
            "loading the Vulkan loader (libvulkan.so.1); install vulkan-icd-loader and a Vulkan 1.1 GPU driver",
        )?;
        Self::new(entry, &[])
    }

    pub(crate) fn new(entry: Entry, extensions: &[CString]) -> Result<Self> {
        let extension_names: Vec<_> = extensions.iter().map(|name| name.as_ptr()).collect();
        unsafe {
            let version = entry
                .try_enumerate_instance_version()?
                .unwrap_or(vk::API_VERSION_1_0);
            ensure!(
                version >= API,
                "Vulkan 1.1 loader required (found {}.{}.{}); update your Vulkan ICD loader and GPU driver",
                vk::api_version_major(version),
                vk::api_version_minor(version),
                vk::api_version_patch(version),
            );
            let app = vk::ApplicationInfo::default()
                .application_name(c"Chaos Interpreter")
                .api_version(API);
            let info = vk::InstanceCreateInfo::default()
                .application_info(&app)
                .enabled_extension_names(&extension_names);
            let instance = entry.create_instance(&info, None).context(
                "creating a Vulkan 1.1 instance; verify a Vulkan 1.1 GPU driver is installed (e.g. vulkan-intel, vulkan-radeon, nvidia-utils, or vulkan-swrast) and VK_ICD_FILENAMES/VK_DRIVER_FILES is valid",
            )?;
            Ok(Self { instance, entry })
        }
    }
}

impl Drop for VulkanInstance {
    fn drop(&mut self) {
        unsafe { self.instance.destroy_instance(None) }
    }
}
