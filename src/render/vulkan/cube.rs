//! Offscreen Vulkan 1.1 graphics pass for 3D `CreateCube` rooms (`0x445030`).
//!
//! Caches square BGRA face `VkImage`s keyed by `SurfaceId`/`revision`, renders the 6 cube
//! triangle strips with hardware bilinear filtering (`VK_FILTER_LINEAR`) into an `800 × 600`
//! `B8G8R8A8_UNORM` offscreen render target, and copies each cube directly into a GPU storage
//! buffer read by `scene.comp` with zero CPU readback.

use super::super::{
    cube::{cube_face_strips, cube_view_proj, CubeFace, CubeSpec, CubeVertex},
    SurfaceId, FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH,
};
use super::device::{select_memory_type, BufferMemory, GpuBuffer, VulkanDevice};
use anyhow::{ensure, Result};
use ash::{vk, Device};
use std::{collections::HashMap, io::Cursor, mem, ptr};

const CUBE_VERT_SPIRV: &[u8] = include_bytes!("../../../shaders/cube.vert.spv");
const CUBE_FRAG_SPIRV: &[u8] = include_bytes!("../../../shaders/cube.frag.spv");

/// Maximum cached persistent cube face textures (3 complete 6-face rooms).
const MAX_CACHED_FACES: usize = 18;
/// Additional descriptor sets reserved for ephemeral (`key: None`) cube faces in a single frame.
const MAX_EPHEMERAL_FACES: usize = 12;

struct FaceImage {
    device: Device,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    set: vk::DescriptorSet,
    pool: vk::DescriptorPool,
    size: u32,
    revision: u64,
    last_used: u64,
}

impl FaceImage {
    fn new(
        dev: &VulkanDevice,
        size: u32,
        revision: u64,
        last_used: u64,
        pool: vk::DescriptorPool,
        set_layout: vk::DescriptorSetLayout,
        sampler: vk::Sampler,
    ) -> Result<Self> {
        let device = &dev.device;
        unsafe {
            let image = device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::B8G8R8A8_UNORM)
                    .extent(vk::Extent3D {
                        width: size,
                        height: size,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            let req = device.get_image_memory_requirements(image);
            let (mem_idx, _) = match select_memory_type(
                &dev.memory,
                req.memory_type_bits,
                BufferMemory::DeviceLocal,
            ) {
                Ok(v) => v,
                Err(e) => {
                    device.destroy_image(image, None);
                    return Err(e);
                }
            };
            let memory = match device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_idx),
                None,
            ) {
                Ok(m) => m,
                Err(e) => {
                    device.destroy_image(image, None);
                    return Err(e.into());
                }
            };
            if let Err(e) = device.bind_image_memory(image, memory, 0) {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
                return Err(e.into());
            }
            let view = match device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::B8G8R8A8_UNORM)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            ) {
                Ok(v) => v,
                Err(e) => {
                    device.destroy_image(image, None);
                    device.free_memory(memory, None);
                    return Err(e.into());
                }
            };
            let set_layouts = [set_layout];
            let set = match device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool)
                    .set_layouts(&set_layouts),
            ) {
                Ok(sets) => sets[0],
                Err(e) => {
                    device.destroy_image_view(view, None);
                    device.destroy_image(image, None);
                    device.free_memory(memory, None);
                    return Err(e.into());
                }
            };
            let img_info = [vk::DescriptorImageInfo {
                sampler,
                image_view: view,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&img_info)],
                &[],
            );
            Ok(Self {
                device: device.clone(),
                image,
                memory,
                view,
                set,
                pool,
                size,
                revision,
                last_used,
            })
        }
    }
}

