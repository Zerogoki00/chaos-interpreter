use super::super::{
    cube::{render_cube_cpu, CubeSpec},
    frame::{lens_y_coordinate, mask_x_coordinate, sample_coordinate, CoordinateMap, Draw},
    BlendMode, Rect, SpanSource, Surface, FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH,
};
use super::pool::{AcquireResult, StagedCopy, SurfacePool};
use crate::image::SurfaceKey;
use anyhow::{ensure, Context, Result};
use ash::{vk, Device};
use std::{collections::HashMap, ptr};

// Each draw has bounds, three surface descriptors, mode/opacity/alpha/transition, flags,
// source dimensions, span offset, and rect bilinear UV or lens origin parameters.
const RECORD_WORDS: u32 = 28;
const HEADER_BYTES: usize = 8;
const MIN_FRAME_DATA_BYTES: u64 = 12;

/// Fixed size of binding 0 (`frame[800 * 600]` + `rowCarry[600 * 4]`) in bytes.
pub(super) const OUTPUT_BYTES: u64 =
    (FRAME_WIDTH as u64 * FRAME_HEIGHT as u64 + FRAME_HEIGHT as u64 * 4) * 4;

enum ImagePixels<'a> {
    Borrowed(&'a [u8]),
    CpuCube(usize),
}

struct Image<'a> {
    pixels: ImagePixels<'a>,
    width: u32,
    height: u32,
    stride: usize,
}

struct EphemeralImages<'a> {
    rows: Vec<Image<'a>>,
    offsets: HashMap<(*const u8, u32, u32, usize), u32>,
    end: u32,
    limit: u32,
}

impl<'a> EphemeralImages<'a> {
    fn insert_borrowed(
        &mut self,
        pixels: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
    ) -> Result<u32> {
        let key = (pixels.as_ptr(), width, height, stride);
        if let Some(&offset) = self.offsets.get(&key) {
            return Ok(offset);
        }
        let offset = self.allocate(width, height)?;
        self.offsets.insert(key, offset);
        self.rows.push(Image {
            pixels: ImagePixels::Borrowed(pixels),
            width,
            height,
            stride,
        });
        Ok(offset)
    }

    fn insert_cpu_cube(&mut self, index: usize) -> Result<u32> {
        let offset = self.allocate(FRAME_WIDTH, FRAME_HEIGHT)?;
        self.rows.push(Image {
            pixels: ImagePixels::CpuCube(index),
            width: FRAME_WIDTH,
            height: FRAME_HEIGHT,
            stride: FRAME_WIDTH as usize * 4,
        });
        Ok(offset)
    }

    fn allocate(&mut self, width: u32, height: u32) -> Result<u32> {
        let offset = self.end;
        self.end = width
            .checked_mul(height)
            .and_then(|size| offset.checked_add(size))
            .filter(|&end| end <= self.limit)
            .context("scene exceeds storage buffer limit")?;
        Ok(offset)
    }
}

#[allow(clippy::too_many_arguments)]
fn upload_texture<'a>(
    pool: &mut SurfacePool,
    ephemeral: &mut EphemeralImages<'a>,
    pool_copies: &mut Vec<StagedCopy<'a>>,
    frame_index: u64,
    pixels: &'a [u8],
    width: u32,
    height: u32,
    stride: usize,
    key: Option<SurfaceKey>,
) -> Result<(u32, u32)> {
    if let Some(key) = key {
        match pool.acquire(key, width, height, frame_index) {
            Some(AcquireResult::Hit { word_offset }) => return Ok((word_offset, 3)),
            Some(AcquireResult::Upload { word_offset }) => {
                pool_copies.push(StagedCopy {
                    dst_word_offset: word_offset,
                    pixels,
                    width,
                    height,
                    stride,
                });
                return Ok((word_offset, 3));
            }
            None => {}
        }
    }
    let base = ephemeral.insert_borrowed(pixels, width, height, stride)?;
    Ok((base, 1))
}

