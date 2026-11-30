mod frame;

use super::{Layer, SpritePixel, FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH};
use anyhow::{ensure, Context, Result};
use ash::{vk, Device, Entry, Instance};
use frame::{Upload, FRAME_OFFSET};
use std::{ffi::CStr, io::Cursor, ptr, slice};

const SPIRV: &[u8] = include_bytes!("../../shaders/sprite_blend.spv");
const SCENE_SPIRV: &[u8] = include_bytes!("../../shaders/scene.spv");
const API: u32 = vk::API_VERSION_1_1;

// Keep the loader alive until the instance and all dispatchable children are gone.
struct Driver {
    instance: Instance,
    _entry: Entry,
}

impl Driver {
    fn load() -> Result<Self> {
        unsafe {
            let entry = Entry::load().context("loading the Vulkan loader")?;
            let version = entry
                .try_enumerate_instance_version()?
                .unwrap_or(vk::API_VERSION_1_0);
            ensure!(version >= API, "Vulkan 1.1 loader required");
            let app = vk::ApplicationInfo::default()
                .application_name(c"NSS emulator")
                .api_version(API);
            let instance = entry.create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )?;
            Ok(Self {
                instance,
                _entry: entry,
            })
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        unsafe { self.instance.destroy_instance(None) }
    }
}

/// An offscreen Vulkan 1.1 compute queue for whole frames and native blend verification.
pub struct Vulkan {
    _driver: Driver,
    device: Device,
    queue: vk::Queue,
    name: String,
    memory: vk::PhysicalDeviceMemoryProperties,
    limits: vk::PhysicalDeviceLimits,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    scene_pipeline: vk::Pipeline,
    frame_buffer: Option<HostBuffer>,
    descriptor_pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    commands: vk::CommandPool,
    cmd: vk::CommandBuffer,
}

