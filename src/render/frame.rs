use super::{BlendMode, SpritePixel};
use crate::image::{ImageSurface, SurfaceKey};
use anyhow::{ensure, Context, Result};

pub const FRAME_WIDTH: u32 = 800;
pub const FRAME_HEIGHT: u32 = 600;
pub const FRAME_BYTES: usize = FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 4;
pub const FRAME_CLEAR: u32 = 0xff00_0000;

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
    /// `key: Some(_)` opts into cross-frame GPU residency; `key: None` is ephemeral.
    Bgra {
        pixels: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
        key: Option<SurfaceKey>,
    },
}

impl<'a> Surface<'a> {
    pub fn from_image(image: &'a ImageSurface) -> Self {
        Self::Bgra {
            pixels: &image.pixels,
            width: image.width as u32,
            height: image.height as u32,
            stride: image.stride,
            key: Some(image.surface_key()),
        }
    }

    pub fn ephemeral_bgra(pixels: &'a [u8], width: u32, height: u32, stride: usize) -> Self {
        Self::Bgra {
            pixels,
            width,
            height,
            stride,
            key: None,
        }
    }
}

/// A screen-space CreateMask. Each BGRA channel weights the matching child channel.
#[derive(Clone, Copy, Debug)]
pub struct Mask<'a> {
    pub surface: Surface<'a>,
    pub destination: Rect,
}

impl Mask<'_> {
    fn sample(&self, x: u32, y: u32) -> u32 {
        let color = sample(self.surface, self.destination, x, y, mask_x_coordinate);
        if color >> 24 == 0 {
            0
        } else {
            color
        }
    }
}

/// A DrawTransition samples the mask's green channel through this native 256-entry table.
#[derive(Clone, Copy, Debug)]
pub struct Transition<'a> {
    pub surface: Surface<'a>,
    pub levels: [u8; 256],
}

impl<'a> Transition<'a> {
    /// `from`, `to` and `current` are byte levels. `edge` is the original script operand.
    pub fn new(
        surface: Surface<'a>,
        from: u8,
        to: u8,
        current: u8,
        edge: u16,
        advanced: bool,
    ) -> Self {
        // At construction 0x440440 starts the gradient at `from`. On a tick,
        // 0x446820 shifts one cell past the updated threshold before writing the ramp.
        let offset = if !advanced {
            0
        } else if to > from {
            1
        } else {
            -1
        };
        let threshold = i32::from(current) + offset;
        let levels = std::array::from_fn(|i| {
            let distance = i as i32 - threshold;
            if threshold < 0 {
                return 0;
            }
            if distance <= 0 {
                return 255;
            }
            let span = i64::from(threshold) * i64::from(edge);
            if span == 0 {
                return 0;
            }
            ((255 * span - i64::from(distance) * 65_025) / span).clamp(0, 255) as u8
        });
        Self { surface, levels }
    }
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
    pub smoothing: bool,
    pub mask: Option<Mask<'a>>,
    pub transition: Option<Transition<'a>>,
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
    fn sample(&self, x: u32, y: u32) -> u32 {
        sample(
            self.layer.surface,
            self.layer.destination,
            x,
            y,
            sample_coordinate,
        )
    }

    fn effects(&self, x: u32, y: u32, pixel: SpritePixel) -> u32 {
        let mask = self.layer.mask.map(|m| m.sample(x, y));
        let source = pixel.source.to_le_bytes();
        let dest = pixel.destination.to_le_bytes();
        let mut weight = [0; 4];
        if let Some(transition) = &self.layer.transition {
            let map = sample(
                transition.surface,
                self.layer.destination,
                x,
                y,
                sample_coordinate,
            );
            let level = u32::from(transition.levels[((map >> 8) & 255) as usize]);
            let mut opacity = (u32::from(pixel.opacity) * level) >> 8;
            if let Some(mask) = mask {
                opacity = (opacity * (mask & 255)) >> 8;
            } else if pixel.has_alpha && pixel.neighbor.is_none() && self.unscaled_x() {
                // The straight, odd alpha tail reads the low byte of the native table pointer.
                opacity = 0x30;
            }
            let alpha = if pixel.has_alpha {
                u32::from(source[3])
            } else {
                255
            };
            weight.fill((alpha * opacity) >> 8);
        } else if let (Some(m), Some(mut mask)) = (self.layer.mask, mask) {
            let pair_x = self.left + ((x - self.left) ^ 1);
            if pair_x < self.right {
                let other = m.sample(pair_x, y);
                if (mask | other) & 0x00ff_ffff == 0 {
                    return pixel.destination;
                }
                if !pixel.has_alpha
                    && pixel.opacity == 255
                    && (mask & other) & 0x00ff_ffff == 0x00ff_ffff
                {
                    return pixel.blend();
                }
            } else if pixel.has_alpha && self.unscaled_x() {
                // The native MMX odd tail reuses the first stencil word of this scanline.
                mask = m.sample(self.left, y);
            }
            for (weight, channel) in weight.iter_mut().zip(mask.to_le_bytes()) {
                *weight = u32::from(channel);
                if pixel.has_alpha {
                    *weight = (*weight * u32::from(source[3])) >> 8;
                }
                if pixel.opacity != 255 {
                    *weight = (*weight * u32::from(pixel.opacity)) >> 8;
                }
            }
        } else {
            return pixel.blend();
        }
        u32::from_le_bytes(std::array::from_fn(|i| {
            let (s, d, w) = (i32::from(source[i]), i32::from(dest[i]), weight[i] as i32);
            (match pixel.mode {
                BlendMode::Normal => d + (((s - d) * w) >> 8),
                BlendMode::Add => (d + ((s * w) >> 8)).min(255),
                BlendMode::Subtract => (d - ((s * w) >> 8)).max(0),
            }) as u8
        }))
    }

