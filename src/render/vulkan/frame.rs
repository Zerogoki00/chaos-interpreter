use super::super::{
    frame::{mask_x_coordinate, sample_coordinate, CoordinateMap, Draw},
    Rect, Surface, FRAME_HEIGHT, FRAME_WIDTH,
};
use super::pool::{AcquireResult, StagedCopy, SurfacePool};
use anyhow::{ensure, Context, Result};
use ash::{vk, Device};
use std::{collections::HashMap, ptr};

// Each draw has bounds, three surface descriptors, mode/opacity/alpha and transition data.
const RECORD_WORDS: u32 = 21;
const HEADER_BYTES: usize = 8;
const MIN_FRAME_DATA_BYTES: u64 = 12;

/// Fixed size of binding 0 (`frame[800 * 600]` + `rowCarry[600 * 4]`) in bytes.
pub(super) const OUTPUT_BYTES: u64 =
    (FRAME_WIDTH as u64 * FRAME_HEIGHT as u64 + FRAME_HEIGHT as u64 * 4) * 4;

struct Image<'a> {
    pixels: &'a [u8],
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
    fn insert(&mut self, image: Image<'a>) -> Result<u32> {
        let key = (
            image.pixels.as_ptr(),
            image.width,
            image.height,
            image.stride,
        );
        if let Some(&offset) = self.offsets.get(&key) {
            return Ok(offset);
        }
        let offset = self.end;
        self.end = image
            .width
            .checked_mul(image.height)
            .and_then(|size| offset.checked_add(size))
            .filter(|&end| end <= self.limit)
            .context("scene exceeds storage buffer limit")?;
        self.offsets.insert(key, offset);
        self.rows.push(image);
        Ok(offset)
    }
}

pub(super) struct Upload<'a> {
    records: Vec<[u32; RECORD_WORDS as usize]>,
    maps: Vec<u32>,
    ephemeral_images: Vec<Image<'a>>,
    pub(super) pool_copies: Vec<StagedCopy<'a>>,
    pub(super) frame_data_bytes: u64,
    ordered: Vec<(u32, u32)>,
}