impl Vulkan {
    pub fn new() -> Result<Self> {
        let driver = Driver::load()?;
        let instance = &driver.instance;
        unsafe {
            let (physical, properties, family) = instance
                .enumerate_physical_devices()?
                .into_iter()
                .find_map(|physical| {
                    let properties = instance.get_physical_device_properties(physical);
                    if properties.api_version < API {
                        return None;
                    }
                    let family = instance
                        .get_physical_device_queue_family_properties(physical)
                        .iter()
                        .position(|q| {
                            q.queue_count > 0 && q.queue_flags.contains(vk::QueueFlags::COMPUTE)
                        })?;
                    Some((physical, properties, family as u32))
                })
                .context("no Vulkan 1.1 physical device with a compute queue")?;
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&[1.0])];
            let memory = instance.get_physical_device_memory_properties(physical);
            let name = CStr::from_ptr(properties.device_name.as_ptr())
                .to_string_lossy()
                .into_owned();
            let device = instance.create_device(
                physical,
                &vk::DeviceCreateInfo::default().queue_create_infos(&queues),
                None,
            )?;
            let queue = device.get_device_queue(family, 0);
            let mut gpu = Self {
                _driver: driver,
                device,
                queue,
                name,
                memory,
                limits: properties.limits,
                set_layout: vk::DescriptorSetLayout::null(),
                layout: vk::PipelineLayout::null(),
                pipeline: vk::Pipeline::null(),
                scene_pipeline: vk::Pipeline::null(),
                frame_buffer: None,
                descriptor_pool: vk::DescriptorPool::null(),
                set: vk::DescriptorSet::null(),
                commands: vk::CommandPool::null(),
                cmd: vk::CommandBuffer::null(),
            };
            gpu.init_pipeline(family)?;
            Ok(gpu)
        }
    }

    fn init_pipeline(&mut self, family: u32) -> Result<()> {
        let device = &self.device;
        let storage = vk::DescriptorType::STORAGE_BUFFER;
        let stage = vk::ShaderStageFlags::COMPUTE;
        // Every created child is either stored immediately for Drop or destroyed
        // before propagating a pipeline creation failure.
        unsafe {
            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(storage)
                .descriptor_count(1)
                .stage_flags(stage)];
            self.set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let layouts = [self.set_layout];
            self.layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts),
                None,
            )?;
            self.pipeline = create_pipeline(device, self.layout, SPIRV)?;
            self.scene_pipeline = create_pipeline(device, self.layout, SCENE_SPIRV)?;
            let sizes = [vk::DescriptorPoolSize {
                ty: storage,
                descriptor_count: 1,
            }];
            self.descriptor_pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )?;
            self.set = device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.descriptor_pool)
                    .set_layouts(&layouts),
            )?[0];
            self.commands = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(family),
                None,
            )?;
            self.cmd = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.commands)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
        }
        Ok(())
    }

    pub fn device_name(&self) -> &str {
        &self.name
    }

    /// Replace each output with the result of its blend. The initial output
    /// words also go through the buffer, so a missing dispatch is observable.
    pub fn blend(&mut self, pixels: &[SpritePixel], output: &mut [u32]) -> Result<()> {
        ensure!(
            pixels.len() == output.len(),
            "pixel and output lengths differ"
        );
        if pixels.is_empty() {
            return Ok(());
        }
        let groups = u32::try_from(pixels.len())?.div_ceil(64);
        ensure!(
            groups <= self.limits.max_compute_work_group_count[0],
            "batch exceeds compute dispatch limit"
        );
        let bytes = (pixels.len() as u64) * 32;
        ensure!(
            bytes <= u64::from(self.limits.max_storage_buffer_range),
            "batch exceeds storage buffer limit"
        );
        let mut records: Vec<_> = pixels
            .iter()
            .zip(output.iter())
            .map(|(p, &v)| p.shader_record(v))
            .collect();
        let buffer = HostBuffer::new(&self.device, &self.memory, bytes)?;
        unsafe {
            ptr::copy_nonoverlapping(records.as_ptr(), buffer.mapped.cast(), records.len());
        }
        self.dispatch(self.pipeline, &buffer, bytes, [groups, 1])?;
        unsafe {
            ptr::copy_nonoverlapping(buffer.mapped.cast(), records.as_mut_ptr(), records.len());
        }
        for (dest, record) in output.iter_mut().zip(records) {
            *dest = record[7];
        }
        Ok(())
    }

    /// Draw ordered back-to-front layers and return a tightly packed, top-down BGRA frame.
    /// The returned pixels are ready for presentation and stay valid while borrowed.
    pub fn compose(&mut self, clear: u32, layers: &[Layer<'_>]) -> Result<&[u8]> {
        let limit = self.limits.max_storage_buffer_range;
        let upload = Upload::new(layers, limit)?;
        if self
            .frame_buffer
            .as_ref()
            .is_none_or(|buffer| buffer.size < upload.bytes)
        {
            let capacity = upload.bytes.next_power_of_two().min(u64::from(limit));
            self.frame_buffer = Some(HostBuffer::new(&self.device, &self.memory, capacity)?);
        }
        let buffer = self.frame_buffer.as_ref().unwrap();
        unsafe { upload.write(clear, buffer.mapped) };
        self.dispatch(
            self.scene_pipeline,
            buffer,
            upload.bytes,
            [FRAME_WIDTH.div_ceil(8), FRAME_HEIGHT.div_ceil(8)],
        )?;
        // Each in-bounds invocation wrote its pixel. dispatch synchronized the queue
        // and host, and this borrow prevents another call from writing the mapping.
        Ok(unsafe { slice::from_raw_parts(buffer.mapped.add(FRAME_OFFSET), FRAME_BYTES) })
    }

    fn dispatch(
        &self,
        pipeline: vk::Pipeline,
        buffer: &HostBuffer,
        bytes: u64,
        groups: [u32; 2],
    ) -> Result<()> {
        // Both paths finish their submission before reusing the descriptor and commands.
        // The mapping covers the allocation, including the last non-coherent atom.
        unsafe {
            if !buffer.coherent {
                self.device.flush_mapped_memory_ranges(&[buffer.range()])?;
            }
            let range = [vk::DescriptorBufferInfo {
                buffer: buffer.handle,
                offset: 0,
                range: bytes,
            }];
            self.device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(self.set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&range)],
                &[],
            );
            self.device
                .reset_command_pool(self.commands, vk::CommandPoolResetFlags::empty())?;
            self.device.begin_command_buffer(
                self.cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            self.device
                .cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
            self.device.cmd_bind_descriptor_sets(
                self.cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.layout,
                0,
                &[self.set],
                &[],
            );
            self.device.cmd_dispatch(self.cmd, groups[0], groups[1], 1);
            let barrier = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)];
            self.device.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &barrier,
                &[],
                &[],
            );
            self.device.end_command_buffer(self.cmd)?;
            let commands = [self.cmd];
            let submits = [vk::SubmitInfo::default().command_buffers(&commands)];
            self.device
                .queue_submit(self.queue, &submits, vk::Fence::null())?;
            self.device.queue_wait_idle(self.queue)?;
            if !buffer.coherent {
                self.device
                    .invalidate_mapped_memory_ranges(&[buffer.range()])?;
            }
        }
        Ok(())
    }
}

