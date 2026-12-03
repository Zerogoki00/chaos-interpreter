use super::{
    cube::{render_cube_cpu, CubeSpec},
    quad::{LensMap, ScanSpan},
    BlendMode, SpritePixel,
};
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

/// Source texture backing a per-scanline [`Surface::Spans`] draw.
#[derive(Clone, Copy, Debug)]
pub enum SpanSource<'a> {
    Solid(u32),
    Bgra {
        pixels: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
        key: Option<SurfaceKey>,
    },
}

impl<'a> SpanSource<'a> {
    pub fn from_image(image: &'a ImageSurface) -> Self {
        Self::Bgra {
            pixels: &image.pixels,
            width: image.width as u32,
            height: image.height as u32,
            stride: image.stride,
            key: Some(image.surface_key()),
        }
    }
}

#[derive(Clone, Copy, Debug)]
#[allow(clippy::large_enum_variant)]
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
    /// Cropped sub-rectangle (`SetChip`) of a BGRA surface drawn onto an axis-aligned destination.
    SubRect {
        pixels: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
        key: Option<SurfaceKey>,
        src_x: u32,
        src_y: u32,
        src_width: u32,
        src_height: u32,
    },
    /// Per-scanline span table (`Rotate`, `CreateCamera`, `Wave`, `Split` shards).
    Spans {
        source: SpanSource<'a>,
        spans: &'a [ScanSpan],
        min_y: u16,
    },
    /// 3D textured room cube (`CreateCube`), rendered at 800 × 600 before compositing.
    Cube(CubeSpec<'a>),
    /// Spherical framebuffer warp (`CreateEffect(..., "Lens")`).
    ///
    /// `origin` is the unzoomed sprite position (`[sprite+0xc], [sprite+0x10]`) from which Pass 1
    /// (`0x4322A0`) warps framebuffer pixels into the `map.width × map.height` surface before Pass 2
    /// (`0x432778`) blits that surface onto `layer.destination` (which includes `Zoom`).
    Lens {
        map: &'a LensMap,
        origin: (i32, i32),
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
        let color = sample_rect_surface(self.surface, self.destination, x, y, mask_x_coordinate);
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

/// 16.16 UV parameters for an axis-aligned bilinear-smoothed rectangle draw.
#[derive(Clone, Copy, Debug)]
pub(super) struct RectUvParams {
    pub u0: i32,
    pub du_dx: i32,
    pub v0: i32,
    pub dv_dy: i32,
}

impl RectUvParams {
    /// Compute exact native 16.16 UV stepping (`0x471BC3`) for an axis-aligned rect.
    pub(super) fn compute(
        dest: Rect,
        clip_left: u32,
        clip_top: u32,
        src_x: u32,
        src_y: u32,
        src_w: u32,
        src_h: u32,
    ) -> Self {
        let last_x = src_w.saturating_sub(1);
        let du_dx = if dest.width == src_w || dest.width == last_x {
            0x1_0000i32
        } else {
            ((u64::from(last_x) << 16) / u64::from(dest.width)) as i32
        };
        let last_y = src_h.saturating_sub(1);
        let dv_dy = if dest.height == src_h || dest.height == last_y {
            0x1_0000i32
        } else {
            ((u64::from(last_y) << 16) / u64::from(dest.height)) as i32
        };
        let dx0 = i64::from(clip_left) - i64::from(dest.x);
        let dy0 = i64::from(clip_top) - i64::from(dest.y);
        let u0 = ((i64::from(src_x) << 16) + dx0 * i64::from(du_dx)) as i32;
        let v0 = ((i64::from(src_y) << 16) + dy0 * i64::from(dv_dy)) as i32;
        Self {
            u0,
            du_dx,
            v0,
            dv_dy,
        }
    }
}

/// Read one BGRA pixel at `(x, y)` or return `0` outside `[0..width, 0..height)` (matching native zero guard rows).
#[inline]
fn read_bgra_or_zero(pixels: &[u8], width: u32, height: u32, stride: usize, x: i32, y: i32) -> u32 {
    if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
        return 0;
    }
    let off = y as usize * stride + x as usize * 4;
    u32::from_le_bytes(pixels[off..off + 4].try_into().unwrap())
}

/// Read one BGRA pixel clamped to `[0..width-1, 0..height-1]`.
#[inline]
fn read_bgra_clamped(pixels: &[u8], width: u32, height: u32, stride: usize, x: i32, y: i32) -> u32 {
    let cx = x.clamp(0, width as i32 - 1) as usize;
    let cy = y.clamp(0, height as i32 - 1) as usize;
    let off = cy * stride + cx * 4;
    u32::from_le_bytes(pixels[off..off + 4].try_into().unwrap())
}

/// Exact native 2×2 integer bilinear texel filter (`0x41AFB0` / `0x41EEE0`).
#[inline]
pub(super) fn sample_bilinear_native(
    pixels: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    u: i32,
    v: i32,
) -> u32 {
    let x0 = u >> 16;
    let y0 = v >> 16;
    let fx = ((u >> 8) & 0xFF) as u32;
    let inv_fx = 255 - fx;
    let fy = ((v >> 8) & 0xFF) as u32;
    let inv_fy = 255 - fy;
    let p00 = read_bgra_or_zero(pixels, width, height, stride, x0, y0).to_le_bytes();
    let p10 = read_bgra_or_zero(pixels, width, height, stride, x0 + 1, y0).to_le_bytes();
    let p01 = read_bgra_or_zero(pixels, width, height, stride, x0, y0 + 1).to_le_bytes();
    let p11 = read_bgra_or_zero(pixels, width, height, stride, x0 + 1, y0 + 1).to_le_bytes();
    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = ((u32::from(p00[c]) * inv_fx) >> 8) + ((u32::from(p10[c]) * fx) >> 8);
        let bot = ((u32::from(p01[c]) * inv_fx) >> 8) + ((u32::from(p11[c]) * fx) >> 8);
        out[c] = (((top * inv_fy) >> 8) + ((bot * fy) >> 8)).min(255) as u8;
    }
    u32::from_le_bytes(out)
}

