mod cube;
mod device;
mod frame;
mod pool;

pub use pool::UploadStats;

use super::{frame::visible_draws, Layer, SpritePixel, FRAME_BYTES};
use anyhow::{ensure, Result};
use ash::{vk, Device};
use cube::CubePass;
use device::{BufferMemory, GpuBuffer, VulkanDevice};
use frame::{Upload, OUTPUT_BYTES};
use pool::{SurfacePool, DEFAULT_POOL_MAX_BYTES};
use std::{io::Cursor, ptr, slice};

const SPIRV: &[u8] = include_bytes!("../../shaders/sprite_blend.spv");
const SCENE_SPIRV: &[u8] = include_bytes!("../../shaders/scene.spv");
const INITIAL_FRAME_DATA_BYTES: u64 = 64 * 1024;
const PLACEHOLDER_BUFFER_BYTES: u64 = 16;

/// An offscreen Vulkan 1.1 compute/graphics queue for whole frames, 3D cubes, and native blends.
pub struct Vulkan {
    blend_set_layout: vk::DescriptorSetLayout,
    blend_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    scene_set_layout: vk::DescriptorSetLayout,
    scene_layout: vk::PipelineLayout,
    scene_pipeline: vk::Pipeline,
    descriptor_pool: vk::DescriptorPool,
    blend_set: vk::DescriptorSet,
    scene_set: vk::DescriptorSet,
    commands: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    // Buffers, passes, and pool drop before `device` so all child handles are freed on a live vk::Device.
    cube_pass: Option<CubePass>,
    pool: SurfacePool,
    output_buffer: GpuBuffer,
    frame_data: GpuBuffer,
    cube_targets: GpuBuffer,
    lens_snapshot: GpuBuffer,
    readback_buffer: GpuBuffer,
    #[cfg(test)]
    fail_after_cube_prepare: bool,
    device: VulkanDevice,
}

impl Vulkan {
    pub fn new() -> Result<Self> {
        Self::with_surface_pool_limit(DEFAULT_POOL_MAX_BYTES)
    }

    /// Create a Vulkan compositor whose persistent surface pool is capped at `max_bytes`
    /// (clamped to the adapter's `maxStorageBufferRange`).
    pub fn with_surface_pool_limit(max_bytes: u64) -> Result<Self> {
        let device = VulkanDevice::new()?;
        let storage_limit = u64::from(device.limits.max_storage_buffer_range);
        ensure!(
            OUTPUT_BYTES <= storage_limit,
            "logical frame exceeds storage buffer limit"
        );
        let output_buffer = GpuBuffer::new(
            &device,
            OUTPUT_BYTES,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
            BufferMemory::DeviceLocal,
        )?;
        let readback_buffer = GpuBuffer::new(
            &device,
            FRAME_BYTES as u64,
            vk::BufferUsageFlags::TRANSFER_DST,
            BufferMemory::Readback,
        )?;
        let frame_data_bytes = INITIAL_FRAME_DATA_BYTES.min(storage_limit);
        let frame_data = GpuBuffer::new(
            &device,
            frame_data_bytes,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            BufferMemory::Upload,
        )?;
        let cube_targets = GpuBuffer::new(
            &device,
            PLACEHOLDER_BUFFER_BYTES,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
            BufferMemory::DeviceLocal,
        )?;
        let lens_snapshot = GpuBuffer::new(
            &device,
            PLACEHOLDER_BUFFER_BYTES,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
            BufferMemory::DeviceLocal,
        )?;
        let cube_pass = if device.has_graphics {
            Some(CubePass::new(&device)?)
        } else {
            None
        };
        let pool = SurfacePool::new(&device, max_bytes)?;
        let mut gpu = Self {
            blend_set_layout: vk::DescriptorSetLayout::null(),
            blend_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            scene_set_layout: vk::DescriptorSetLayout::null(),
            scene_layout: vk::PipelineLayout::null(),
            scene_pipeline: vk::Pipeline::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            blend_set: vk::DescriptorSet::null(),
            scene_set: vk::DescriptorSet::null(),
            commands: vk::CommandPool::null(),
            cmd: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            cube_pass,
            pool,
            output_buffer,
            frame_data,
            cube_targets,
            lens_snapshot,
            readback_buffer,
            #[cfg(test)]
            fail_after_cube_prepare: false,
            device,
        };
        gpu.init_pipelines()?;
        Ok(gpu)
    }