    pub(super) fn ordered_mask(&self) -> bool {
        self.layer.mask.is_some()
            && self.layer.transition.is_none()
            && !self.layer.has_alpha
            && self.layer.opacity == 255
            && self.layer.mode != BlendMode::Normal
            && self.unscaled_x()
    }

    fn ordered_pixel(&self, x: u32, y: u32, mut pixel: SpritePixel, carry: &mut [u32; 2]) -> u32 {
        let mask = self.layer.mask.unwrap();
        let lane = ((x - self.left) & 1) as usize;
        let other = self.left + ((x - self.left) ^ 1);
        if other < self.right {
            let a = mask.sample(x, y);
            let b = mask.sample(other, y);
            if (a | b) & 0x00ff_ffff == 0 {
                return pixel.destination;
            }
            if (a & b) & 0x00ff_ffff == 0x00ff_ffff {
                // The unscaled MMX shortcut keeps the preceding active pair in MM0.
                pixel.destination = carry[lane];
                carry[lane] = pixel.blend();
                return carry[lane];
            }
        } else {
            // MOVD on the odd tail clears the high lane of MM0 for the next scanline.
            carry[1] = 0;
        }
        carry[lane] = self.effects(x, y, pixel);
        carry[lane]
    }

    pub(super) fn unscaled_x(&self) -> bool {
        match self.layer.surface {
            Surface::Bgra { width, .. } => self.layer.destination.width == width,
            Surface::Solid(_) => true,
        }
    }
}

pub(super) type CoordinateMap = fn(u32, i32, u32, u32) -> u32;

fn sample(
    surface: Surface<'_>,
    destination: Rect,
    x: u32,
    y: u32,
    horizontal: CoordinateMap,
) -> u32 {
    match surface {
        Surface::Solid(color) => color,
        Surface::Bgra {
            pixels,
            width,
            height,
            stride,
            ..
        } => {
            let sx = horizontal(x, destination.x, destination.width, width);
            let sy = sample_coordinate(y, destination.y, destination.height, height);
            let i = sy as usize * stride + sx as usize * 4;
            u32::from_le_bytes(pixels[i..i + 4].try_into().unwrap())
        }
    }
}

pub(super) fn sample_coordinate(pixel: u32, origin: i32, extent: u32, source_size: u32) -> u32 {
    let local = (i64::from(pixel) - i64::from(origin)) as u64;
    (local * u64::from(source_size) / u64::from(extent)) as u32
}

pub(super) fn mask_x_coordinate(x: u32, origin: i32, span: u32, width: u32) -> u32 {
    let local = (i64::from(x) - i64::from(origin)) as u64;
    let last = width - 1;
    // The native quad's right vertex carries the last texel's U. At 0x471BC3 the
    // rasterizer truncates its 16.16 increment, with a unit step for a 1:1 span.
    let step = if span == width || span == last {
        1 << 16
    } else {
        (u64::from(last) << 16) / u64::from(span)
    };
    ((local * step) >> 16) as u32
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
        for r in std::iter::once(layer.destination)
            .chain(layer.clip)
            .chain(layer.mask.map(|m| m.destination))
        {
            left = left.max(i64::from(r.x));
            top = top.max(i64::from(r.y));
            right = right.min(i64::from(r.x) + i64::from(r.width));
            bottom = bottom.min(i64::from(r.y) + i64::from(r.height));
        }
        if left >= right || top >= bottom {
            continue;
        }
        for surface in std::iter::once(layer.surface)
            .chain(layer.mask.map(|m| m.surface))
            .chain(layer.transition.as_ref().map(|t| t.surface))
        {
            if let Surface::Bgra {
                pixels,
                width,
                height,
                stride,
                ..
            } = surface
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
        let ordered = draw.ordered_mask();
        // The x86 blitter leaves MM0 uninitialized on entry. Use a fresh zero pair
        // when no preceding partially masked pixel has established its value in this draw.
        let mut carry = [0; 2];
        for y in draw.top..draw.bottom {
            for x in draw.left..draw.right {
                let paired_x = draw.left + ((x - draw.left) ^ 1);
                let offset = (y * FRAME_WIDTH + x) as usize * 4;
                let dst = &mut frame[offset..offset + 4];
                let pixel = SpritePixel {
                    mode: draw.layer.mode,
                    opacity: draw.layer.opacity,
                    has_alpha: draw.layer.has_alpha,
                    source: draw.sample(x, y),
                    neighbor: (paired_x < draw.right).then(|| draw.sample(paired_x, y)),
                    destination: u32::from_le_bytes((*dst).try_into().unwrap()),
                };
                let result = if ordered {
                    draw.ordered_pixel(x, y, pixel, &mut carry)
                } else {
                    draw.effects(x, y, pixel)
                };
                dst.copy_from_slice(&result.to_le_bytes());
            }
        }
    }
    Ok(())
}