/// Exact native Normal-mode blend after bilinear filtering (`0x41B409..0x41B595` & `0x41EEE0`).
#[inline]
fn blend_smoothed_normal(
    src: u32,
    partner: Option<u32>,
    dst: u32,
    opacity: u8,
    has_alpha: bool,
) -> u32 {
    if opacity == 0 {
        return dst;
    }
    if opacity == 255 {
        if !has_alpha {
            return src;
        }
        let raw_a = src >> 24;
        if let Some(p) = partner {
            let p_a = p >> 24;
            if raw_a == 0 && p_a == 0 {
                return dst;
            }
            let bumped_a = (raw_a + 4).min(255);
            let p_bumped_a = (p_a + 4).min(255);
            let bumped_src = (src & 0x00FF_FFFF) | (bumped_a << 24);
            // Exact native `0x41B7B4..0x41B7CF`: saturating `+4` alpha bump followed by `0xFF00FF00` fast copy.
            if bumped_a == 255 && p_bumped_a == 255 {
                return bumped_src;
            }
            let s = bumped_src.to_le_bytes();
            let d = dst.to_le_bytes();
            let w = bumped_a as i32;
            return u32::from_le_bytes(std::array::from_fn(|i| {
                (i32::from(d[i]) + (((i32::from(s[i]) - i32::from(d[i])) * w) >> 8)).clamp(0, 255)
                    as u8
            }));
        }
        // Odd tail (`0x41B564`): no `+4` alpha bump and no `0xFB` fast copy.
        let s = src.to_le_bytes();
        let d = dst.to_le_bytes();
        let w = raw_a as i32;
        return u32::from_le_bytes(std::array::from_fn(|i| {
            (i32::from(d[i]) + (((i32::from(s[i]) - i32::from(d[i])) * w) >> 8)).clamp(0, 255) as u8
        }));
    }
    // Partial opacity (`0x41EEE0`): no `+4` bump.
    let w = if has_alpha {
        ((src >> 24) * u32::from(opacity)) >> 8
    } else {
        u32::from(opacity)
    } as i32;
    let s = src.to_le_bytes();
    let d = dst.to_le_bytes();
    u32::from_le_bytes(std::array::from_fn(|i| {
        (i32::from(d[i]) + (((i32::from(s[i]) - i32::from(d[i])) * w) >> 8)).clamp(0, 255) as u8
    }))
}