impl Drop for FaceImage {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.free_descriptor_sets(self.pool, &[self.set]);
            self.device.destroy_image_view(self.view, None);
            self.device.destroy_image(self.image, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

struct PendingFaceUpload {
    image: vk::Image,
    size: u32,
    staging_offset: u64,
}

struct PlannedCube {
    vp: [[f32; 4]; 4],
    face_sets: [vk::DescriptorSet; 6],
    vertex_offset_bytes: u64,
    dst_buffer_offset: u64,
}

pub(super) struct PreparedCubes {
    uploads: Vec<PendingFaceUpload>,
    cubes: Vec<PlannedCube>,
    staging_buffer: vk::Buffer,
    vertex_buffer: vk::Buffer,
    /// Temporary `FaceImage`s kept alive until the submitted frame finishes.
    _ephemeral_faces: Vec<FaceImage>,
}

impl PreparedCubes {
    pub(super) fn is_empty(&self) -> bool {
        self.cubes.is_empty()
    }
}

pub(super) struct CubePass {
    device: Device,
    target_image: vk::Image,
    target_memory: vk::DeviceMemory,
    target_view: vk::ImageView,
    render_pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    descriptor_pool: vk::DescriptorPool,
    cached_faces: HashMap<SurfaceId, FaceImage>,
    staging: Option<GpuBuffer>,
    vertices: Option<GpuBuffer>,
}

impl CubePass {
    pub(super) fn new(dev: &VulkanDevice) -> Result<Self> {
        let mut pass = Self {
            device: dev.device.clone(),
            target_image: vk::Image::null(),
            target_memory: vk::DeviceMemory::null(),
            target_view: vk::ImageView::null(),
            render_pass: vk::RenderPass::null(),
            framebuffer: vk::Framebuffer::null(),
            sampler: vk::Sampler::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            cached_faces: HashMap::new(),
            staging: None,
            vertices: None,
        };
        // Store each created handle onto `pass` immediately so `Drop` frees every resource
        // allocated prior to any early error return.
        pass.init(dev)?;
        Ok(pass)
    }

    fn init(&mut self, dev: &VulkanDevice) -> Result<()> {
        let device = &dev.device;
        unsafe {
            self.target_image = device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::B8G8R8A8_UNORM)
                    .extent(vk::Extent3D {
                        width: FRAME_WIDTH,
                        height: FRAME_HEIGHT,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(
                        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                    )
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            let req = device.get_image_memory_requirements(self.target_image);
            let (mem_idx, _) =
                select_memory_type(&dev.memory, req.memory_type_bits, BufferMemory::DeviceLocal)?;
            self.target_memory = device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_idx),
                None,
            )?;
            device.bind_image_memory(self.target_image, self.target_memory, 0)?;
            self.target_view = device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(self.target_image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::B8G8R8A8_UNORM)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )?;

            let attachments = [vk::AttachmentDescription::default()
                .format(vk::Format::B8G8R8A8_UNORM)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)];
            let color_ref = [vk::AttachmentReference {
                attachment: 0,
                layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            }];
            let subpasses = [vk::SubpassDescription::default()
                .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                .color_attachments(&color_ref)];
            let deps = [vk::SubpassDependency::default()
                .src_subpass(0)
                .dst_subpass(vk::SUBPASS_EXTERNAL)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags::TRANSFER)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
            self.render_pass = device.create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&attachments)
                    .subpasses(&subpasses)
                    .dependencies(&deps),
                None,
            )?;
            let fb_views = [self.target_view];
            self.framebuffer = device.create_framebuffer(
                &vk::FramebufferCreateInfo::default()
                    .render_pass(self.render_pass)
                    .attachments(&fb_views)
                    .width(FRAME_WIDTH)
                    .height(FRAME_HEIGHT)
                    .layers(1),
                None,
            )?;

            self.sampler = device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;

            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
            self.set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let set_layouts = [self.set_layout];
            let push_ranges = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::VERTEX)
                .size(64)];
            self.pipeline_layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&push_ranges),
                None,
            )?;

            let vert_words = ash::util::read_spv(&mut Cursor::new(CUBE_VERT_SPIRV))?;
            let frag_words = ash::util::read_spv(&mut Cursor::new(CUBE_FRAG_SPIRV))?;
            let vert_mod = device.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(&vert_words),
                None,
            )?;
            let frag_mod = match device.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(&frag_words),
                None,
            ) {
                Ok(m) => m,
                Err(e) => {
                    device.destroy_shader_module(vert_mod, None);
                    return Err(e.into());
                }
            };
            let entry = c"main";
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(vert_mod)
                    .name(entry),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(frag_mod)
                    .name(entry),
            ];
            let v_bindings = [vk::VertexInputBindingDescription {
                binding: 0,
                stride: mem::size_of::<CubeVertex>() as u32,
                input_rate: vk::VertexInputRate::VERTEX,
            }];
            let v_attrs = [
                vk::VertexInputAttributeDescription {
                    location: 0,
                    binding: 0,
                    format: vk::Format::R32G32B32_SFLOAT,
                    offset: 0,
                },
                vk::VertexInputAttributeDescription {
                    location: 1,
                    binding: 0,
                    format: vk::Format::R32G32_SFLOAT,
                    offset: 12,
                },
            ];
            let vertex_input = vk::PipelineVertexInputStateCreateInfo::default()
                .vertex_binding_descriptions(&v_bindings)
                .vertex_attribute_descriptions(&v_attrs);
            let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
                .topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
            let viewports = [vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: FRAME_WIDTH as f32,
                height: FRAME_HEIGHT as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }];
            let scissors = [vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D {
                    width: FRAME_WIDTH,
                    height: FRAME_HEIGHT,
                },
            }];
            let viewport_state = vk::PipelineViewportStateCreateInfo::default()
                .viewports(&viewports)
                .scissors(&scissors);
            let rasterizer = vk::PipelineRasterizationStateCreateInfo::default()
                .polygon_mode(vk::PolygonMode::FILL)
                .cull_mode(vk::CullModeFlags::BACK)
                .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
                .line_width(1.0);
            let multisample = vk::PipelineMultisampleStateCreateInfo::default()
                .rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let blend_attachments = [vk::PipelineColorBlendAttachmentState::default()
                .color_write_mask(vk::ColorComponentFlags::RGBA)
                .blend_enable(false)];
            let color_blend =
                vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
            let pipeline_res = device.create_graphics_pipelines(
                vk::PipelineCache::null(),
                &[vk::GraphicsPipelineCreateInfo::default()
                    .stages(&stages)
                    .vertex_input_state(&vertex_input)
                    .input_assembly_state(&input_assembly)
                    .viewport_state(&viewport_state)
                    .rasterization_state(&rasterizer)
                    .multisample_state(&multisample)
                    .color_blend_state(&color_blend)
                    .layout(self.pipeline_layout)
                    .render_pass(self.render_pass)
                    .subpass(0)],
                None,
            );
            device.destroy_shader_module(vert_mod, None);
            device.destroy_shader_module(frag_mod, None);
            self.pipeline = pipeline_res.map_err(|(partial, e)| {
                for p in partial {
                    device.destroy_pipeline(p, None);
                }
                e
            })?[0];

            let max_sets = (MAX_CACHED_FACES * 2 + MAX_EPHEMERAL_FACES) as u32;
            let pool_sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: max_sets,
            }];
            self.descriptor_pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(max_sets)
                    .pool_sizes(&pool_sizes),
                None,
            )?;
            Ok(())
        }
    }

    pub(super) fn prepare(
        &mut self,
        dev: &VulkanDevice,
        specs: &[CubeSpec<'_>],
        frame_index: u64,
    ) -> Result<PreparedCubes> {
        if specs.is_empty() {
            return Ok(PreparedCubes {
                uploads: Vec::new(),
                cubes: Vec::new(),
                staging_buffer: vk::Buffer::null(),
                vertex_buffer: vk::Buffer::null(),
                _ephemeral_faces: Vec::new(),
            });
        }

        let mut inserted_keys: Vec<SurfaceId> = Vec::new();
        let mut bumped_revisions: Vec<(SurfaceId, u64)> = Vec::new();
        let result = self.prepare_inner(
            dev,
            specs,
            frame_index,
            &mut inserted_keys,
            &mut bumped_revisions,
        );
        if result.is_err() {
            // Roll back any newly inserted UNDEFINED-layout images and uncommitted revision bumps
            // so a failed frame can never leave uninitialized entries in `cached_faces`.
            for id in inserted_keys {
                self.cached_faces.remove(&id);
            }
            for (id, old_rev) in bumped_revisions.into_iter().rev() {
                if let Some(entry) = self.cached_faces.get_mut(&id) {
                    entry.revision = old_rev;
                }
            }
        }
        result
    }

    fn prepare_inner(
        &mut self,
        dev: &VulkanDevice,
        specs: &[CubeSpec<'_>],
        frame_index: u64,
        inserted_keys: &mut Vec<SurfaceId>,
        bumped_revisions: &mut Vec<(SurfaceId, u64)>,
    ) -> Result<PreparedCubes> {
        enum FaceAction {
            Hit,
            UpdateInPlace,
            ReplaceOrInsert,
            Ephemeral,
        }

        let mut ephemeral_faces = Vec::new();
        let mut ephemeral_dedup: HashMap<(*const u8, u32, usize), vk::DescriptorSet> =
            HashMap::new();
        let mut raw_uploads: Vec<(vk::Image, CubeFace<'_>)> = Vec::new();
        let mut planned_cubes = Vec::with_capacity(specs.len());
        let mut all_vertices: Vec<CubeVertex> = Vec::with_capacity(specs.len() * 24);

        for (cube_idx, spec) in specs.iter().enumerate() {
            let face_size = spec.faces[0].size;
            let mut face_sets = [vk::DescriptorSet::null(); 6];
            for (fi, face) in spec.faces.iter().enumerate() {
                let action = match face.key {
                    Some(key) => match self.cached_faces.get(&key.id) {
                        Some(entry)
                            if entry.size == face.size && entry.revision == key.revision =>
                        {
                            FaceAction::Hit
                        }
                        // Never overwrite or evict a cached image already bound earlier in this
                        // same frame (mirrors `SurfacePool::acquire` and avoids WAW hazards).
                        Some(entry) if entry.last_used == frame_index => FaceAction::Ephemeral,
                        Some(entry) if entry.size == face.size => FaceAction::UpdateInPlace,
                        Some(_) | None => FaceAction::ReplaceOrInsert,
                    },
                    None => FaceAction::Ephemeral,
                };
                match action {
                    FaceAction::Hit => {
                        let key = face.key.unwrap();
                        let entry = self.cached_faces.get_mut(&key.id).unwrap();
                        entry.last_used = frame_index;
                        face_sets[fi] = entry.set;
                    }
                    FaceAction::UpdateInPlace => {
                        let key = face.key.unwrap();
                        let entry = self.cached_faces.get_mut(&key.id).unwrap();
                        entry.last_used = frame_index;
                        bumped_revisions.push((key.id, entry.revision));
                        entry.revision = key.revision;
                        raw_uploads.push((entry.image, *face));
                        face_sets[fi] = entry.set;
                    }
                    FaceAction::ReplaceOrInsert => {
                        let key = face.key.unwrap();
                        // Guaranteed `old.last_used < frame_index` (idle after prior `submit_and_wait`).
                        drop(self.cached_faces.remove(&key.id));
                        while self.cached_faces.len() >= MAX_CACHED_FACES {
                            if let Some((&evict_id, _)) = self
                                .cached_faces
                                .iter()
                                .filter(|(_, f)| f.last_used < frame_index)
                                .min_by_key(|(&id, f)| (f.last_used, id.0))
                            {
                                // Idle prior-frame entry: drop immediately to free its descriptor set.
                                drop(self.cached_faces.remove(&evict_id));
                            } else {
                                break;
                            }
                        }
                        ensure!(
                            self.cached_faces.len() < MAX_CACHED_FACES,
                            "cube face cache exhausted within a single frame"
                        );
                        let img = FaceImage::new(
                            dev,
                            face.size,
                            key.revision,
                            frame_index,
                            self.descriptor_pool,
                            self.set_layout,
                            self.sampler,
                        )?;
                        let vk_img = img.image;
                        let vk_set = img.set;
                        self.cached_faces.insert(key.id, img);
                        inserted_keys.push(key.id);
                        raw_uploads.push((vk_img, *face));
                        face_sets[fi] = vk_set;
                    }
                    FaceAction::Ephemeral => {
                        let dedup_key = (face.pixels.as_ptr(), face.size, face.stride);
                        if let Some(&vk_set) = ephemeral_dedup.get(&dedup_key) {
                            face_sets[fi] = vk_set;
                        } else {
                            ensure!(
                                ephemeral_faces.len() < MAX_EPHEMERAL_FACES,
                                "too many ephemeral cube faces in one frame"
                            );
                            let img = FaceImage::new(
                                dev,
                                face.size,
                                0,
                                frame_index,
                                self.descriptor_pool,
                                self.set_layout,
                                self.sampler,
                            )?;
                            let vk_set = img.set;
                            raw_uploads.push((img.image, *face));
                            face_sets[fi] = vk_set;
                            ephemeral_dedup.insert(dedup_key, vk_set);
                            ephemeral_faces.push(img);
                        }
                    }
                }
            }

            let vertex_offset_bytes = (all_vertices.len() * mem::size_of::<CubeVertex>()) as u64;
            let strips = cube_face_strips(face_size);
            for strip in &strips {
                all_vertices.extend_from_slice(strip);
            }
            planned_cubes.push(PlannedCube {
                vp: cube_view_proj(spec.pos, spec.rot_deg, spec.scale, spec.fov_deg),
                face_sets,
                vertex_offset_bytes,
                dst_buffer_offset: (cube_idx * FRAME_BYTES) as u64,
            });
        }

        // Write vertex buffer.
        let v_bytes = (all_vertices.len() * mem::size_of::<CubeVertex>()) as u64;
        if self.vertices.as_ref().is_none_or(|b| b.size < v_bytes) {
            self.vertices = Some(GpuBuffer::new(
                dev,
                v_bytes.max(1024),
                vk::BufferUsageFlags::VERTEX_BUFFER,
                BufferMemory::Upload,
            )?);
        }
        let vertex_buf = self.vertices.as_ref().unwrap();
        unsafe {
            ptr::copy_nonoverlapping(
                all_vertices.as_ptr(),
                vertex_buf.mapped.cast::<CubeVertex>(),
                all_vertices.len(),
            );
            vertex_buf.flush()?;
        }

        // Write face staging uploads.
        let mut uploads = Vec::with_capacity(raw_uploads.len());
        let mut total_staging: u64 = 0;
        for (_, face) in &raw_uploads {
            total_staging += u64::from(face.size) * u64::from(face.size) * 4;
        }
        let staging_handle = if total_staging > 0 {
            if self.staging.as_ref().is_none_or(|b| b.size < total_staging) {
                self.staging = Some(GpuBuffer::new(
                    dev,
                    total_staging.next_power_of_two(),
                    vk::BufferUsageFlags::TRANSFER_SRC,
                    BufferMemory::Upload,
                )?);
            }
            let staging = self.staging.as_ref().unwrap();
            let mut offset: u64 = 0;
            for (vk_img, face) in raw_uploads {
                let row_bytes = face.size as usize * 4;
                let bytes = row_bytes * face.size as usize;
                unsafe {
                    let dst = staging.mapped.add(offset as usize);
                    if face.stride == row_bytes {
                        ptr::copy_nonoverlapping(face.pixels.as_ptr(), dst, bytes);
                    } else {
                        for row in 0..face.size as usize {
                            ptr::copy_nonoverlapping(
                                face.pixels.as_ptr().add(row * face.stride),
                                dst.add(row * row_bytes),
                                row_bytes,
                            );
                        }
                    }
                }
                uploads.push(PendingFaceUpload {
                    image: vk_img,
                    size: face.size,
                    staging_offset: offset,
                });
                offset += bytes as u64;
            }
            unsafe {
                staging.flush()?;
            }
            staging.handle
        } else {
            vk::Buffer::null()
        };

        Ok(PreparedCubes {
            uploads,
            cubes: planned_cubes,
            staging_buffer: staging_handle,
            vertex_buffer: vertex_buf.handle,
            _ephemeral_faces: ephemeral_faces,
        })
    }

    pub(super) unsafe fn record(
        &self,
        cmd: vk::CommandBuffer,
        prepared: &PreparedCubes,
        cube_targets_buffer: vk::Buffer,
    ) {
        if prepared.is_empty() {
            return;
        }
        let device = &self.device;
        let subresource = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        unsafe {
            // 1. Upload any newly cached or dirty cube face images.
            if !prepared.uploads.is_empty() {
                let to_dst: Vec<_> = prepared
                    .uploads
                    .iter()
                    .map(|u| {
                        vk::ImageMemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::empty())
                            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                            .old_layout(vk::ImageLayout::UNDEFINED)
                            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                            .image(u.image)
                            .subresource_range(subresource)
                    })
                    .collect();
                device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_dst,
                );
                for u in &prepared.uploads {
                    let region = [vk::BufferImageCopy {
                        buffer_offset: u.staging_offset,
                        buffer_row_length: 0,
                        buffer_image_height: 0,
                        image_subresource: vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        },
                        image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                        image_extent: vk::Extent3D {
                            width: u.size,
                            height: u.size,
                            depth: 1,
                        },
                    }];
                    device.cmd_copy_buffer_to_image(
                        cmd,
                        prepared.staging_buffer,
                        u.image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &region,
                    );
                }
                let to_shader: Vec<_> = prepared
                    .uploads
                    .iter()
                    .map(|u| {
                        vk::ImageMemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                            .dst_access_mask(vk::AccessFlags::SHADER_READ)
                            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                            .image(u.image)
                            .subresource_range(subresource)
                    })
                    .collect();
                device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_shader,
                );
            }

            // 2. Render each cube and copy its 800x600 BGRA pixels directly into `cube_targets_buffer`.
            let clear = [vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                },
            }];
            for (idx, cube) in prepared.cubes.iter().enumerate() {
                if idx > 0 {
                    // Ensure the previous cube's image->buffer copy completes before clearing the target.
                    let reuse = [vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                        .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                        .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                        .image(self.target_image)
                        .subresource_range(subresource)];
                    device.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &reuse,
                    );
                }
                device.cmd_begin_render_pass(
                    cmd,
                    &vk::RenderPassBeginInfo::default()
                        .render_pass(self.render_pass)
                        .framebuffer(self.framebuffer)
                        .render_area(vk::Rect2D {
                            offset: vk::Offset2D { x: 0, y: 0 },
                            extent: vk::Extent2D {
                                width: FRAME_WIDTH,
                                height: FRAME_HEIGHT,
                            },
                        })
                        .clear_values(&clear),
                    vk::SubpassContents::INLINE,
                );
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
                device.cmd_bind_vertex_buffers(
                    cmd,
                    0,
                    &[prepared.vertex_buffer],
                    &[cube.vertex_offset_bytes],
                );
                let vp_bytes = std::slice::from_raw_parts(cube.vp.as_ptr().cast::<u8>(), 64);
                device.cmd_push_constants(
                    cmd,
                    self.pipeline_layout,
                    vk::ShaderStageFlags::VERTEX,
                    0,
                    vp_bytes,
                );
                for (fi, &set) in cube.face_sets.iter().enumerate() {
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.pipeline_layout,
                        0,
                        &[set],
                        &[],
                    );
                    device.cmd_draw(cmd, 4, 1, (fi as u32) * 4, 0);
                }
                device.cmd_end_render_pass(cmd);

                let region = [vk::BufferImageCopy {
                    buffer_offset: cube.dst_buffer_offset,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                    image_extent: vk::Extent3D {
                        width: FRAME_WIDTH,
                        height: FRAME_HEIGHT,
                        depth: 1,
                    },
                }];
                device.cmd_copy_image_to_buffer(
                    cmd,
                    self.target_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    cube_targets_buffer,
                    &region,
                );
            }

            // 3. Make all copied cube targets visible to `scene.comp`.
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
    }

    /// Drop all cached cube face images so a failed `compose` cannot leave un-uploaded
    /// `UNDEFINED`-layout faces or uncommitted revision bumps in the cache.
    pub(super) fn reset_cached_faces(&mut self) {
        self.cached_faces.clear();
    }

    /// Drop cached cube face images and transient staging/vertex buffers (e.g. on `Reset()`).
    pub(super) fn clear_caches(&mut self) {
        self.cached_faces.clear();
        self.staging = None;
        self.vertices = None;
    }

    pub(super) fn cached_face_count(&self) -> usize {
        self.cached_faces.len()
    }
}

