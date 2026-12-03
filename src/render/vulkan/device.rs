use super::super::instance::{VulkanInstance, API};
use anyhow::{ensure, Context, Result};
use ash::{vk, Device};
use std::{cmp::Reverse, ffi::CStr, ptr};

/// Explicit memory placement intent for Vulkan buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BufferMemory {
    /// GPU-local storage not mapped on the host.
    DeviceLocal,
    /// Host-visible upload buffer written sequentially by the CPU.
    Upload,
    /// Host-visible readback buffer favoring cached system RAM over uncached WC BAR.
    Readback,
}

/// Shared internal Vulkan device and queue wrapper.
///
/// The queue-family picker prefers `GRAPHICS | COMPUTE` so future offscreen
/// graphics passes can share this device without breaking compute-only adapters.
pub(super) struct VulkanDevice {
    pub(super) device: Device,
    pub(super) queue: vk::Queue,
    pub(super) queue_family: u32,
    pub(super) has_graphics: bool,
    pub(super) name: String,
    pub(super) memory: vk::PhysicalDeviceMemoryProperties,
    pub(super) limits: vk::PhysicalDeviceLimits,
    _driver: VulkanInstance,
}

impl VulkanDevice {
    pub(super) fn new() -> Result<Self> {
        let driver = VulkanInstance::load()?;
        let instance = &driver.instance;
        unsafe {
            let physical_devices = instance.enumerate_physical_devices().context(
                "enumerating Vulkan physical devices; install a Vulkan 1.1 GPU driver (e.g. vulkan-intel, vulkan-radeon, nvidia-utils, or vulkan-swrast)",
            )?;
            let candidates =
                order_compute_devices(physical_devices.into_iter().filter_map(|physical| {
                    let properties = instance.get_physical_device_properties(physical);
                    if properties.api_version < API {
                        return None;
                    }
                    let families = instance.get_physical_device_queue_family_properties(physical);
                    let family = select_queue_family(&families)?;
                    let has_graphics = families[family as usize]
                        .queue_flags
                        .contains(vk::QueueFlags::GRAPHICS);
                    let device_type = properties.device_type;
                    Some(((physical, properties, family, has_graphics), device_type))
                }));
            ensure!(
                !candidates.is_empty(),
                "no Vulkan 1.1 physical device with a compute queue was found; install a Vulkan 1.1 GPU driver (e.g. vulkan-intel, vulkan-radeon, nvidia-utils, or vulkan-swrast)"
            );
            let mut last_error = None;
            for (physical, properties, queue_family, has_graphics) in candidates {
                let queues = [vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(queue_family)
                    .queue_priorities(&[1.0])];
                let device = match instance.create_device(
                    physical,
                    &vk::DeviceCreateInfo::default().queue_create_infos(&queues),
                    None,
                ) {
                    Ok(device) => device,
                    Err(error) => {
                        last_error = Some(error);
                        continue;
                    }
                };
                let memory = instance.get_physical_device_memory_properties(physical);
                let name = CStr::from_ptr(properties.device_name.as_ptr())
                    .to_string_lossy()
                    .into_owned();
                let queue = device.get_device_queue(queue_family, 0);
                return Ok(Self {
                    device,
                    queue,
                    queue_family,
                    has_graphics,
                    name,
                    memory,
                    limits: properties.limits,
                    _driver: driver,
                });
            }
            Err(last_error.unwrap().into())
        }
    }
}

impl Drop for VulkanDevice {
    fn drop(&mut self) {
        unsafe { self.device.destroy_device(None) }
    }
}

/// Prefer a queue family supporting both graphics and compute; fall back to compute-only.
pub(super) fn select_queue_family(families: &[vk::QueueFamilyProperties]) -> Option<u32> {
    let preferred = vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE;
    families
        .iter()
        .enumerate()
        .filter(|(_, q)| q.queue_count > 0 && q.queue_flags.contains(vk::QueueFlags::COMPUTE))
        .max_by_key(|&(index, q)| (q.queue_flags.contains(preferred), Reverse(index)))
        .map(|(index, _)| index as u32)
}

/// Keep loader order among compatible hardware, with CPU drivers as fallback.
pub(super) fn order_compute_devices<T>(
    devices: impl IntoIterator<Item = (T, vk::PhysicalDeviceType)>,
) -> Vec<T> {
    let mut devices: Vec<_> = devices.into_iter().collect();
    devices.sort_by_key(|(_, ty)| *ty == vk::PhysicalDeviceType::CPU);
    devices.into_iter().map(|(device, _)| device).collect()
}