    fn init_pipelines(&mut self) -> Result<()> {
        let device = &self.device.device;
        let storage = vk::DescriptorType::STORAGE_BUFFER;
        let stage = vk::ShaderStageFlags::COMPUTE;
        // Every created child is stored immediately for Drop or destroyed before returning.
        unsafe {
            let blend_bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(storage)
                .descriptor_count(1)
                .stage_flags(stage)];
            self.blend_set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&blend_bindings),
                None,
            )?;
            let blend_layouts = [self.blend_set_layout];
            self.blend_layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&blend_layouts),
                None,
            )?;
            self.pipeline = create_pipeline(device, self.blend_layout, SPIRV)?;

            let scene_bindings = [0u32, 1, 2, 3, 4].map(|binding| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(binding)
                    .descriptor_type(storage)
                    .descriptor_count(1)
                    .stage_flags(stage)
            });
            self.scene_set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&scene_bindings),
                None,
            )?;
            let scene_layouts = [self.scene_set_layout];
            let push = [vk::PushConstantRange::default().stage_flags(stage).size(12)];
            self.scene_layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&scene_layouts)
                    .push_constant_ranges(&push),
                None,
            )?;
            self.scene_pipeline = create_pipeline(device, self.scene_layout, SCENE_SPIRV)?;

            let sizes = [vk::DescriptorPoolSize {
                ty: storage,
                descriptor_count: 6,
            }];
            self.descriptor_pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(2)
                    .pool_sizes(&sizes),
                None,
            )?;
            let set_layouts = [self.blend_set_layout, self.scene_set_layout];
            let sets = device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.descriptor_pool)
                    .set_layouts(&set_layouts),
            )?;
            self.blend_set = sets[0];
            self.scene_set = sets[1];
            self.bind_scene_buffer(0, self.output_buffer.handle, self.output_buffer.size);
            self.bind_scene_buffer(1, self.frame_data.handle, self.frame_data.size);
            self.bind_scene_buffer(2, self.pool.buffer_handle(), self.pool.buffer_size());
            self.bind_scene_buffer(3, self.cube_targets.handle, self.cube_targets.size);
            self.bind_scene_buffer(4, self.lens_snapshot.handle, self.lens_snapshot.size);

            self.commands = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(self.device.queue_family),
                None,
            )?;
            self.cmd = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.commands)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            self.fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
        }
        Ok(())
    }

    fn bind_scene_buffer(&self, binding: u32, buffer: vk::Buffer, range: u64) {
        let info = [vk::DescriptorBufferInfo {
            buffer,
            offset: 0,
            range,
        }];
        unsafe {
            self.device.device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(self.scene_set)
                    .dst_binding(binding)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&info)],
                &[],
            );
        }
    }

    pub fn device_name(&self) -> &str {
        &self.device.name
    }

    pub fn max_texture_size(&self) -> u32 {
        self.device.limits.max_image_dimension2_d
    }

    pub fn has_graphics_cube_pass(&self) -> bool {
        self.cube_pass.is_some()
    }

    /// Disable the Vulkan 1.1 graphics cube pass so subsequent `compose` calls exercise the
    /// compute-only CPU cube fallback path (`render_cube_cpu` → `scene.comp`).
    pub fn disable_cube_pass(&mut self) {
        self.cube_pass = None;
    }

    pub fn upload_stats(&self) -> UploadStats {
        self.pool.upload_stats()
    }

    /// Current GPU backing capacity of the persistent `SurfacePool` buffer in bytes.
    pub fn surface_pool_capacity_bytes(&self) -> u64 {
        self.pool.buffer_size()
    }

    /// Configured upper bound of the persistent `SurfacePool` buffer in bytes.
    pub fn surface_pool_max_bytes(&self) -> u64 {
        self.pool.max_bytes()
    }

    /// Number of persistent 3D cube face `VkImage`s currently cached in `CubePass`.
    pub fn cube_cached_faces(&self) -> usize {
        self.cube_pass
            .as_ref()
            .map_or(0, CubePass::cached_face_count)
    }

    /// Evict cached GPU surfaces, 3D cube faces, and transient upload buffers while keeping
    /// pipelines and descriptors alive (safe between `compose` calls, e.g. on guest `Reset()`).
    pub fn clear_caches(&mut self) {
        self.pool.clear_caches();
        if let Some(cube_pass) = self.cube_pass.as_mut() {
            cube_pass.clear_caches();
        }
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
            groups <= self.device.limits.max_compute_work_group_count[0],
            "batch exceeds compute dispatch limit"
        );
        let bytes = (pixels.len() as u64) * 32;
        ensure!(
            bytes <= u64::from(self.device.limits.max_storage_buffer_range),
            "batch exceeds storage buffer limit"
        );
        let mut records: Vec<_> = pixels
            .iter()
            .zip(output.iter())
            .map(|(p, &v)| p.shader_record(v))
            .collect();
        let buffer = GpuBuffer::new(
            &self.device,
            bytes,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            BufferMemory::Readback,
        )?;
        unsafe {
            ptr::copy_nonoverlapping(records.as_ptr(), buffer.mapped.cast(), records.len());
            buffer.flush()?;
            let range = [vk::DescriptorBufferInfo {
                buffer: buffer.handle,
                offset: 0,
                range: bytes,
            }];
            self.device.device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(self.blend_set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&range)],
                &[],
            );
        }
        let pipeline = self.pipeline;
        let layout = self.blend_layout;
        let set = self.blend_set;
        self.submit_and_wait(|device, cmd| unsafe {
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                layout,
                0,
                &[set],
                &[],
            );
            device.cmd_dispatch(cmd, groups, 1, 1);
            let barrier = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)];
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &barrier,
                &[],
                &[],
            );
        })?;
        unsafe {
            buffer.invalidate()?;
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
        let draws = visible_draws(layers)?;
        let limit = self.device.limits.max_storage_buffer_range;
        let (frame_index, had_resident) = self.pool.begin_frame();
        if let Err(error) = self.compose_inner(clear, draws, limit, frame_index, had_resident) {
            self.pool.reset_resident_state();
            if let Some(cube_pass) = self.cube_pass.as_mut() {
                cube_pass.reset_cached_faces();
            }
            return Err(error);
        }
        // The submission fence signaled and host readback memory was invalidated, while this
        // borrow keeps the caller from mutating the fixed readback buffer until released.
        Ok(unsafe { slice::from_raw_parts(self.readback_buffer.mapped, FRAME_BYTES) })
    }

    fn compose_inner(
        &mut self,
        clear: u32,
        draws: Vec<super::frame::Draw<'_>>,
        limit: u32,
        frame_index: u64,
        had_resident: bool,
    ) -> Result<()> {
        let use_gpu_cube = self.cube_pass.is_some();
        let upload = Upload::new(draws, limit, &mut self.pool, frame_index, use_gpu_cube)?;
        if self.frame_data.size < upload.frame_data_bytes {
            let capacity = upload
                .frame_data_bytes
                .next_power_of_two()
                .min(u64::from(limit));
            self.frame_data = GpuBuffer::new(
                &self.device,
                capacity,
                vk::BufferUsageFlags::STORAGE_BUFFER,
                BufferMemory::Upload,
            )?;
            self.bind_scene_buffer(1, self.frame_data.handle, self.frame_data.size);
        }
        unsafe {
            upload.write(clear, self.frame_data.mapped);
            self.frame_data.flush()?;
        }
        if self.cube_pass.is_some() && !upload.cubes.is_empty() {
            let needed = (upload.cubes.len() as u64) * (FRAME_BYTES as u64);
            ensure!(
                needed <= u64::from(limit),
                "cube targets exceed storage buffer limit"
            );
            if self.cube_targets.size < needed {
                self.cube_targets = GpuBuffer::new(
                    &self.device,
                    needed,
                    vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                    BufferMemory::DeviceLocal,
                )?;
                self.bind_scene_buffer(3, self.cube_targets.handle, self.cube_targets.size);
            }
        }
        let prepared_cubes = if let Some(cube_pass) = self.cube_pass.as_mut() {
            if !upload.cubes.is_empty() {
                Some(cube_pass.prepare(&self.device, &upload.cubes, frame_index)?)
            } else {
                None
            }
        } else {
            None
        };
        #[cfg(test)]
        if std::mem::take(&mut self.fail_after_cube_prepare) {
            anyhow::bail!("injected post-prepare compose failure");
        }
        if upload.has_lens && self.lens_snapshot.size < FRAME_BYTES as u64 {
            self.lens_snapshot = GpuBuffer::new(
                &self.device,
                FRAME_BYTES as u64,
                vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                BufferMemory::DeviceLocal,
            )?;
            self.bind_scene_buffer(4, self.lens_snapshot.handle, self.lens_snapshot.size);
        }
        let transfer = self
            .pool
            .prepare_gpu(&self.device, &upload.pool_copies, had_resident)?;
        if transfer.descriptor_updated {
            self.bind_scene_buffer(2, self.pool.buffer_handle(), self.pool.buffer_size());
        }
        let pool_buffer = self.pool.buffer_handle();
        let output_buffer = self.output_buffer.handle;
        let cube_targets_buffer = self.cube_targets.handle;
        let lens_snapshot_buffer = self.lens_snapshot.handle;
        let readback_buffer = self.readback_buffer.handle;
        let scene_pipeline = self.scene_pipeline;
        let scene_layout = self.scene_layout;
        let scene_set = self.scene_set;
        let cube_pass_ref = self.cube_pass.as_ref();
        self.submit_and_wait(|device, cmd| unsafe {
            if let (Some(cube_pass), Some(prepared)) = (cube_pass_ref, prepared_cubes.as_ref()) {
                cube_pass.record(cmd, prepared, cube_targets_buffer);
            }
            if let Some((old_buffer, old_bytes)) = transfer.resize_copy {
                device.cmd_copy_buffer(
                    cmd,
                    old_buffer,
                    pool_buffer,
                    &[vk::BufferCopy {
                        src_offset: 0,
                        dst_offset: 0,
                        size: old_bytes,
                    }],
                );
                if !transfer.staging_regions.is_empty() {
                    let barrier = [vk::MemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)];
                    device.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &barrier,
                        &[],
                        &[],
                    );
                }
            }
            if !transfer.staging_regions.is_empty() {
                device.cmd_copy_buffer(
                    cmd,
                    transfer.staging_buffer,
                    pool_buffer,
                    &transfer.staging_regions,
                );
            }
            if transfer.needs_barrier() {
                let barrier = [vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)];
                device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &barrier,
                    &[],
                    &[],
                );
            }
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, scene_pipeline);
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                scene_layout,
                0,
                &[scene_set],
                &[],
            );
            upload.dispatch(
                device,
                cmd,
                scene_layout,
                output_buffer,
                lens_snapshot_buffer,
            );
            let copy_barrier = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &copy_barrier,
                &[],
                &[],
            );
            device.cmd_copy_buffer(
                cmd,
                output_buffer,
                readback_buffer,
                &[vk::BufferCopy {
                    src_offset: 0,
                    dst_offset: 0,
                    size: FRAME_BYTES as u64,
                }],
            );
            let host_barrier = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)];
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &host_barrier,
                &[],
                &[],
            );
        })?;
        // Retired pool buffer and cube face handles are safe to free once the fence has signaled.
        drop(prepared_cubes);
        drop(transfer);
        unsafe {
            self.readback_buffer.invalidate()?;
        }
        self.pool.record_ephemeral_uploads(upload.ephemeral_count());
        Ok(())
    }

    fn submit_and_wait(&self, record: impl FnOnce(&Device, vk::CommandBuffer)) -> Result<()> {
        let device = &self.device.device;
        unsafe {
            device.reset_command_pool(self.commands, vk::CommandPoolResetFlags::empty())?;
            device.begin_command_buffer(
                self.cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            record(device, self.cmd);
            device.end_command_buffer(self.cmd)?;
            // Defensive reset (valid no-op when unsignaled) in case a previous reset_fences failed.
            device.reset_fences(&[self.fence])?;
            let commands = [self.cmd];
            let submits = [vk::SubmitInfo::default().command_buffers(&commands)];
            device.queue_submit(self.device.queue, &submits, self.fence)?;
            let wait = device.wait_for_fences(&[self.fence], true, u64::MAX);
            if wait.is_ok() {
                device.reset_fences(&[self.fence])?;
            } else if device.device_wait_idle().is_ok() {
                // Ensure in-flight command buffers finish before callers drop staging/retired/cached resources.
                let _ = device.reset_fences(&[self.fence]);
            }
            wait?;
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
        let device = &self.device.device;
        unsafe {
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.commands, None);
            device.destroy_descriptor_pool(self.descriptor_pool, None);
            device.destroy_pipeline(self.scene_pipeline, None);
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.scene_layout, None);
            device.destroy_pipeline_layout(self.blend_layout, None);
            device.destroy_descriptor_set_layout(self.scene_set_layout, None);
            device.destroy_descriptor_set_layout(self.blend_set_layout, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{SurfaceId, SurfaceKey};
    use crate::render::{BlendMode, CubeFace, CubeSpec, Rect, Surface, FRAME_HEIGHT, FRAME_WIDTH};

    #[test]
    #[ignore = "requires a Vulkan 1.1 compute device"]
    fn compose_error_resets_cube_pass_cached_faces_and_recovers_on_next_frame() -> Result<()> {
        let mut gpu = Vulkan::new()?;
        if !gpu.has_graphics_cube_pass() {
            return Ok(());
        }
        let face_pixels: Vec<Vec<u8>> = (0..6u8)
            .map(|fi| {
                [
                    fi.wrapping_mul(40),
                    255 - fi.wrapping_mul(30),
                    64 + fi.wrapping_mul(25),
                    255,
                ]
                .repeat(8 * 8)
            })
            .collect();
        let make_cube_layer = |base_id: u64| Layer {
            surface: Surface::Cube(CubeSpec {
                faces: std::array::from_fn(|fi| CubeFace {
                    pixels: &face_pixels[fi],
                    size: 8,
                    stride: 32,
                    key: Some(SurfaceKey {
                        id: SurfaceId(base_id + fi as u64),
                        revision: 1,
                    }),
                }),
                pos: [0, 0, 0],
                rot_deg: [15.0, 30.0, 0.0],
                scale: [1000, 1000, 1000],
                fov_deg: 60,
            }),
            destination: Rect {
                x: 0,
                y: 0,
                width: FRAME_WIDTH,
                height: FRAME_HEIGHT,
            },
            clip: None,
            has_alpha: false,
            opacity: 255,
            mode: BlendMode::Normal,
            smoothing: false,
            mask: None,
            transition: None,
        };

        // Frame 1 succeeds and caches 6 persistent cube faces.
        let frame1 = gpu.compose(0xFF00_0000, &[make_cube_layer(1)])?.to_vec();
        assert_eq!(gpu.cube_pass.as_ref().unwrap().cached_face_count(), 6);

        // Frame 2 reuses those 6 faces (keeping them hot) and overflows MAX_CACHED_FACES (18)
        // with 3 additional distinct cubes (24 faces total), forcing compose_inner to fail.
        let overflow_layers = [
            make_cube_layer(1),
            make_cube_layer(100),
            make_cube_layer(200),
            make_cube_layer(300),
        ];
        assert!(gpu.compose(0xFF00_0000, &overflow_layers).is_err());
        assert_eq!(gpu.cube_pass.as_ref().unwrap().cached_face_count(), 0);
        assert_eq!(gpu.upload_stats().resident_surfaces, 0);

        // Frame 3 re-uploads cleanly and reproduces Frame 1 bit-for-bit.
        let frame3 = gpu.compose(0xFF00_0000, &[make_cube_layer(1)])?.to_vec();
        assert_eq!(gpu.cube_pass.as_ref().unwrap().cached_face_count(), 6);
        assert_eq!(frame1, frame3);
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan 1.1 compute device"]
    fn same_frame_conflicting_cube_face_revision_does_not_clobber_or_hazard() -> Result<()> {
        let mut gpu = Vulkan::new()?;
        if !gpu.has_graphics_cube_pass() {
            return Ok(());
        }
        let red_pixels = [0u8, 0, 255, 255].repeat(8 * 8);
        let blue_pixels = [255u8, 0, 0, 255].repeat(8 * 8);
        let shared_id = SurfaceId(9001);
        fn make_cube<'a>(pixels: &'a [u8], id: SurfaceId, revision: u64, dest: Rect) -> Layer<'a> {
            Layer {
                surface: Surface::Cube(CubeSpec {
                    faces: std::array::from_fn(|_| CubeFace {
                        pixels,
                        size: 8,
                        stride: 32,
                        key: Some(SurfaceKey { id, revision }),
                    }),
                    pos: [0, 0, 0],
                    rot_deg: [0.0, 0.0, 0.0],
                    scale: [1000, 1000, 1000],
                    fov_deg: 60,
                }),
                destination: dest,
                clip: None,
                has_alpha: false,
                opacity: 255,
                mode: BlendMode::Normal,
                smoothing: false,
                mask: None,
                transition: None,
            }
        }
        let layers = [
            make_cube(
                &red_pixels,
                shared_id,
                1,
                Rect {
                    x: 0,
                    y: 0,
                    width: 400,
                    height: 600,
                },
            ),
            make_cube(
                &blue_pixels,
                shared_id,
                2,
                Rect {
                    x: 400,
                    y: 0,
                    width: 400,
                    height: 600,
                },
            ),
        ];
        let mut cpu = vec![0u8; FRAME_BYTES];
        crate::render::compose_cpu(0xFF00_0000, &layers, &mut cpu)?;
        let vk = gpu.compose(0xFF00_0000, &layers)?;
        let max_diff = cpu
            .iter()
            .zip(vk)
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap_or(0);
        assert!(
            max_diff <= 1,
            "same-frame conflicting cube face revision clobbered output (max_diff={max_diff})"
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan 1.1 compute device"]
    fn post_prepare_compose_error_evicts_undefined_faces_and_bumped_revisions() -> Result<()> {
        let mut gpu = Vulkan::new()?;
        if !gpu.has_graphics_cube_pass() {
            return Ok(());
        }
        let pixels_v1 = [20u8, 40, 220, 255].repeat(8 * 8);
        let pixels_v2 = [40u8, 220, 40, 255].repeat(8 * 8);
        let pixels_new = [220u8, 180, 20, 255].repeat(8 * 8);
        let bg_pixels = [16u8, 32, 64, 255].repeat(16 * 16);
        fn make_cube<'a>(pixels: &'a [u8], base_id: u64, revision: u64, dest: Rect) -> Layer<'a> {
            Layer {
                surface: Surface::Cube(CubeSpec {
                    faces: std::array::from_fn(|fi| CubeFace {
                        pixels,
                        size: 8,
                        stride: 32,
                        key: Some(SurfaceKey {
                            id: SurfaceId(base_id + fi as u64),
                            revision,
                        }),
                    }),
                    pos: [0, 0, 0],
                    rot_deg: [10.0, 20.0, 0.0],
                    scale: [1000, 1000, 1000],
                    fov_deg: 60,
                }),
                destination: dest,
                clip: None,
                has_alpha: false,
                opacity: 255,
                mode: BlendMode::Normal,
                smoothing: false,
                mask: None,
                transition: None,
            }
        }
        let bg_layer = Layer {
            surface: Surface::Bgra {
                pixels: &bg_pixels,
                width: 16,
                height: 16,
                stride: 64,
                key: Some(SurfaceKey {
                    id: SurfaceId(7000),
                    revision: 1,
                }),
            },
            destination: Rect {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
            },
            clip: None,
            has_alpha: false,
            opacity: 255,
            mode: BlendMode::Normal,
            smoothing: false,
            mask: None,
            transition: None,
        };
        let left = Rect {
            x: 0,
            y: 0,
            width: 400,
            height: 600,
        };
        let right = Rect {
            x: 400,
            y: 0,
            width: 400,
            height: 600,
        };

        // Frame 1 succeeds: caches 6 persistent cube faces (rev 1) + 1 SurfacePool entry.
        let frame1 = gpu
            .compose(
                0xFF00_0000,
                &[bg_layer, make_cube(&pixels_v1, 8000, 1, left)],
            )?
            .to_vec();
        assert_eq!(gpu.cube_pass.as_ref().unwrap().cached_face_count(), 6);
        assert_eq!(gpu.upload_stats().resident_surfaces, 1);

        // Frame 2: `cube_pass.prepare(...)` SUCCEEDS — bumping rev 1 -> rev 2 on faces 8000..8006
        // AND inserting 6 brand-new UNDEFINED-layout faces 8100..8106 — then compose_inner fails
        // strictly *after* prepare (modeling lens_snapshot / prepare_gpu / submit_and_wait Err).
        let frame2_layers = [
            bg_layer,
            make_cube(&pixels_v2, 8000, 2, left),
            make_cube(&pixels_new, 8100, 1, right),
        ];
        gpu.fail_after_cube_prepare = true;
        assert!(gpu.compose(0xFF00_0000, &frame2_layers).is_err());
        assert_eq!(gpu.cube_pass.as_ref().unwrap().cached_face_count(), 0);
        assert_eq!(gpu.upload_stats().resident_surfaces, 0);

        // Frame 3 re-submits Frame 2's layers cleanly: both bumped rev 2 faces and newly created
        // faces must be uploaded (zero UNDEFINED-layout sampling or stale rev 1 pixels).
        let mut cpu = vec![0u8; FRAME_BYTES];
        crate::render::compose_cpu(0xFF00_0000, &frame2_layers, &mut cpu)?;
        let frame3 = gpu.compose(0xFF00_0000, &frame2_layers)?.to_vec();
        assert_eq!(gpu.cube_pass.as_ref().unwrap().cached_face_count(), 12);
        assert_eq!(gpu.upload_stats().resident_surfaces, 1);
        assert_ne!(frame1, frame3);
        let max_diff = cpu
            .iter()
            .zip(&frame3)
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap_or(0);
        assert!(
            max_diff <= 1,
            "post-prepare recovery mismatch vs CPU (max_diff={max_diff})"
        );
        Ok(())
    }
}