impl<'a> Upload<'a> {
    pub(super) fn new(
        draws: Vec<Draw<'a>>,
        limit: u32,
        pool: &mut SurfacePool,
        frame_index: u64,
    ) -> Result<Self> {
        let record_words = u32::try_from(draws.len())?
            .checked_mul(RECORD_WORDS)
            .context("too many scene draws")?;
        let mut maps_end = record_words;
        for d in &draws {
            let surfaces = [
                Some(d.layer.surface),
                d.layer.mask.map(|m| m.surface),
                d.layer.transition.as_ref().map(|t| t.surface),
            ];
            let images = surfaces
                .iter()
                .filter(|s| matches!(s, Some(Surface::Bgra { .. })))
                .count() as u32;
            let coords = (d.right - d.left + d.bottom - d.top) * images;
            let levels = if d.layer.transition.is_some() { 256 } else { 0 };
            maps_end = maps_end
                .checked_add(coords + levels)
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
        let mut ordered = Vec::new();
        for d in draws {
            if d.ordered_mask() {
                ordered.push((records.len() as u32, d.bottom - d.top));
            }
            let mut descriptor = |source: Option<(Surface<'a>, Rect)>,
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
                        if let Some(key) = key {
                            match pool.acquire(key, width, height, frame_index) {
                                Some(AcquireResult::Hit { word_offset }) => {
                                    return Ok([word_offset, x_map, y_map, 3]);
                                }
                                Some(AcquireResult::Upload { word_offset }) => {
                                    pool_copies.push(StagedCopy {
                                        dst_word_offset: word_offset,
                                        pixels,
                                        width,
                                        height,
                                        stride,
                                    });
                                    return Ok([word_offset, x_map, y_map, 3]);
                                }
                                None => {}
                            }
                        }
                        let base = ephemeral.insert(Image {
                            pixels,
                            width,
                            height,
                            stride,
                        })?;
                        Ok([base, x_map, y_map, 1])
                    }
                }
            };
            let source = descriptor(
                Some((d.layer.surface, d.layer.destination)),
                sample_coordinate,
            )?;
            let mask = descriptor(
                d.layer.mask.map(|m| (m.surface, m.destination)),
                mask_x_coordinate,
            )?;
            let transition = descriptor(
                d.layer
                    .transition
                    .as_ref()
                    .map(|t| (t.surface, d.layer.destination)),
                sample_coordinate,
            )?;
            let mut record = [0; RECORD_WORDS as usize];
            record[..4].copy_from_slice(&[d.left, d.top, d.right, d.bottom]);
            record[4..8].copy_from_slice(&source);
            record[8..12].copy_from_slice(&mask);
            record[12..16].copy_from_slice(&transition);
            let levels = if let Some(t) = &d.layer.transition {
                let offset = record_words + maps.len() as u32;
                maps.extend(t.levels.iter().map(|&v| u32::from(v)));
                offset
            } else {
                0
            };
            record[16..].copy_from_slice(&[
                d.layer.mode as u32,
                d.layer.opacity.into(),
                d.layer.has_alpha.into(),
                levels,
                d.unscaled_x().into(),
            ]);
            records.push(record);
        }
        let frame_data_bytes = (HEADER_BYTES as u64 + u64::from(ephemeral.end) * 4)
            .max(MIN_FRAME_DATA_BYTES)
            .min(u64::from(limit));
        Ok(Self {
            records,
            maps,
            ephemeral_images: ephemeral.rows,
            pool_copies,
            frame_data_bytes,
            ordered,
        })
    }

    pub(super) fn ephemeral_count(&self) -> u64 {
        self.ephemeral_images.len() as u64
    }

    /// Each regular range stays pixel-parallel. Unscaled opaque Add/Sub masked draws use
    /// the three-stage row-parallel associative carry-scan (reduce -> row scan -> apply).
    pub(super) unsafe fn dispatch(
        &self,
        device: &Device,
        cmd: vk::CommandBuffer,
        layout: vk::PipelineLayout,
    ) {
        let stage = vk::PipelineStageFlags::COMPUTE_SHADER;
        let barrier = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)];
        let mut first_pass = true;
        let mut pass = |first: u32, end: u32, kind: u32, groups_x: u32, groups_y: u32| unsafe {
            if !first_pass {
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
            first_pass = false;
            let params = [first, end, kind];
            let bytes = std::slice::from_raw_parts(params.as_ptr().cast(), 12);
            device.cmd_push_constants(cmd, layout, vk::ShaderStageFlags::COMPUTE, 0, bytes);
            device.cmd_dispatch(cmd, groups_x, groups_y, 1);
        };
        let frame_x = FRAME_WIDTH.div_ceil(8);
        let frame_y = FRAME_HEIGHT.div_ceil(8);
        let mut start = 0;
        for &(index, height) in &self.ordered {
            // An empty first range clears the framebuffer when the first draw needs the carry.
            if start == 0 || start < index {
                pass(start, index, 0, frame_x, frame_y);
            }
            let row_groups = height.div_ceil(64);
            pass(index, index + 1, 1, row_groups, 1);
            pass(index, index + 1, 2, 1, 1);
            pass(index, index + 1, 3, row_groups, 1);
            start = index + 1;
        }
        let end = self.records.len() as u32;
        if start == 0 || start < end {
            pass(start, end, 0, frame_x, frame_y);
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
                let row_bytes = img.width as usize * 4;
                if img.stride == row_bytes {
                    let bytes = row_bytes * img.height as usize;
                    ptr::copy_nonoverlapping(img.pixels.as_ptr(), out, bytes);
                    out = out.add(bytes);
                } else {
                    for row in 0..img.height as usize {
                        let start = row * img.stride;
                        ptr::copy_nonoverlapping(img.pixels.as_ptr().add(start), out, row_bytes);
                        out = out.add(row_bytes);
                    }
                }
            }
        }
    }
}