impl Draw<'_> {
    fn sample(&self, x: u32, y: u32) -> u32 {
        sample_rect_surface(
            self.layer.surface,
            self.layer.destination,
            x,
            y,
            sample_coordinate,
        )
    }

    pub(super) fn rect_bilinear_params(&self) -> Option<RectUvParams> {
        if !self.layer.smoothing || self.layer.mode != BlendMode::Normal {
            return None;
        }
        let (sx, sy, sw, sh) = match self.layer.surface {
            Surface::Bgra { width, height, .. } => (0, 0, width, height),
            Surface::SubRect {
                src_x,
                src_y,
                src_width,
                src_height,
                ..
            } => (src_x, src_y, src_width, src_height),
            Surface::Cube(_) => (0, 0, FRAME_WIDTH, FRAME_HEIGHT),
            Surface::Solid(_) | Surface::Spans { .. } | Surface::Lens { .. } => return None,
        };
        let params =
            RectUvParams::compute(self.layer.destination, self.left, self.top, sx, sy, sw, sh);
        // Native `0x41B5A5` bypasses bilinear completely when `dv_dx == 0 && du_dx == 0x10000`.
        if params.du_dx == 0x1_0000 {
            None
        } else {
            Some(params)
        }
    }

    fn effects(&self, x: u32, y: u32, pixel: SpritePixel, span_left: u32, span_right: u32) -> u32 {
        let mask = self.layer.mask.map(|m| m.sample(x, y));
        let source = pixel.source.to_le_bytes();
        let dest = pixel.destination.to_le_bytes();
        let mut weight = [0; 4];
        if let Some(transition) = &self.layer.transition {
            let map = sample_rect_surface(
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
            let pair_x = span_left + ((x - span_left) ^ 1);
            if pair_x < span_right {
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
                mask = m.sample(span_left, y);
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
        !matches!(
            self.layer.surface,
            Surface::Spans { .. } | Surface::Lens { .. }
        ) && self.layer.mask.is_some()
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
        carry[lane] = self.effects(x, y, pixel, self.left, self.right);
        carry[lane]
    }

    pub(super) fn unscaled_x(&self) -> bool {
        match self.layer.surface {
            Surface::Bgra { width, .. } => self.layer.destination.width == width,
            Surface::SubRect { src_width, .. } => self.layer.destination.width == src_width,
            Surface::Cube(_) => self.layer.destination.width == FRAME_WIDTH,
            Surface::Lens { map, .. } => self.layer.destination.width == map.width,
            Surface::Solid(_) => true,
            Surface::Spans { .. } => false,
        }
    }
}

pub(super) type CoordinateMap = fn(u32, i32, u32, u32) -> u32;

fn sample_rect_surface(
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
        Surface::SubRect {
            pixels,
            stride,
            src_x,
            src_y,
            src_width,
            src_height,
            ..
        } => {
            let sx = src_x + horizontal(x, destination.x, destination.width, src_width);
            let sy = src_y + sample_coordinate(y, destination.y, destination.height, src_height);
            let i = sy as usize * stride + sx as usize * 4;
            u32::from_le_bytes(pixels[i..i + 4].try_into().unwrap())
        }
        Surface::Spans { .. } | Surface::Cube(_) | Surface::Lens { .. } => 0,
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

pub(super) fn lens_y_coordinate(y: u32, origin: i32, extent: u32, height: u32) -> u32 {
    let local = (i64::from(y) - i64::from(origin)) as u64;
    let last = height - 1;
    let dy = extent.saturating_sub(1);
    // Native `0x471C84`: the bottom horizontal edge explicitly registers `v = height - 1`.
    if dy > 0 && local == u64::from(dy) {
        return last;
    }
    // Native `0x471D9E`: snap vertical step to 1.0 when `|dy - (height - 1)| <= 1`.
    let step = if dy == 0 || dy.abs_diff(last) <= 1 {
        1 << 16
    } else {
        (u64::from(last) << 16) / u64::from(dy)
    };
    ((local * step) >> 16) as u32
}

fn validate_bgra(pixels: &[u8], width: u32, height: u32, stride: usize) -> Result<()> {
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
    Ok(())
}

fn validate_surface(surface: Surface<'_>) -> Result<()> {
    match surface {
        Surface::Solid(_) => Ok(()),
        Surface::Bgra {
            pixels,
            width,
            height,
            stride,
            ..
        } => validate_bgra(pixels, width, height, stride),
        Surface::SubRect {
            pixels,
            width,
            height,
            stride,
            src_x,
            src_y,
            src_width,
            src_height,
            ..
        } => {
            validate_bgra(pixels, width, height, stride)?;
            ensure!(
                src_width > 0
                    && src_height > 0
                    && src_x.saturating_add(src_width) <= width
                    && src_y.saturating_add(src_height) <= height,
                "invalid SubRect source bounds"
            );
            Ok(())
        }
        Surface::Spans { source, .. } => match source {
            SpanSource::Solid(_) => Ok(()),
            SpanSource::Bgra {
                pixels,
                width,
                height,
                stride,
                ..
            } => validate_bgra(pixels, width, height, stride),
        },
        Surface::Cube(cube) => {
            let size = cube.faces[0].size;
            ensure!(size > 0, "empty Cube face");
            for face in &cube.faces {
                ensure!(face.size == size, "mismatched Cube face dimensions");
                validate_bgra(face.pixels, face.size, face.size, face.stride)?;
            }
            Ok(())
        }
        Surface::Lens { map: lens, .. } => {
            ensure!(
                lens.width > 0
                    && lens.width == lens.height
                    && lens.bytes.len() == lens.width as usize * lens.height as usize * 8,
                "invalid LensMap dimensions or buffer length"
            );
            Ok(())
        }
    }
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
        if let Surface::Spans { spans, min_y, .. } = layer.surface {
            if spans.is_empty() {
                continue;
            }
            let span_top = i64::from(min_y);
            let span_bottom = span_top + spans.len() as i64;
            top = top.max(span_top);
            bottom = bottom.min(span_bottom);
            for r in layer
                .clip
                .into_iter()
                .chain(layer.mask.map(|m| m.destination))
            {
                left = left.max(i64::from(r.x));
                top = top.max(i64::from(r.y));
                right = right.min(i64::from(r.x) + i64::from(r.width));
                bottom = bottom.min(i64::from(r.y) + i64::from(r.height));
            }
        } else {
            for r in std::iter::once(layer.destination)
                .chain(layer.clip)
                .chain(layer.mask.map(|m| m.destination))
            {
                left = left.max(i64::from(r.x));
                top = top.max(i64::from(r.y));
                right = right.min(i64::from(r.x) + i64::from(r.width));
                bottom = bottom.min(i64::from(r.y) + i64::from(r.height));
            }
        }
        if left >= right || top >= bottom {
            continue;
        }
        validate_surface(layer.surface)?;
        if let Some(m) = layer.mask {
            validate_surface(m.surface)?;
        }
        if let Some(t) = &layer.transition {
            validate_surface(t.surface)?;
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

fn composite_rect_draw(draw: &Draw<'_>, frame: &mut [u8]) {
    if let Some(uv) = draw.rect_bilinear_params() {
        let (pixels, width, height, stride) = match draw.layer.surface {
            Surface::Bgra {
                pixels,
                width,
                height,
                stride,
                ..
            }
            | Surface::SubRect {
                pixels,
                width,
                height,
                stride,
                ..
            } => (pixels, width, height, stride),
            _ => unreachable!("rect_bilinear_params only succeeds for image surfaces"),
        };
        let has_effects = draw.layer.mask.is_some() || draw.layer.transition.is_some();
        for y in draw.top..draw.bottom {
            let v = uv
                .v0
                .wrapping_add(((y - draw.top) as i32).wrapping_mul(uv.dv_dy));
            for x in draw.left..draw.right {
                let paired_x = draw.left + ((x - draw.left) ^ 1);
                let u = uv
                    .u0
                    .wrapping_add(((x - draw.left) as i32).wrapping_mul(uv.du_dx));
                let src = sample_bilinear_native(pixels, width, height, stride, u, v);
                let partner = (paired_x < draw.right).then(|| {
                    let pu = uv
                        .u0
                        .wrapping_add(((paired_x - draw.left) as i32).wrapping_mul(uv.du_dx));
                    sample_bilinear_native(pixels, width, height, stride, pu, v)
                });
                let offset = (y * FRAME_WIDTH + x) as usize * 4;
                let dst_word = u32::from_le_bytes(frame[offset..offset + 4].try_into().unwrap());
                let result = if has_effects {
                    let pixel = SpritePixel {
                        mode: draw.layer.mode,
                        opacity: draw.layer.opacity,
                        has_alpha: draw.layer.has_alpha,
                        source: src,
                        neighbor: partner,
                        destination: dst_word,
                    };
                    draw.effects(x, y, pixel, draw.left, draw.right)
                } else {
                    blend_smoothed_normal(
                        src,
                        partner,
                        dst_word,
                        draw.layer.opacity,
                        draw.layer.has_alpha,
                    )
                };
                frame[offset..offset + 4].copy_from_slice(&result.to_le_bytes());
            }
        }
        return;
    }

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
                draw.effects(x, y, pixel, draw.left, draw.right)
            };
            dst.copy_from_slice(&result.to_le_bytes());
        }
    }
}

fn composite_spans_draw(
    draw: &Draw<'_>,
    source: SpanSource<'_>,
    spans: &[ScanSpan],
    min_y: u16,
    frame: &mut [u8],
) {
    let has_effects = draw.layer.mask.is_some() || draw.layer.transition.is_some();
    let wants_smooth = draw.layer.smoothing && draw.layer.mode == BlendMode::Normal;
    for y in draw.top..draw.bottom {
        let Some(row_idx) = y.checked_sub(u32::from(min_y)) else {
            continue;
        };
        let Some(&span) = spans.get(row_idx as usize) else {
            continue;
        };
        if span.is_empty() {
            continue;
        }
        let sl = i32::from(span.x_left).max(draw.left as i32);
        let sr = i32::from(span.x_right).min(draw.right as i32);
        if sl >= sr {
            continue;
        }
        let span_left = sl as u32;
        let span_right = sr as u32;
        let row_smooth = wants_smooth
            && matches!(source, SpanSource::Bgra { .. })
            && !(span.dv_dx == 0 && span.du_dx == 0x1_0000);
        let sample_span = |px: u32| -> u32 {
            match source {
                SpanSource::Solid(color) => color,
                SpanSource::Bgra {
                    pixels,
                    width,
                    height,
                    stride,
                    ..
                } => {
                    let step = px as i32 - i32::from(span.x_left);
                    let u = span.u0.wrapping_add(step.wrapping_mul(span.du_dx));
                    let v = span.v0.wrapping_add(step.wrapping_mul(span.dv_dx));
                    if row_smooth {
                        sample_bilinear_native(pixels, width, height, stride, u, v)
                    } else {
                        read_bgra_clamped(pixels, width, height, stride, u >> 16, v >> 16)
                    }
                }
            }
        };
        for x in span_left..span_right {
            let paired_x = span_left + ((x - span_left) ^ 1);
            let src = sample_span(x);
            let partner = (paired_x < span_right).then(|| sample_span(paired_x));
            let offset = (y * FRAME_WIDTH + x) as usize * 4;
            let dst_word = u32::from_le_bytes(frame[offset..offset + 4].try_into().unwrap());
            let result = if row_smooth && !has_effects {
                blend_smoothed_normal(
                    src,
                    partner,
                    dst_word,
                    draw.layer.opacity,
                    draw.layer.has_alpha,
                )
            } else {
                let pixel = SpritePixel {
                    mode: draw.layer.mode,
                    opacity: draw.layer.opacity,
                    has_alpha: draw.layer.has_alpha,
                    source: src,
                    neighbor: partner,
                    destination: dst_word,
                };
                draw.effects(x, y, pixel, span_left, span_right)
            };
            frame[offset..offset + 4].copy_from_slice(&result.to_le_bytes());
        }
    }
}

/// Sample one warped framebuffer pixel matching `0x4322A0` + `0x432778` (`CreateEffect(..., "Lens")`).
///
/// Pass 1 (`0x4322A0`) warps visible framebuffer pixels at `(origin.0 + lx, y_screen)` into the
/// lens's `map.width × map.height` surface, starting at `y_screen = max(1, origin.1)` while writing
/// to `ly = max(origin.1, 0) - origin.1 + (y_screen - y_screen_start)` (leaving unwritten texels
/// black, including the final row `ly = ly_end` when `origin.1 <= 0`). Pass 2 (`0x432778`) then
/// blits that surface onto `dest` (applying `Zoom`, opacity, clip, mask, and transition).
#[inline]
fn sample_lens_pixel(
    snapshot: &[u8],
    lens: &LensMap,
    origin: (i32, i32),
    dest: Rect,
    x: u32,
    y: u32,
) -> u32 {
    let lx = mask_x_coordinate(x, dest.x, dest.width, lens.width) as i32;
    let ly = lens_y_coordinate(y, dest.y, dest.height, lens.height) as i32;

    let x0 = origin.0.max(0);
    let x_end = (origin.0 + lens.width as i32).min(FRAME_WIDTH as i32);
    let y0 = origin.1.max(0);
    let y_end = (origin.1 + lens.height as i32).min(FRAME_HEIGHT as i32);
    let y_screen_start = if y0 <= 0 { 1 } else { y0 };
    let lx_start = x0 - origin.0;
    let lx_end = x_end - origin.0;
    let ly_start = y0 - origin.1;
    let ly_end = ly_start + (y_end - y_screen_start).max(0);

    if lx < lx_start || lx >= lx_end || ly < ly_start || ly >= ly_end {
        return 0;
    }

    let warp_x = origin.0 + lx;
    let warp_y = y_screen_start + (ly - ly_start);
    let Some((ox, oy, [wx0, wx1, wy0, wy1])) = lens.sample_entry(lx as u32, ly as u32) else {
        let off = (warp_y as u32 * FRAME_WIDTH + warp_x as u32) as usize * 4;
        return u32::from_le_bytes(snapshot[off..off + 4].try_into().unwrap());
    };
    let sx = (warp_x + ox).clamp(1, FRAME_WIDTH as i32 - 1) as u32;
    let sy = (warp_y + oy).clamp(1, FRAME_HEIGHT as i32 - 1) as u32;
    let read = |px: u32, py: u32| -> [u8; 4] {
        let off = (py * FRAME_WIDTH + px) as usize * 4;
        snapshot[off..off + 4].try_into().unwrap()
    };
    let p00 = read(sx - 1, sy - 1);
    let p10 = read(sx, sy - 1);
    let p01 = read(sx - 1, sy);
    let p11 = read(sx, sy);
    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = ((u32::from(p00[c]) * wx0) >> 8) + ((u32::from(p10[c]) * wx1) >> 8);
        let bot = ((u32::from(p01[c]) * wx0) >> 8) + ((u32::from(p11[c]) * wx1) >> 8);
        out[c] = (((top * wy0) >> 8) + ((bot * wy1) >> 8)).min(255) as u8;
    }
    u32::from_le_bytes(out)
}

fn composite_lens_draw(draw: &Draw<'_>, lens: &LensMap, origin: (i32, i32), frame: &mut [u8]) {
    let snapshot = frame.to_vec();
    for y in draw.top..draw.bottom {
        for x in draw.left..draw.right {
            let paired_x = draw.left + ((x - draw.left) ^ 1);
            let src = sample_lens_pixel(&snapshot, lens, origin, draw.layer.destination, x, y);
            let partner = (paired_x < draw.right).then(|| {
                sample_lens_pixel(&snapshot, lens, origin, draw.layer.destination, paired_x, y)
            });
            let offset = (y * FRAME_WIDTH + x) as usize * 4;
            let dst_word = u32::from_le_bytes(frame[offset..offset + 4].try_into().unwrap());
            let pixel = SpritePixel {
                mode: draw.layer.mode,
                opacity: draw.layer.opacity,
                has_alpha: false,
                source: src,
                neighbor: partner,
                destination: dst_word,
            };
            let result = draw.effects(x, y, pixel, draw.left, draw.right);
            frame[offset..offset + 4].copy_from_slice(&result.to_le_bytes());
        }
    }
}

/// Composite back-to-front layers into the 800 × 600 top-down BGRA logical canvas.
pub fn compose_cpu(clear: u32, layers: &[Layer<'_>], frame: &mut [u8]) -> Result<()> {
    ensure!(frame.len() == FRAME_BYTES, "incorrect BGRA frame size");
    let draws = visible_draws(layers)?;
    for pixel in frame.as_chunks_mut::<4>().0 {
        *pixel = clear.to_le_bytes();
    }
    let mut cube_scratch: Option<Vec<u8>> = None;
    for draw in draws {
        match draw.layer.surface {
            Surface::Cube(cube) => {
                let buf = cube_scratch.get_or_insert_with(|| vec![0u8; FRAME_BYTES]);
                render_cube_cpu(&cube, buf);
                let mut resolved = draw;
                resolved.layer.surface = Surface::ephemeral_bgra(
                    buf,
                    FRAME_WIDTH,
                    FRAME_HEIGHT,
                    FRAME_WIDTH as usize * 4,
                );
                resolved.layer.has_alpha = false;
                composite_rect_draw(&resolved, frame);
            }
            Surface::Spans {
                source,
                spans,
                min_y,
            } => {
                composite_spans_draw(&draw, source, spans, min_y, frame);
            }
            Surface::Lens { map, origin } => {
                composite_lens_draw(&draw, map, origin, frame);
            }
            Surface::Solid(_) | Surface::Bgra { .. } | Surface::SubRect { .. } => {
                composite_rect_draw(&draw, frame);
            }
        }
    }
    Ok(())
}