pub(super) fn select_memory_type(
    memory: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    kind: BufferMemory,
) -> Result<(u32, vk::MemoryPropertyFlags)> {
    let count = (memory.memory_type_count as usize).min(memory.memory_types.len());
    let candidates = memory.memory_types[..count]
        .iter()
        .enumerate()
        .filter(|&(index, ty)| {
            type_bits & (1u32 << index) != 0
                && !ty
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::PROTECTED)
        });
    let chosen = match kind {
        BufferMemory::DeviceLocal => candidates.max_by_key(|&(index, ty)| {
            let flags = ty.property_flags;
            (
                flags.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL),
                !flags.contains(vk::MemoryPropertyFlags::HOST_VISIBLE),
                Reverse(index),
            )
        }),
        BufferMemory::Upload => candidates
            .filter(|(_, ty)| {
                ty.property_flags
                    .contains(vk::MemoryPropertyFlags::HOST_VISIBLE)
            })
            .max_by_key(|&(index, ty)| {
                (
                    ty.property_flags
                        .contains(vk::MemoryPropertyFlags::HOST_COHERENT),
                    Reverse(index),
                )
            }),
        BufferMemory::Readback => candidates
            .filter(|(_, ty)| {
                ty.property_flags
                    .contains(vk::MemoryPropertyFlags::HOST_VISIBLE)
            })
            .max_by_key(|&(index, ty)| {
                let flags = ty.property_flags;
                (
                    flags.contains(vk::MemoryPropertyFlags::HOST_CACHED),
                    flags.contains(vk::MemoryPropertyFlags::HOST_COHERENT),
                    Reverse(index),
                )
            }),
    };
    let (index, ty) = chosen.context(match kind {
        BufferMemory::DeviceLocal => "no compatible device buffer memory",
        BufferMemory::Upload | BufferMemory::Readback => "no host-visible buffer memory",
    })?;
    Ok((index as u32, ty.property_flags))
}

pub(super) struct GpuBuffer {
    device: Device,
    pub(super) size: u64,
    pub(super) handle: vk::Buffer,
    allocation: vk::DeviceMemory,
    pub(super) mapped: *mut u8,
    pub(super) coherent: bool,
}

impl GpuBuffer {
    pub(super) fn new(
        dev: &VulkanDevice,
        bytes: u64,
        usage: vk::BufferUsageFlags,
        memory_kind: BufferMemory,
    ) -> Result<Self> {
        ensure!(bytes > 0, "cannot allocate zero-sized Vulkan buffer");
        let device = &dev.device;
        unsafe {
            let handle = device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(bytes)
                    .usage(usage)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )?;
            let mut buffer = Self {
                device: device.clone(),
                size: bytes,
                handle,
                allocation: vk::DeviceMemory::null(),
                mapped: ptr::null_mut(),
                coherent: true,
            };
            let req = device.get_buffer_memory_requirements(handle);
            let (index, flags) =
                select_memory_type(&dev.memory, req.memory_type_bits, memory_kind)?;
            buffer.allocation = device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(index),
                None,
            )?;
            device.bind_buffer_memory(handle, buffer.allocation, 0)?;
            if memory_kind != BufferMemory::DeviceLocal {
                buffer.coherent = flags.contains(vk::MemoryPropertyFlags::HOST_COHERENT);
                buffer.mapped = device
                    .map_memory(
                        buffer.allocation,
                        0,
                        vk::WHOLE_SIZE,
                        vk::MemoryMapFlags::empty(),
                    )?
                    .cast();
            }
            Ok(buffer)
        }
    }

    pub(super) unsafe fn flush(&self) -> Result<()> {
        if !self.mapped.is_null() && !self.coherent {
            unsafe {
                self.device
                    .flush_mapped_memory_ranges(&[self.whole_range()])?;
            }
        }
        Ok(())
    }

    pub(super) unsafe fn invalidate(&self) -> Result<()> {
        if !self.mapped.is_null() && !self.coherent {
            unsafe {
                self.device
                    .invalidate_mapped_memory_ranges(&[self.whole_range()])?;
            }
        }
        Ok(())
    }

    fn whole_range(&self) -> vk::MappedMemoryRange<'_> {
        vk::MappedMemoryRange::default()
            .memory(self.allocation)
            .offset(0)
            .size(vk::WHOLE_SIZE)
    }
}