impl Drop for CubePass {
    fn drop(&mut self) {
        // Drop cached FaceImages first so their descriptor sets are freed before the pool.
        self.cached_faces.clear();
        self.staging = None;
        self.vertices = None;
        unsafe {
            if self.descriptor_pool != vk::DescriptorPool::null() {
                self.device
                    .destroy_descriptor_pool(self.descriptor_pool, None);
            }
            if self.pipeline != vk::Pipeline::null() {
                self.device.destroy_pipeline(self.pipeline, None);
            }
            if self.pipeline_layout != vk::PipelineLayout::null() {
                self.device
                    .destroy_pipeline_layout(self.pipeline_layout, None);
            }
            if self.set_layout != vk::DescriptorSetLayout::null() {
                self.device
                    .destroy_descriptor_set_layout(self.set_layout, None);
            }
            if self.sampler != vk::Sampler::null() {
                self.device.destroy_sampler(self.sampler, None);
            }
            if self.framebuffer != vk::Framebuffer::null() {
                self.device.destroy_framebuffer(self.framebuffer, None);
            }
            if self.render_pass != vk::RenderPass::null() {
                self.device.destroy_render_pass(self.render_pass, None);
            }
            if self.target_view != vk::ImageView::null() {
                self.device.destroy_image_view(self.target_view, None);
            }
            if self.target_image != vk::Image::null() {
                self.device.destroy_image(self.target_image, None);
            }
            if self.target_memory != vk::DeviceMemory::null() {
                self.device.free_memory(self.target_memory, None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::SurfaceKey;

    #[test]
    #[ignore = "requires a Vulkan 1.1 compute device"]
    fn reset_cached_faces_clears_prepared_entries_and_frees_descriptor_sets() -> Result<()> {
        let dev = VulkanDevice::new()?;
        if !dev.has_graphics {
            return Ok(());
        }
        let mut pass = CubePass::new(&dev)?;
        let pixels = vec![0xFFu8; 4 * 4 * 4];
        let make_spec = |revision: u64| CubeSpec {
            faces: std::array::from_fn(|i| CubeFace {
                pixels: &pixels,
                size: 4,
                stride: 16,
                key: Some(SurfaceKey {
                    id: SurfaceId(100 + i as u64),
                    revision,
                }),
            }),
            pos: [0; 3],
            rot_deg: [0.0; 3],
            scale: [1000; 3],
            fov_deg: 60,
        };

        // Repeat 10 cycles (60 face allocations > max_sets = 48) to verify descriptor sets
        // are reclaimed on rollback and no un-uploaded UNDEFINED-layout entry persists.
        for cycle in 1..=10u64 {
            let spec = make_spec(cycle);
            let prepared = pass.prepare(&dev, &[spec], cycle)?;
            assert_eq!(pass.cached_face_count(), 6);
            assert_eq!(prepared.uploads.len(), 6);
            drop(prepared);
            pass.reset_cached_faces();
            assert_eq!(pass.cached_face_count(), 0);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan 1.1 compute device"]
    fn prepare_error_rolls_back_inserted_faces_and_bumped_revisions() -> Result<()> {
        let dev = VulkanDevice::new()?;
        if !dev.has_graphics {
            return Ok(());
        }
        let mut pass = CubePass::new(&dev)?;
        let pixels = vec![0x7Fu8; 4 * 4 * 4];
        let make_spec = |base_id: u64, revision: u64| CubeSpec {
            faces: std::array::from_fn(|i| CubeFace {
                pixels: &pixels,
                size: 4,
                stride: 16,
                key: Some(SurfaceKey {
                    id: SurfaceId(base_id + i as u64),
                    revision,
                }),
            }),
            pos: [0; 3],
            rot_deg: [0.0; 3],
            scale: [1000; 3],
            fov_deg: 60,
        };

        // Frame 1: seed 6 faces at revision 1.
        let p1 = pass.prepare(&dev, &[make_spec(100, 1)], 1)?;
        assert_eq!(pass.cached_face_count(), 6);
        drop(p1);

        // Frame 2: bump existing 6 faces to rev 2 and overflow MAX_CACHED_FACES with 3 new cubes.
        let specs = [
            make_spec(100, 2),
            make_spec(200, 1),
            make_spec(300, 1),
            make_spec(400, 1),
        ];
        assert!(pass.prepare(&dev, &specs, 2).is_err());
        // Only the original 6 faces remain and their revisions were rolled back to 1.
        assert_eq!(pass.cached_face_count(), 6);
        for i in 0..6u64 {
            assert_eq!(pass.cached_faces[&SurfaceId(100 + i)].revision, 1);
        }
        Ok(())
    }
}
