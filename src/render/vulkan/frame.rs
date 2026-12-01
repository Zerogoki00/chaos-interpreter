use super::super::{
    frame::{mask_x_coordinate, sample_coordinate, visible_draws, CoordinateMap},
    Layer, Rect, Surface, FRAME_BYTES,
};
use crate::render::{FRAME_HEIGHT, FRAME_WIDTH};
use anyhow::{ensure, Context, Result};
use ash::{vk, Device};
use std::{collections::HashMap, ptr};

// Each draw has bounds, three surface descriptors, mode/opacity/alpha and transition data.
const RECORD_WORDS: u32 = 21;
pub(super) const FRAME_OFFSET: usize = 8;
const DATA_OFFSET: usize = FRAME_OFFSET + FRAME_BYTES;

struct Image<'a> {
    pixels: &'a [u8],
    width: u32,
    height: u32,
    stride: usize,
}

struct Images<'a> {
    rows: Vec<Image<'a>>,
    offsets: HashMap<(*const u8, u32, u32, usize), u32>,
    end: u32,
    limit: u32,
}

impl<'a> Images<'a> {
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
    images: Vec<Image<'a>>,
    pub bytes: u64,
    ordered: Vec<u32>,
}

impl<'a> Upload<'a> {
    pub fn new(layers: &[Layer<'a>], limit: u32) -> Result<Self> {
        let draws = visible_draws(layers)?;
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
            .checked_sub(DATA_OFFSET as u32)
            .context("logical frame exceeds storage buffer limit")?
            / 4;
        ensure!(maps_end <= max_words, "scene exceeds storage buffer limit");
        let mut images = Images {
            rows: Vec::new(),
            offsets: HashMap::new(),
            end: maps_end,
            limit: max_words,
        };
        let mut maps = Vec::with_capacity((maps_end - record_words) as usize);
        let mut records = Vec::with_capacity(draws.len());
        let mut ordered = Vec::new();
        for d in draws {
            if d.ordered_mask() {
                ordered.push(records.len() as u32);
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
                    } => {
                        let base = images.insert(Image {
                            pixels,
                            width,
                            height,
                            stride,
                        })?;
                        let x_map = record_words + maps.len() as u32;
                        maps.extend(
                            (d.left..d.right).map(|x| horizontal(x, rect.x, rect.width, width)),
                        );
                        let y_map = record_words + maps.len() as u32;
                        maps.extend(
                            (d.top..d.bottom)
                                .map(|y| sample_coordinate(y, rect.y, rect.height, height) * width),
                        );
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
        let bytes = DATA_OFFSET as u64 + u64::from(images.end) * 4;
        Ok(Self {
            records,
            maps,
            images: images.rows,
            ordered,
            bytes,
        })
    }

    /// Each regular range stays pixel-parallel. Only the native MMX carry path needs
    /// to see the complete output of earlier layers and walk its covered pairs in order.
    pub unsafe fn dispatch(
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
        let mut pass = |first: u32, end: u32, ordered: bool| unsafe {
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
            let params = [first, end, u32::from(ordered)];
            let bytes = std::slice::from_raw_parts(params.as_ptr().cast(), 12);
            device.cmd_push_constants(cmd, layout, vk::ShaderStageFlags::COMPUTE, 0, bytes);
            let (x, y) = if ordered {
                (1, 1)
            } else {
                (FRAME_WIDTH.div_ceil(8), FRAME_HEIGHT.div_ceil(8))
            };
            device.cmd_dispatch(cmd, x, y, 1);
        };
        let mut start = 0;
        for &index in &self.ordered {
            // An empty first range clears the framebuffer when the first draw needs the carry.
            if start == 0 || start < index {
                pass(start, index, false);
            }
            pass(index, index + 1, true);
            start = index + 1;
        }
        let end = self.records.len() as u32;
        if start == 0 || start < end {
            pass(start, end, false);
        }
    }

    /// The mapped buffer must have at least self.bytes writable bytes and no GPU users.
    pub unsafe fn write(&self, clear: u32, mapped: *mut u8) {
        let header = [clear, self.records.len() as u32];
        unsafe {
            ptr::copy_nonoverlapping(header.as_ptr(), mapped.cast::<u32>(), header.len());
            let records = mapped
                .add(DATA_OFFSET)
                .cast::<[u32; RECORD_WORDS as usize]>();
            ptr::copy_nonoverlapping(self.records.as_ptr(), records, self.records.len());
            let maps = records.add(self.records.len()).cast::<u32>();
            ptr::copy_nonoverlapping(self.maps.as_ptr(), maps, self.maps.len());
            let mut out = maps.add(self.maps.len()).cast::<u8>();
            for img in &self.images {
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
