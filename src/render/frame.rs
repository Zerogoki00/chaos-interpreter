use super::{BlendMode, SpritePixel};
use anyhow::{ensure, Context, Result};

pub const FRAME_WIDTH: u32 = 800;
pub const FRAME_HEIGHT: u32 = 600;
pub const FRAME_BYTES: usize = FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 4;

/// A half-open rectangle in logical screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug)]
pub enum Surface<'a> {
    /// A uniform 0xAARRGGBB native pixel.
    Solid(u32),
    /// Top-down BGRA pixels. Stride is the distance between neighboring rows in bytes.
    Bgra {
        pixels: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Layer<'a> {
    pub surface: Surface<'a>,
    /// The full sprite after placement and scale, before clipping.
    pub destination: Rect,
    /// Optional screen-space clip supplied by the scene.
    pub clip: Option<Rect>,
    pub has_alpha: bool,
    pub opacity: u8,
    pub mode: BlendMode,
}

#[derive(Clone, Copy)]
pub(super) struct Draw<'a> {
    pub layer: Layer<'a>,
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl Draw<'_> {
    /// Map the pixel in the original destination rectangle even when its origin is offscreen.
    pub(super) fn source_x(&self, x: u32, width: u32) -> u32 {
        sample_coordinate(
            x,
            self.layer.destination.x,
            self.layer.destination.width,
            width,
        )
    }

    pub(super) fn source_y(&self, y: u32, height: u32) -> u32 {
        sample_coordinate(
            y,
            self.layer.destination.y,
            self.layer.destination.height,
            height,
        )
    }

    fn sample(&self, x: u32, y: u32) -> u32 {
        match self.layer.surface {
            Surface::Solid(pixel) => pixel,
            Surface::Bgra {
                pixels,
                width,
                height,
                stride,
            } => {
                let i = self.source_y(y, height) as usize * stride
                    + self.source_x(x, width) as usize * 4;
                u32::from_le_bytes(pixels[i..i + 4].try_into().unwrap())
            }
        }
    }
}

fn sample_coordinate(pixel: u32, origin: i32, extent: u32, source_size: u32) -> u32 {
    let local = (i64::from(pixel) - i64::from(origin)) as u64;
    (local * u64::from(source_size) / u64::from(extent)) as u32
}

pub(super) fn visible_draws<'a>(layers: &[Layer<'a>]) -> Result<Vec<Draw<'a>>> {
    let mut draws = Vec::new();
    for &layer in layers {
        if layer.opacity == 0 {
            continue;
        }
        let mut left = 0;
        let mut top = 0;
        let mut right = i64::from(FRAME_WIDTH);
        let mut bottom = i64::from(FRAME_HEIGHT);
        for r in std::iter::once(layer.destination).chain(layer.clip) {
            left = left.max(i64::from(r.x));
            top = top.max(i64::from(r.y));
            right = right.min(i64::from(r.x) + i64::from(r.width));
            bottom = bottom.min(i64::from(r.y) + i64::from(r.height));
        }
        if left >= right || top >= bottom {
            continue;
        }
        if let Surface::Bgra {
            pixels,
            width,
            height,
            stride,
        } = layer.surface
        {
            ensure!(width > 0 && height > 0, "empty BGRA source");
            let row = (width as usize)
                .checked_mul(4)
                .context("source row too wide")?;
            let end = (height as usize - 1)
                .checked_mul(stride)
                .and_then(|n| n.checked_add(row));
            ensure!(
                stride >= row && end.is_some_and(|n| n <= pixels.len()),
                "invalid BGRA source stride or length"
            );
        }
        draws.push(Draw {
            layer,
            left: left as u32,
            top: top as u32,
            right: right as u32,
            bottom: bottom as u32,
        });
    }
    Ok(draws)
}

/// Composite back-to-front layers into the 800 × 600 top-down BGRA logical canvas.
/// Scaling uses nearest-neighbor source sampling.
pub fn compose_cpu(clear: u32, layers: &[Layer<'_>], frame: &mut [u8]) -> Result<()> {
    ensure!(frame.len() == FRAME_BYTES, "incorrect BGRA frame size");
    let draws = visible_draws(layers)?;
    for pixel in frame.as_chunks_mut::<4>().0 {
        *pixel = clear.to_le_bytes();
    }
    for draw in draws {
        for y in draw.top..draw.bottom {
            for x in draw.left..draw.right {
                let paired_x = draw.left + ((x - draw.left) ^ 1);
                let offset = (y * FRAME_WIDTH + x) as usize * 4;
                let dst = &mut frame[offset..offset + 4];
                let result = SpritePixel {
                    mode: draw.layer.mode,
                    opacity: draw.layer.opacity,
                    has_alpha: draw.layer.has_alpha,
                    source: draw.sample(x, y),
                    neighbor: (paired_x < draw.right).then(|| draw.sample(paired_x, y)),
                    destination: u32::from_le_bytes((*dst).try_into().unwrap()),
                }
                .blend();
                dst.copy_from_slice(&result.to_le_bytes());
            }
        }
    }
    Ok(())
}