fn create_pipeline(
    device: &Device,
    layout: vk::PipelineLayout,
    spirv: &[u8],
) -> Result<vk::Pipeline> {
    let code = ash::util::read_spv(&mut Cursor::new(spirv))?;
    unsafe {
        let shader = device
            .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(shader)
            .name(c"main");
        let info = [vk::ComputePipelineCreateInfo::default()
            .layout(layout)
            .stage(stage)];
        let result = device.create_compute_pipelines(vk::PipelineCache::null(), &info, None);
        device.destroy_shader_module(shader, None);
        Ok(result.map_err(|(partial, error)| {
            for p in partial {
                device.destroy_pipeline(p, None);
            }
            error
        })?[0])
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_command_pool(self.commands, None);
            self.device
                .destroy_descriptor_pool(self.descriptor_pool, None);
            self.frame_buffer.take();
            self.device.destroy_pipeline(self.scene_pipeline, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline_layout(self.layout, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
            self.device.destroy_device(None);
        }
    }
}

struct HostBuffer {
    device: Device,
    size: u64,
    handle: vk::Buffer,
    allocation: vk::DeviceMemory,
    mapped: *mut u8,
    coherent: bool,
}

impl HostBuffer {
    fn new(
        device: &Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        bytes: u64,
    ) -> Result<Self> {
        unsafe {
            let handle = device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(bytes)
                    .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )?;
            let mut buffer = Self {
                device: device.clone(),
                size: bytes,
                handle,
                allocation: vk::DeviceMemory::null(),
                mapped: ptr::null_mut(),
                coherent: false,
            };
            let req = device.get_buffer_memory_requirements(handle);
            let (index, ty) = memory.memory_types[..memory.memory_type_count as usize]
                .iter()
                .enumerate()
                .filter(|(i, t)| {
                    req.memory_type_bits & (1 << i) != 0
                        && t.property_flags
                            .contains(vk::MemoryPropertyFlags::HOST_VISIBLE)
                })
                .max_by_key(|(_, t)| {
                    t.property_flags
                        .contains(vk::MemoryPropertyFlags::HOST_COHERENT)
                })
                .context("no host-visible storage buffer memory")?;
            buffer.coherent = ty
                .property_flags
                .contains(vk::MemoryPropertyFlags::HOST_COHERENT);
            buffer.allocation = device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(index as u32),
                None,
            )?;
            device.bind_buffer_memory(handle, buffer.allocation, 0)?;
            buffer.mapped = device
                .map_memory(
                    buffer.allocation,
                    0,
                    vk::WHOLE_SIZE,
                    vk::MemoryMapFlags::empty(),
                )?
                .cast();
            Ok(buffer)
        }
    }

    fn range(&self) -> vk::MappedMemoryRange<'_> {
        vk::MappedMemoryRange::default()
            .memory(self.allocation)
            .offset(0)
            .size(vk::WHOLE_SIZE)
    }
}

impl Drop for HostBuffer {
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