impl Drop for GpuBuffer {
    fn drop(&mut self) {
        unsafe {
            if !self.mapped.is_null() {
                self.device.unmap_memory(self.allocation);
            }
            self.device.destroy_buffer(self.handle, None);
            self.device.free_memory(self.allocation, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{order_compute_devices, select_memory_type, select_queue_family, BufferMemory};
    use ash::vk;

    fn memory_properties(types: &[vk::MemoryPropertyFlags]) -> vk::PhysicalDeviceMemoryProperties {
        let mut props = vk::PhysicalDeviceMemoryProperties {
            memory_type_count: types.len() as u32,
            ..Default::default()
        };
        for (slot, &flags) in props.memory_types.iter_mut().zip(types) {
            slot.property_flags = flags;
        }
        props
    }

    #[test]
    fn order_compute_devices_prefers_hardware_in_loader_order_and_falls_back_to_cpu() {
        assert_eq!(
            order_compute_devices([
                ("llvmpipe", vk::PhysicalDeviceType::CPU),
                ("igpu", vk::PhysicalDeviceType::INTEGRATED_GPU),
                ("dgpu", vk::PhysicalDeviceType::DISCRETE_GPU),
            ]),
            vec!["igpu", "dgpu", "llvmpipe"]
        );
        assert_eq!(
            order_compute_devices([
                ("dgpu", vk::PhysicalDeviceType::DISCRETE_GPU),
                ("llvmpipe", vk::PhysicalDeviceType::CPU),
                ("igpu", vk::PhysicalDeviceType::INTEGRATED_GPU),
            ]),
            vec!["dgpu", "igpu", "llvmpipe"]
        );
        assert_eq!(
            order_compute_devices([
                ("cpu0", vk::PhysicalDeviceType::CPU),
                ("cpu1", vk::PhysicalDeviceType::CPU),
            ]),
            vec!["cpu0", "cpu1"]
        );
        assert_eq!(order_compute_devices::<&str>([]), Vec::<&str>::new());
    }

    #[test]
    fn select_queue_family_prefers_graphics_and_compute_with_compute_fallback() {
        let compute_only = vk::QueueFamilyProperties::default()
            .queue_count(1)
            .queue_flags(vk::QueueFlags::COMPUTE);
        let graphics_compute = vk::QueueFamilyProperties::default()
            .queue_count(1)
            .queue_flags(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE);
        let empty = vk::QueueFamilyProperties::default()
            .queue_count(0)
            .queue_flags(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE);
        let transfer_only = vk::QueueFamilyProperties::default()
            .queue_count(1)
            .queue_flags(vk::QueueFlags::TRANSFER);

        assert_eq!(
            select_queue_family(&[compute_only, empty, graphics_compute]),
            Some(2)
        );
        assert_eq!(select_queue_family(&[transfer_only, compute_only]), Some(1));
        assert_eq!(select_queue_family(&[transfer_only, empty]), None);
    }

    #[test]
    fn readback_memory_prefers_host_cached_over_uncached_host_coherent() {
        let props = memory_properties(&[
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
            vk::MemoryPropertyFlags::DEVICE_LOCAL
                | vk::MemoryPropertyFlags::HOST_VISIBLE
                | vk::MemoryPropertyFlags::HOST_COHERENT,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED,
        ]);
        let all_bits = 0b1111;

        let (dl_idx, dl_flags) =
            select_memory_type(&props, all_bits, BufferMemory::DeviceLocal).unwrap();
        assert_eq!(dl_idx, 0);
        assert!(dl_flags.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL));
        assert!(!dl_flags.contains(vk::MemoryPropertyFlags::HOST_VISIBLE));

        let (up_idx, up_flags) =
            select_memory_type(&props, all_bits, BufferMemory::Upload).unwrap();
        assert_eq!(up_idx, 1);
        assert!(up_flags.contains(vk::MemoryPropertyFlags::HOST_COHERENT));

        let (rb_idx, rb_flags) =
            select_memory_type(&props, all_bits, BufferMemory::Readback).unwrap();
        assert_eq!(rb_idx, 3);
        assert!(rb_flags.contains(vk::MemoryPropertyFlags::HOST_CACHED));
        assert!(!rb_flags.contains(vk::MemoryPropertyFlags::HOST_COHERENT));

        // When both cached non-coherent and cached coherent exist, prefer cached + coherent.
        let props_with_coherent_cached = memory_properties(&[
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED,
            vk::MemoryPropertyFlags::HOST_VISIBLE
                | vk::MemoryPropertyFlags::HOST_COHERENT
                | vk::MemoryPropertyFlags::HOST_CACHED,
        ]);
        let (rb_idx, rb_flags) =
            select_memory_type(&props_with_coherent_cached, 0b1111, BufferMemory::Readback)
                .unwrap();
        assert_eq!(rb_idx, 3);
        assert!(rb_flags.contains(vk::MemoryPropertyFlags::HOST_CACHED));
        assert!(rb_flags.contains(vk::MemoryPropertyFlags::HOST_COHERENT));

        // Respect type_bits mask: excluding index 3 falls back to non-coherent cached index 2.
        let (rb_idx, _) =
            select_memory_type(&props_with_coherent_cached, 0b0111, BufferMemory::Readback)
                .unwrap();
        assert_eq!(rb_idx, 2);

        // Without any cached type, fall back to HOST_COHERENT.
        let (rb_idx, _) =
            select_memory_type(&props_with_coherent_cached, 0b0011, BufferMemory::Readback)
                .unwrap();
        assert_eq!(rb_idx, 1);

        // No HOST_VISIBLE bit available returns an error.
        assert!(select_memory_type(&props, 0b0001, BufferMemory::Readback).is_err());
    }
}