#[derive(Clone, Copy)]
enum SpecialPass {
    OrderedMask { index: u32, height: u32 },
    Lens { index: u32 },
}

pub(super) struct Upload<'a> {
    records: Vec<[u32; RECORD_WORDS as usize]>,
    maps: Vec<u32>,
    ephemeral_images: Vec<Image<'a>>,
    cpu_cube_buffers: Vec<Vec<u8>>,
    pub(super) cubes: Vec<CubeSpec<'a>>,
    pub(super) has_lens: bool,
    pub(super) pool_copies: Vec<StagedCopy<'a>>,
    pub(super) frame_data_bytes: u64,
    special_passes: Vec<SpecialPass>,
}

impl<'a> Upload<'a> {
    pub(super) fn new(
        draws: Vec<Draw<'a>>,
        limit: u32,
        pool: &mut SurfacePool,
        frame_index: u64,
        use_gpu_cube: bool,
    ) -> Result<Self> {
        let record_words = u32::try_from(draws.len())?
            .checked_mul(RECORD_WORDS)
            .context("too many scene draws")?;
        let mut maps_end = record_words;
        for d in &draws {
            let mut extra = 0u32;
            match d.layer.surface {
                Surface::Spans { .. } => {
                    extra = extra
                        .checked_add((d.bottom - d.top) * 5)
                        .context("too many scene span entries")?;
                }
                Surface::Solid(_) => {}
                Surface::Lens { .. } => {
                    extra = extra
                        .checked_add((d.right - d.left) + (d.bottom - d.top))
                        .context("too many scene coordinates")?;
                }
                Surface::Bgra { .. } | Surface::SubRect { .. } | Surface::Cube(_) => {
                    if d.rect_bilinear_params().is_none() {
                        extra = extra
                            .checked_add((d.right - d.left) + (d.bottom - d.top))
                            .context("too many scene coordinates")?;
                    }
                }
            }
            if let Some(m) = d.layer.mask {
                if matches!(m.surface, Surface::Bgra { .. } | Surface::SubRect { .. }) {
                    extra = extra
                        .checked_add((d.right - d.left) + (d.bottom - d.top))
                        .context("too many scene coordinates")?;
                }
            }
            if let Some(t) = &d.layer.transition {
                if matches!(t.surface, Surface::Bgra { .. } | Surface::SubRect { .. }) {
                    extra = extra
                        .checked_add((d.right - d.left) + (d.bottom - d.top))
                        .context("too many scene coordinates")?;
                }
                extra = extra
                    .checked_add(256)
                    .context("too many scene coordinates")?;
            }
            maps_end = maps_end
                .checked_add(extra)
                .context("too many scene coordinates")?;
        }
        let max_words = limit
            .checked_sub(HEADER_BYTES as u32)
            .context("frame header exceeds storage buffer limit")?
            / 4;
        ensure!(maps_end <= max_words, "scene exceeds storage buffer limit");
        let mut ephemeral = EphemeralImages {
            rows: Vec::new(),
            offsets: HashMap::new(),
            end: maps_end,
            limit: max_words,
        };
        let mut pool_copies = Vec::new();
        let mut maps = Vec::with_capacity((maps_end - record_words) as usize);
        let mut records = Vec::with_capacity(draws.len());
        let mut special_passes = Vec::new();
        let mut cubes = Vec::new();
        let mut cpu_cube_buffers = Vec::new();
        let mut has_lens = false;

        for d in draws {
            let draw_index = records.len() as u32;
            if d.ordered_mask() {
                special_passes.push(SpecialPass::OrderedMask {
                    index: draw_index,
                    height: d.bottom - d.top,
                });
            }

            let rect_uv = d.rect_bilinear_params();
            let mut flags = u32::from(d.unscaled_x());
            let mut src_w = 0u32;
            let mut src_h = 0u32;
            let mut span_table_offset = 0u32;
            let mut extra_params = [0u32; 4];
            let mut effective_has_alpha = d.layer.has_alpha;

            let source = match d.layer.surface {
                Surface::Solid(color) => [color, 0, 0, 0],
                Surface::Bgra {
                    pixels,
                    width,
                    height,
                    stride,
                    key,
                } => {
                    let (base, kind) = upload_texture(
                        pool,
                        &mut ephemeral,
                        &mut pool_copies,
                        frame_index,
                        pixels,
                        width,
                        height,
                        stride,
                        key,
                    )?;
                    if let Some(uv) = rect_uv {
                        flags |= 2;
                        src_w = width;
                        src_h = height;
                        extra_params =
                            [uv.du_dx as u32, uv.v0 as u32, uv.dv_dy as u32, uv.u0 as u32];
                        [base, 0, 0, kind]
                    } else {
                        let rect = d.layer.destination;
                        let x_map = record_words + maps.len() as u32;
                        maps.extend(
                            (d.left..d.right)
                                .map(|x| sample_coordinate(x, rect.x, rect.width, width)),
                        );
                        let y_map = record_words + maps.len() as u32;
                        maps.extend(
                            (d.top..d.bottom)
                                .map(|y| sample_coordinate(y, rect.y, rect.height, height) * width),
                        );
                        [base, x_map, y_map, kind]
                    }
                }
                Surface::SubRect {
                    pixels,
                    width,
                    height,
                    stride,
                    key,
                    src_x,
                    src_y,
                    src_width,
                    src_height,
                } => {
                    let (base, kind) = upload_texture(
                        pool,
                        &mut ephemeral,
                        &mut pool_copies,
                        frame_index,
                        pixels,
                        width,
                        height,
                        stride,
                        key,
                    )?;
                    if let Some(uv) = rect_uv {
                        flags |= 2;
                        src_w = width;
                        src_h = height;
                        extra_params =
                            [uv.du_dx as u32, uv.v0 as u32, uv.dv_dy as u32, uv.u0 as u32];
                        [base, 0, 0, kind]
                    } else {
                        let rect = d.layer.destination;
                        let x_map = record_words + maps.len() as u32;
                        maps.extend(
                            (d.left..d.right).map(|x| {
                                src_x + sample_coordinate(x, rect.x, rect.width, src_width)
                            }),
                        );
                        let y_map = record_words + maps.len() as u32;
                        maps.extend((d.top..d.bottom).map(|y| {
                            (src_y + sample_coordinate(y, rect.y, rect.height, src_height)) * width
                        }));
                        [base, x_map, y_map, kind]
                    }
                }
                Surface::Spans {
                    source,
                    spans,
                    min_y,
                } => {
                    flags |= 4;
                    if d.layer.smoothing && d.layer.mode == BlendMode::Normal {
                        flags |= 2;
                    }
                    span_table_offset = record_words + maps.len() as u32;
                    for y in d.top..d.bottom {
                        let span = y
                            .checked_sub(u32::from(min_y))
                            .and_then(|idx| spans.get(idx as usize))
                            .copied()
                            .unwrap_or_default();
                        let packed_x =
                            u32::from(span.x_left as u16) | (u32::from(span.x_right as u16) << 16);
                        maps.extend_from_slice(&[
                            packed_x,
                            span.u0 as u32,
                            span.v0 as u32,
                            span.du_dx as u32,
                            span.dv_dx as u32,
                        ]);
                    }
                    match source {
                        SpanSource::Solid(color) => [color, 0, 0, 0],
                        SpanSource::Bgra {
                            pixels,
                            width,
                            height,
                            stride,
                            key,
                        } => {
                            src_w = width;
                            src_h = height;
                            let (base, kind) = upload_texture(
                                pool,
                                &mut ephemeral,
                                &mut pool_copies,
                                frame_index,
                                pixels,
                                width,
                                height,
                                stride,
                                key,
                            )?;
                            [base, 0, 0, kind]
                        }
                    }
                }
                Surface::Cube(cube) => {
                    effective_has_alpha = false;
                    let (base, kind) = if use_gpu_cube {
                        let cube_idx = cubes.len() as u32;
                        cubes.push(cube);
                        (cube_idx * (FRAME_WIDTH * FRAME_HEIGHT), 4)
                    } else {
                        let mut buf = vec![0u8; FRAME_BYTES];
                        render_cube_cpu(&cube, &mut buf);
                        let buf_idx = cpu_cube_buffers.len();
                        cpu_cube_buffers.push(buf);
                        let base = ephemeral.insert_cpu_cube(buf_idx)?;
                        (base, 1)
                    };
                    if let Some(uv) = rect_uv {
                        flags |= 2;
                        src_w = FRAME_WIDTH;
                        src_h = FRAME_HEIGHT;
                        extra_params =
                            [uv.du_dx as u32, uv.v0 as u32, uv.dv_dy as u32, uv.u0 as u32];
                        [base, 0, 0, kind]
                    } else {
                        let rect = d.layer.destination;
                        let x_map = record_words + maps.len() as u32;
                        maps.extend(
                            (d.left..d.right)
                                .map(|x| sample_coordinate(x, rect.x, rect.width, FRAME_WIDTH)),
                        );
                        let y_map = record_words + maps.len() as u32;
                        maps.extend((d.top..d.bottom).map(|y| {
                            sample_coordinate(y, rect.y, rect.height, FRAME_HEIGHT) * FRAME_WIDTH
                        }));
                        [base, x_map, y_map, kind]
                    }
                }
                Surface::Lens { map: lens, origin } => {
                    has_lens = true;
                    flags |= 8;
                    src_w = lens.width;
                    src_h = lens.height;
                    extra_params = [origin.0 as u32, origin.1 as u32, 0, 0];
                    special_passes.push(SpecialPass::Lens { index: draw_index });
                    let rect = d.layer.destination;
                    let x_map = record_words + maps.len() as u32;
                    maps.extend(
                        (d.left..d.right)
                            .map(|x| mask_x_coordinate(x, rect.x, rect.width, lens.width)),
                    );
                    let y_map = record_words + maps.len() as u32;
                    maps.extend(
                        (d.top..d.bottom)
                            .map(|y| lens_y_coordinate(y, rect.y, rect.height, lens.height)),
                    );
                    let (base, kind) = upload_texture(
                        pool,
                        &mut ephemeral,
                        &mut pool_copies,
                        frame_index,
                        &lens.bytes,
                        lens.width * 2,
                        lens.height,
                        lens.width as usize * 8,
                        Some(lens.key),
                    )?;
                    [base, x_map, y_map, kind]
                }
            };

            let mut aux_descriptor = |source: Option<(Surface<'a>, Rect)>,
                                      horizontal: CoordinateMap|
             -> Result<[u32; 4]> {
                let Some((surface, rect)) = source else {
                    return Ok([0, 0, 0, 2]);
                };
                match surface {
                    Surface::Solid(color) => Ok([color, 0, 0, 0]),
                    Surface::Bgra {
                        pixels,
                        width,
                        height,
                        stride,
                        key,
                    } => {
                        let x_map = record_words + maps.len() as u32;
                        maps.extend(
                            (d.left..d.right).map(|x| horizontal(x, rect.x, rect.width, width)),
                        );
                        let y_map = record_words + maps.len() as u32;
                        maps.extend(
                            (d.top..d.bottom)
                                .map(|y| sample_coordinate(y, rect.y, rect.height, height) * width),
                        );
                        let (base, kind) = upload_texture(
                            pool,
                            &mut ephemeral,
                            &mut pool_copies,
                            frame_index,
                            pixels,
                            width,
                            height,
                            stride,
                            key,
                        )?;
                        Ok([base, x_map, y_map, kind])
                    }
                    Surface::SubRect {
                        pixels,
                        width,
                        height,
                        stride,
                        key,
                        src_x,
                        src_y,
                        src_width,
                        src_height,
                    } => {
                        let x_map = record_words + maps.len() as u32;
                        maps.extend(
                            (d.left..d.right)
                                .map(|x| src_x + horizontal(x, rect.x, rect.width, src_width)),
                        );
                        let y_map = record_words + maps.len() as u32;
                        maps.extend((d.top..d.bottom).map(|y| {
                            (src_y + sample_coordinate(y, rect.y, rect.height, src_height)) * width
                        }));
                        let (base, kind) = upload_texture(
                            pool,
                            &mut ephemeral,
                            &mut pool_copies,
                            frame_index,
                            pixels,
                            width,
                            height,
                            stride,
                            key,
                        )?;
                        Ok([base, x_map, y_map, kind])
                    }
                    Surface::Spans { .. } | Surface::Cube(_) | Surface::Lens { .. } => {
                        Ok([0, 0, 0, 0])
                    }
                }
            };

            let mask = aux_descriptor(
                d.layer.mask.map(|m| (m.surface, m.destination)),
                mask_x_coordinate,
            )?;
            let transition = aux_descriptor(
                d.layer
                    .transition
                    .as_ref()
                    .map(|t| (t.surface, d.layer.destination)),
                sample_coordinate,
            )?;
            let levels = if let Some(t) = &d.layer.transition {
                let offset = record_words + maps.len() as u32;
                maps.extend(t.levels.iter().map(|&v| u32::from(v)));
                offset
            } else {
                0
            };

            let mut record = [0u32; RECORD_WORDS as usize];
            record[..4].copy_from_slice(&[d.left, d.top, d.right, d.bottom]);
            record[4..8].copy_from_slice(&source);
            record[8..12].copy_from_slice(&mask);
            record[12..16].copy_from_slice(&transition);
            record[16..24].copy_from_slice(&[
                d.layer.mode as u32,
                d.layer.opacity.into(),
                effective_has_alpha.into(),
                levels,
                flags,
                src_w,
                src_h,
                span_table_offset,
            ]);
            record[24..28].copy_from_slice(&extra_params);
            records.push(record);
        }

        debug_assert_eq!(record_words + maps.len() as u32, maps_end);
        let frame_data_bytes = (HEADER_BYTES as u64 + u64::from(ephemeral.end) * 4)
            .max(MIN_FRAME_DATA_BYTES)
            .min(u64::from(limit));
        Ok(Self {
            records,
            maps,
            ephemeral_images: ephemeral.rows,
            cpu_cube_buffers,
            cubes,
            has_lens,
            pool_copies,
            frame_data_bytes,
            special_passes,
        })
    }

    pub(super) fn ephemeral_count(&self) -> u64 {
        self.ephemeral_images.len() as u64
    }

    /// Each regular range stays pixel-parallel. Unscaled opaque Add/Sub masked draws use
    /// the three-stage row-parallel associative carry-scan (reduce -> row scan -> apply),
    /// and `Surface::Lens` draws snapshot the framebuffer before sampling.
    pub(super) unsafe fn dispatch(
        &self,
        device: &Device,
        cmd: vk::CommandBuffer,
        layout: vk::PipelineLayout,
        output_buffer: vk::Buffer,
        lens_snapshot: vk::Buffer,
    ) {
        let stage = vk::PipelineStageFlags::COMPUTE_SHADER;
        let barrier = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)];
        let mut need_compute_barrier = false;
        let pass = |first: u32,
                    end: u32,
                    kind: u32,
                    groups_x: u32,
                    groups_y: u32,
                    emit_barrier: bool| unsafe {
            if emit_barrier {
                device.cmd_pipeline_barrier(
                    cmd,
                    stage,
                    stage,
                    vk::DependencyFlags::empty(),
                    &barrier,
                    &[],
                    &[],
                );
            }
            let params = [first, end, kind];
            let bytes = std::slice::from_raw_parts(params.as_ptr().cast(), 12);
            device.cmd_push_constants(cmd, layout, vk::ShaderStageFlags::COMPUTE, 0, bytes);
            device.cmd_dispatch(cmd, groups_x, groups_y, 1);
        };
        let frame_x = FRAME_WIDTH.div_ceil(8);
        let frame_y = FRAME_HEIGHT.div_ceil(8);
        let mut start = 0;
        for &special in &self.special_passes {
            match special {
                SpecialPass::OrderedMask { index, height } => {
                    // An empty first range clears the framebuffer when the first draw needs the carry.
                    if start == 0 || start < index {
                        pass(start, index, 0, frame_x, frame_y, need_compute_barrier);
                        need_compute_barrier = true;
                    }
                    let row_groups = height.div_ceil(64);
                    pass(index, index + 1, 1, row_groups, 1, need_compute_barrier);
                    pass(index, index + 1, 2, 1, 1, true);
                    pass(index, index + 1, 3, row_groups, 1, true);
                    need_compute_barrier = true;
                    start = index + 1;
                }
                SpecialPass::Lens { index } => {
                    // Flush all preceding draws (or clear the frame if Lens is draw 0) before snapshotting.
                    if start == 0 || start < index {
                        pass(start, index, 0, frame_x, frame_y, need_compute_barrier);
                    }
                    unsafe {
                        let to_copy = [vk::MemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
                        device.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::DependencyFlags::empty(),
                            &to_copy,
                            &[],
                            &[],
                        );
                        device.cmd_copy_buffer(
                            cmd,
                            output_buffer,
                            lens_snapshot,
                            &[vk::BufferCopy {
                                src_offset: 0,
                                dst_offset: 0,
                                size: FRAME_BYTES as u64,
                            }],
                        );
                        let to_lens = [vk::MemoryBarrier::default()
                            .src_access_mask(
                                vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE,
                            )
                            .dst_access_mask(
                                vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                            )];
                        device.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::COMPUTE_SHADER
                                | vk::PipelineStageFlags::TRANSFER,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::DependencyFlags::empty(),
                            &to_lens,
                            &[],
                            &[],
                        );
                    }
                    pass(index, index + 1, 0, frame_x, frame_y, false);
                    need_compute_barrier = true;
                    start = index + 1;
                }
            }
        }
        let end = self.records.len() as u32;
        if start == 0 || start < end {
            pass(start, end, 0, frame_x, frame_y, need_compute_barrier);
        }
    }

    /// The mapped buffer must have at least `self.frame_data_bytes` writable bytes and no GPU users.
    pub(super) unsafe fn write(&self, clear: u32, mapped: *mut u8) {
        let header = [clear, self.records.len() as u32];
        unsafe {
            ptr::copy_nonoverlapping(header.as_ptr(), mapped.cast::<u32>(), header.len());
            let records = mapped
                .add(HEADER_BYTES)
                .cast::<[u32; RECORD_WORDS as usize]>();
            ptr::copy_nonoverlapping(self.records.as_ptr(), records, self.records.len());
            let maps = records.add(self.records.len()).cast::<u32>();
            ptr::copy_nonoverlapping(self.maps.as_ptr(), maps, self.maps.len());
            let mut out = maps.add(self.maps.len()).cast::<u8>();
            for img in &self.ephemeral_images {
                let src = match img.pixels {
                    ImagePixels::Borrowed(p) => p,
                    ImagePixels::CpuCube(idx) => &self.cpu_cube_buffers[idx],
                };
                let row_bytes = img.width as usize * 4;
                if img.stride == row_bytes {
                    let bytes = row_bytes * img.height as usize;
                    ptr::copy_nonoverlapping(src.as_ptr(), out, bytes);
                    out = out.add(bytes);
                } else {
                    for row in 0..img.height as usize {
                        let start = row * img.stride;
                        ptr::copy_nonoverlapping(src.as_ptr().add(start), out, row_bytes);
                        out = out.add(row_bytes);
                    }
                }
            }
        }
    }
}
