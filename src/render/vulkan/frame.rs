use super::super::{frame::visible_draws, Layer, Surface, FRAME_BYTES};
use anyhow::{ensure, Context, Result};
use std::{collections::HashMap, ptr};

// Matches the scalar word layout of Scene and readDraw in shaders/scene.comp.
const RECORD_WORDS: u32 = 11;
pub(super) const FRAME_OFFSET: usize = 8;
const DATA_OFFSET: usize = FRAME_OFFSET + FRAME_BYTES;

struct Image<'a> {
    pixels: &'a [u8],
    width: u32,
    height: u32,
    stride: usize,
}

pub(super) struct Upload<'a> {
    records: Vec<[u32; RECORD_WORDS as usize]>,
    maps: Vec<u32>,
    images: Vec<Image<'a>>,
    pub bytes: u64,
}

impl<'a> Upload<'a> {
    pub fn new(layers: &[Layer<'a>], limit: u32) -> Result<Self> {
        let draws = visible_draws(layers)?;
        let record_words = u32::try_from(draws.len())?
            .checked_mul(RECORD_WORDS)
            .context("too many scene draws")?;
        let mut maps_end = record_words;
        for d in &draws {
            if matches!(d.layer.surface, Surface::Bgra { .. }) {
                maps_end = maps_end
                    .checked_add(d.right - d.left + d.bottom - d.top)
                    .context("too many scene coordinates")?;
            }
        }
        // The final word offset of each region has to fit both a shader uint and
        // the device's advertised descriptor range.
        let max_words = limit
            .checked_sub(DATA_OFFSET as u32)
            .context("logical frame exceeds storage buffer limit")?
            / 4;
        ensure!(maps_end <= max_words, "scene exceeds storage buffer limit");
        let mut upload = Self {
            records: Vec::with_capacity(draws.len()),
            maps: Vec::with_capacity((maps_end - record_words) as usize),
            images: Vec::new(),
            bytes: 0,
        };
        let mut offsets = HashMap::new();
        let mut end = maps_end;
        for d in draws {
            let (source, x_map, y_map, image) = match d.layer.surface {
                Surface::Solid(color) => (color, 0, 0, 0),
                Surface::Bgra {
                    pixels,
                    width,
                    height,
                    stride,
                } => {
                    let key = (pixels.as_ptr(), width, height, stride);
                    let source = match offsets.get(&key) {
                        Some(&offset) => offset,
                        None => {
                            let offset = end;
                            end = width
                                .checked_mul(height)
                                .and_then(|size| end.checked_add(size))
                                .filter(|&words| words <= max_words)
                                .context("scene exceeds storage buffer limit")?;
                            upload.images.push(Image {
                                pixels,
                                width,
                                height,
                                stride,
                            });
                            offsets.insert(key, offset);
                            offset
                        }
                    };
                    let x_map = record_words + upload.maps.len() as u32;
                    upload
                        .maps
                        .extend((d.left..d.right).map(|x| d.source_x(x, width)));
                    let y_map = record_words + upload.maps.len() as u32;
                    upload
                        .maps
                        .extend((d.top..d.bottom).map(|y| d.source_y(y, height) * width));
                    (source, x_map, y_map, 1)
                }
            };
            upload.records.push([
                d.left,
                d.top,
                d.right,
                d.bottom,
                source,
                x_map,
                y_map,
                image,
                d.layer.mode as u32,
                d.layer.opacity.into(),
                d.layer.has_alpha.into(),
            ]);
        }
        upload.bytes = DATA_OFFSET as u64 + u64::from(end) * 4;
        Ok(upload)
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
