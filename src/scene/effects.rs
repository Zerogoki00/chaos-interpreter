use super::time::{Ease, Tween};
use super::{decimal, Node};
use crate::image::ImageSurface;
use crate::render::LensMap;
use std::rc::Rc;

/// Native ASCII checksum used by `SetShade` (`0x438A80`) and `SetTone` (`0x438BC0`).
pub(crate) fn native_checksum(token: &[u8]) -> u32 {
    token
        .iter()
        .take_while(|&&b| !matches!(b, 0 | b' ' | b'\t'))
        .map(|&b| u32::from(if b >= 0x5A { b.wrapping_sub(32) } else { b }))
        .sum()
}

/// Color filter applied by `SetTone` (`0x438BC0` → `0x4533E0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToneKind {
    Monochrome,
    NegaPosi,
    Sepia,
    KitanoBlue,
}

impl ToneKind {
    /// Parse a native `SetTone` token. Returns `Some(None)` for `NULL` (clear),
    /// `Some(Some(kind))` for a recognized tone, and `None` for unrecognized tokens.
    pub(crate) fn parse(token: &[u8]) -> Option<Option<Self>> {
        match native_checksum(token) {
            315 => Some(None),
            759 => Some(Some(Self::Monochrome)),
            598 => Some(Some(Self::NegaPosi)),
            370 => Some(Some(Self::Sepia)),
            750 => Some(Some(Self::KitanoBlue)),
            _ => None,
        }
    }
}

/// Native BGRA luma formula (`0x4522C0`, `0x453510`, `0x453590`, `0x453630`).
/// Note the original engine's swapped R/B LUT weights on `[b, g, r, a]` memory layout:
/// `byte_549920[b] = (77 * b) >> 8`, `byte_549520[g] = (151 * g) >> 8`, `byte_549820[r] = (28 * r) >> 8`.
#[inline]
fn native_tone_luma(b: u8, g: u8, r: u8) -> u8 {
    let yb = (77u32 * u32::from(b)) >> 8;
    let yg = (151u32 * u32::from(g)) >> 8;
    let yr = (28u32 * u32::from(r)) >> 8;
    (yb + yg + yr).min(255) as u8
}

#[inline]
pub(crate) fn apply_tone_pixel(pixel: [u8; 4], tone: ToneKind) -> [u8; 4] {
    let [b, g, r, a] = pixel;
    match tone {
        ToneKind::Monochrome => {
            let y = native_tone_luma(b, g, r);
            [y, y, y, a]
        }
        ToneKind::NegaPosi => [255 - b, 255 - g, 255 - r, a],
        ToneKind::Sepia => {
            let y = native_tone_luma(b, g, r);
            let warm = y.saturating_add(30);
            [y, warm, warm, a]
        }
        ToneKind::KitanoBlue => {
            let y = native_tone_luma(b, g, r);
            [y.saturating_add(80), y.saturating_add(20), y, a]
        }
    }
}

pub(crate) fn apply_tone_argb(argb: u32, tone: ToneKind) -> u32 {
    u32::from_le_bytes(apply_tone_pixel(argb.to_le_bytes(), tone))
}

pub(crate) fn apply_tone_pixels(pixels: &mut [u8], tone: ToneKind) {
    for chunk in pixels.as_chunks_mut::<4>().0 {
        *chunk = apply_tone_pixel(*chunk, tone);
    }
}

/// Box-blur strength applied by `SetShade` (`0x438A80` → `0x453050`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadeLevel {
    ExtraLight,
    Light,
    Medium,
    SemiHeavy,
    Heavy,
    ExtraHeavy,
    NoMore,
}

impl ShadeLevel {
    /// Parse a native `SetShade` token. Returns `Some(None)` for `NULL`/`NONSHADE` (clear),
    /// `Some(Some(level))` for all 7 native strengths, and `None` for unrecognized tokens.
    /// Note that `NOMORE` (checksum 464) is the heaviest 32-pass blur, NOT clear.
    pub(crate) fn parse(token: &[u8]) -> Option<Option<Self>> {
        match native_checksum(token) {
            315 | 592 => Some(None),
            764 => Some(Some(Self::ExtraLight)),
            376 => Some(Some(Self::Light)),
            449 => Some(Some(Self::Medium)),
            683 => Some(Some(Self::SemiHeavy)),
            381 => Some(Some(Self::Heavy)),
            769 => Some(Some(Self::ExtraHeavy)),
            464 => Some(Some(Self::NoMore)),
            _ => None,
        }
    }

    pub const fn passes(self) -> u32 {
        match self {
            Self::ExtraLight => 1,
            Self::Light => 2,
            Self::Medium => 4,
            Self::SemiHeavy => 8,
            Self::Heavy => 16,
            Self::ExtraHeavy => 24,
            Self::NoMore => 32,
        }
    }
}

/// Exact native in-place Gauss-Seidel 3×3 box average (`0x453050`).
pub(crate) fn apply_shade_pixels(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    passes: u32,
) {
    if width < 3 || height < 3 || passes == 0 {
        return;
    }
    for _ in 0..passes {
        for y in 1..height - 1 {
            let row_prev = (y - 1) * stride;
            let row_curr = y * stride;
            let row_next = (y + 1) * stride;
            for x in 1..width - 1 {
                let x_prev = (x - 1) * 4;
                let x_curr = x * 4;
                let x_next = (x + 1) * 4;
                let mut out = [0u8; 4];
                for c in 0..4 {
                    let sum = u32::from(pixels[row_prev + x_prev + c])
                        + u32::from(pixels[row_prev + x_curr + c])
                        + u32::from(pixels[row_prev + x_next + c])
                        + u32::from(pixels[row_curr + x_prev + c])
                        + u32::from(pixels[row_curr + x_curr + c])
                        + u32::from(pixels[row_curr + x_next + c])
                        + u32::from(pixels[row_next + x_prev + c])
                        + u32::from(pixels[row_next + x_curr + c])
                        + u32::from(pixels[row_next + x_next + c]);
                    out[c] = (sum / 9) as u8;
                }
                pixels[row_curr + x_curr..row_curr + x_curr + 4].copy_from_slice(&out);
            }
        }
    }
    // Native border copy (`0x45336D..0x4533B5`): top/bottom rows first, then left column.
    // Note: native's right-column store at `0x4533AB..0x4533B4` writes `row[y][width] = row[y][width-1]`
    // (one past the row, overwritten by `row[y+1][0]`), leaving column `width - 1` untouched.
    let row_bytes = width * 4;
    let last_row = (height - 1) * stride;
    let prev_row = (height - 2) * stride;
    for i in 0..row_bytes {
        pixels[i] = pixels[stride + i];
        pixels[last_row + i] = pixels[prev_row + i];
    }
    for y in 0..height {
        let base = y * stride;
        for c in 0..4 {
            pixels[base + c] = pixels[base + 4 + c];
        }
    }
}

/// One ordered in-place `SetTone` or `SetShade` operation recorded by `SurfaceFilter`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FilterOp {
    Tone(ToneKind),
    Shade(ShadeLevel),
}

pub(crate) fn push_filter_op(ops: &mut Vec<FilterOp>, op: FilterOp) {
    // Three consecutive `NegaPosi` inversions are bit-identical to one while preserving
    // `tone = Some(NegaPosi)` and `shade_first`, keeping strobe loops bounded.
    if op == FilterOp::Tone(ToneKind::NegaPosi)
        && ops.len() >= 2
        && ops[ops.len() - 1] == op
        && ops[ops.len() - 2] == op
    {
        ops.pop();
        return;
    }
    ops.push(op);
}

pub(crate) fn apply_filter_op(surface: &mut ImageSurface, op: FilterOp) {
    match op {
        FilterOp::Tone(tone) => apply_tone_pixels(&mut surface.pixels, tone),
        FilterOp::Shade(shade) => apply_shade_pixels(
            &mut surface.pixels,
            surface.width as usize,
            surface.height as usize,
            surface.stride,
            shade.passes(),
        ),
    }
}

pub(crate) fn apply_filter_sequence(
    surface: &mut ImageSurface,
    ops: &[FilterOp],
    tone: Option<ToneKind>,
    shade: Option<ShadeLevel>,
    shade_first: bool,
) {
    if !ops.is_empty() {
        for &op in ops {
            apply_filter_op(surface, op);
        }
    } else if shade_first {
        if let Some(shade) = shade {
            apply_filter_op(surface, FilterOp::Shade(shade));
        }
        if let Some(tone) = tone {
            apply_filter_op(surface, FilterOp::Tone(tone));
        }
    } else {
        if let Some(tone) = tone {
            apply_filter_op(surface, FilterOp::Tone(tone));
        }
        if let Some(shade) = shade {
            apply_filter_op(surface, FilterOp::Shade(shade));
        }
    }
}

/// Tracks non-destructive `SetTone` / `SetShade` state and unedited surface backup (`0x453050` / `0x4533E0`).
#[derive(Clone, Default)]
pub(crate) struct SurfaceFilter {
    pub original: Option<Rc<ImageSurface>>,
    pub tone: Option<ToneKind>,
    pub shade: Option<ShadeLevel>,
    pub shade_first: bool,
    pub ops: Vec<FilterOp>,
}

impl SurfaceFilter {
    pub(crate) fn is_empty(&self) -> bool {
        self.ops.is_empty() && self.tone.is_none() && self.shade.is_none()
    }

    pub(crate) fn reset(&mut self) {
        self.original = None;
        self.tone = None;
        self.shade = None;
        self.shade_first = false;
        self.ops.clear();
    }

    /// Native `0x4533E0`: saves unedited backup on first filter, applies `tone` in-place on
    /// the current surface (so double `NegaPosi` re-inverts back to original), and on `NULL`
    /// restores the backup before re-applying any active `SetShade`.
    pub(crate) fn set_tone(&mut self, surface: &mut Rc<ImageSurface>, tone: Option<ToneKind>) {
        match tone {
            None => {
                self.tone = None;
                self.shade_first = false;
                self.ops.clear();
                if let Some(orig) = self.original.take() {
                    *surface = orig;
                    if let Some(shade) = self.shade {
                        self.set_shade(surface, Some(shade));
                    }
                }
            }
            Some(kind) => {
                if self.tone.is_none() && self.shade.is_some() {
                    self.shade_first = true;
                }
                self.tone = Some(kind);
                push_filter_op(&mut self.ops, FilterOp::Tone(kind));
                self.original.get_or_insert_with(|| Rc::clone(surface));
                let mut out = surface.clone_fresh();
                apply_tone_pixels(&mut out.pixels, kind);
                *surface = Rc::new(out);
            }
        }
    }

    /// Native `0x453050`: saves unedited backup on first filter, applies `shade` in-place on
    /// the current surface, and on `NULL`/`NONSHADE` restores the backup before re-applying any
    /// active `SetTone`.
    pub(crate) fn set_shade(&mut self, surface: &mut Rc<ImageSurface>, shade: Option<ShadeLevel>) {
        match shade {
            None => {
                self.shade = None;
                self.shade_first = false;
                self.ops.clear();
                if let Some(orig) = self.original.take() {
                    *surface = orig;
                    if let Some(tone) = self.tone {
                        self.set_tone(surface, Some(tone));
                    }
                }
            }
            Some(level) => {
                if self.shade.is_none() && self.tone.is_some() {
                    self.shade_first = false;
                }
                self.shade = Some(level);
                push_filter_op(&mut self.ops, FilterOp::Shade(level));
                self.original.get_or_insert_with(|| Rc::clone(surface));
                let mut out = surface.clone_fresh();
                apply_shade_pixels(
                    &mut out.pixels,
                    out.width as usize,
                    out.height as usize,
                    out.stride,
                    level.passes(),
                );
                *surface = Rc::new(out);
            }
        }
    }

    /// Rebuild `surface` from its unedited backup (used during snapshot restore).
    pub(crate) fn rebuild(&mut self, surface: &mut Rc<ImageSurface>) {
        if self.is_empty() {
            if let Some(orig) = self.original.take() {
                *surface = orig;
            }
            return;
        }
        let orig = self.original.get_or_insert_with(|| Rc::clone(surface));
        let mut out = orig.clone_fresh();
        apply_filter_sequence(&mut out, &self.ops, self.tone, self.shade, self.shade_first);
        *surface = Rc::new(out);
    }
}

/// One cubic Bezier curve segment in screen coordinates (`0x43E740` / `0x411980`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BezierSegment {
    pub p0: [i32; 2],
    pub c1: [i32; 2],
    pub c2: [i32; 2],
    pub p3: [i32; 2],
}

/// Active `BezierMove` spline motion (`0x43E740` / `0x445790`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BezierMove {
    pub start: u64,
    pub end: u64,
    pub ease: Ease,
    pub segments: Vec<BezierSegment>,
}

impl BezierMove {
    pub(crate) fn left(&self, now: u64) -> u64 {
        self.end.saturating_sub(now)
    }

    pub(crate) fn duration(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub(crate) fn sample(&self, now: u64) -> [i32; 2] {
        let Some(last) = self.segments.last() else {
            return [0, 0];
        };
        if now >= self.end || self.end <= self.start {
            return last.p3;
        }
        if now <= self.start {
            return self.segments[0].p0;
        }
        let total_steps = self.segments.len() * 1024;
        let t_norm = now.saturating_sub(self.start) as f64 / (self.end - self.start) as f64;
        let progress = self.ease.fraction(t_norm);
        let idx =
            ((total_steps - 1) as f64 * progress).clamp(0.0, (total_steps - 1) as f64) as usize;
        let seg = &self.segments[idx / 1024];
        let u = (idx % 1024) as f64 / 1024.0;
        let omt = 1.0 - u;
        let b0 = omt * omt * omt;
        let b1 = 3.0 * omt * omt * u;
        let b2 = 3.0 * omt * u * u;
        let b3 = u * u * u;
        let x = (b0 * f64::from(seg.p0[0])
            + b1 * f64::from(seg.c1[0])
            + b2 * f64::from(seg.c2[0])
            + b3 * f64::from(seg.p3[0])) as i32;
        let y = (b0 * f64::from(seg.p0[1])
            + b1 * f64::from(seg.c1[1])
            + b2 * f64::from(seg.c2[1])
            + b3 * f64::from(seg.p3[1])) as i32;
        [x, y]
    }
}

fn parse_bezier_coord(
    raw: &[u8],
    origin: i32,
    resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
) -> Option<i32> {
    let tok = raw.trim_ascii();
    if let Some(rest) = tok.strip_prefix(b"@") {
        if rest.starts_with(b"$") || rest.starts_with(b"#") {
            let v = resolve_var(rest)?;
            Some(origin.wrapping_add(v as i32))
        } else {
            Some(origin.wrapping_add(decimal(rest)))
        }
    } else if tok.starts_with(b"$") || tok.starts_with(b"#") {
        if let Some(v) = resolve_var(tok) {
            Some(v as i32)
        } else {
            Some(decimal(tok))
        }
    } else {
        Some(decimal(tok))
    }
}

fn parse_bezier_pair(
    s: &[u8],
    mut pos: usize,
    open: u8,
    close: u8,
    origin: [i32; 2],
    resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
) -> Option<([i32; 2], usize)> {
    if s.get(pos) != Some(&open) {
        return None;
    }
    pos += 1;
    let comma = s[pos..].iter().position(|&b| b == b',')? + pos;
    let end = s[comma + 1..].iter().position(|&b| b == close)? + comma + 1;
    let x = parse_bezier_coord(&s[pos..comma], origin[0], resolve_var)?;
    let y = parse_bezier_coord(&s[comma + 1..end], origin[1], resolve_var)?;
    Some(([x, y], end + 1))
}

/// Parse a `BezierMove` point list (`0x43E740`), tolerating extra `{...}` control groups
/// (such as the 3-brace typo in `ch00_000_tg体験版.nss:147`).
pub(crate) fn parse_bezier_segments(
    points: &[u8],
    origin: [i32; 2],
    resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
) -> Option<Vec<BezierSegment>> {
    let mut pos = points.iter().position(|&b| b == b'(')?;
    let (mut p0, next_pos) = parse_bezier_pair(points, pos, b'(', b')', origin, resolve_var)?;
    pos = next_pos;
    let mut segments = Vec::new();
    while pos < points.len() {
        let Some(rel) = points[pos..].iter().position(|&b| b == b'{' || b == b'(') else {
            break;
        };
        pos += rel;
        let mut c1_opt = None;
        let mut c2_opt = None;
        // Consume up to two `{cx, cy}` control points and skip any extra `{...}` until next `(`.
        while pos < points.len() && points[pos] == b'{' {
            let (pt, after) = parse_bezier_pair(points, pos, b'{', b'}', origin, resolve_var)?;
            if c1_opt.is_none() {
                c1_opt = Some(pt);
            } else if c2_opt.is_none() {
                c2_opt = Some(pt);
            }
            pos = after;
            let Some(next_rel) = points[pos..].iter().position(|&b| b == b'{' || b == b'(') else {
                pos = points.len();
                break;
            };
            pos += next_rel;
        }
        if pos >= points.len() || points[pos] != b'(' {
            break;
        }
        let (p3, after) = parse_bezier_pair(points, pos, b'(', b')', origin, resolve_var)?;
        pos = after;
        let (c1, c2) = match (c1_opt, c2_opt) {
            (Some(a), Some(b)) => (a, b),
            (Some(a), None) => (a, a),
            _ => (p0, p3),
        };
        segments.push(BezierSegment { p0, c1, c2, p3 });
        p0 = p3;
    }
    (!segments.is_empty()).then_some(segments)
}

/// Active `Shake` oscillation (`0x4373C0` / `0x4401E0` / `0x446500`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShakeState {
    pub start: u64,
    pub end: u64,
    pub from: [i32; 2],
    pub to: [i32; 2],
    pub period: i32,
    pub ease: Ease,
    pub interval_ms: i64,
    pub last_flip_ms: u64,
    pub sign: i32,
    pub offset: [i32; 2],
}

impl ShakeState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        now: u64,
        duration: i32,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        period: i32,
        ease: Ease,
    ) -> Option<Self> {
        if duration <= 0 || !(0..=1000).contains(&period) {
            return None;
        }
        let interval_ms = if period == 0 {
            -1
        } else {
            (1000.0 / (f64::from(period) / 1000.0 * 60.0)) as i64
        };
        Some(Self {
            start: now,
            end: now.saturating_add(duration as u64),
            from: [x1, y1],
            to: [x2, y2],
            period,
            ease,
            interval_ms,
            last_flip_ms: now,
            sign: 1,
            offset: [0, 0],
        })
    }

    pub(crate) fn left(&self, now: u64) -> u64 {
        self.end.saturating_sub(now)
    }

    pub(crate) fn duration(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    /// Advance the shake state to `now`. Returns `false` once finished.
    pub(crate) fn advance(&mut self, now: u64) -> bool {
        if now >= self.end || self.end <= self.start {
            self.offset = [0, 0];
            return false;
        }
        let amp = Tween {
            start: self.start,
            end: self.end,
            from: self.from,
            to: self.to,
            ease: self.ease,
        }
        .value(now);
        let elapsed = now as i64 - self.last_flip_ms as i64;
        if self.interval_ms < 0 || elapsed > self.interval_ms {
            self.offset = [self.sign * amp[0], self.sign * amp[1]];
            self.sign = -self.sign;
            self.last_flip_ms = now;
        }
        true
    }
}

/// Motion-trail state configured by `SetBlur(target, enabled, samples, level, delay_ms)` (`0x44E840`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlurState {
    pub samples: u8,
    pub level: i32,
    pub delay_ms: u64,
    pub last_move: Option<Tween<3>>,
    pub last_bezier: Option<BezierMove>,
    pub last_rotate: Option<Tween<3>>,
    pub last_zoom: Option<Tween<2>>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BlurPose {
    pub x: i32,
    pub y: i32,
    pub zoom: [i32; 2],
    pub rotation: [f64; 3],
    pub rot_int: [i32; 3],
}

impl BlurState {
    pub(crate) fn new(samples: i32, level: i32, delay_ms: i32) -> Option<Self> {
        if !(1..=3).contains(&samples) || !(1..=1000).contains(&level) || delay_ms < 0 {
            return None;
        }
        Some(Self {
            samples: samples as u8,
            level,
            delay_ms: delay_ms as u64,
            last_move: None,
            last_bezier: None,
            last_rotate: None,
            last_zoom: None,
        })
    }

    pub(crate) fn trail_opacity(&self, base_opacity: u8) -> u8 {
        ((f64::from(base_opacity) / 1000.0) * f64::from(self.level)).clamp(0.0, 255.0) as u8
    }

    /// Evaluate the historical pose at `sample_time` for one motion-trail echo (`0x44EAE0`).
    pub(crate) fn sample_pose(&self, node: &Node, sample_time: u64) -> BlurPose {
        let (x, y) = if let Some(b) = &self.last_bezier {
            let p = b.sample(sample_time);
            (p[0], p[1])
        } else if let Some(m) = self.last_move {
            let p = if sample_time <= m.start {
                m.from
            } else {
                m.value(sample_time)
            };
            (p[0], p[1])
        } else {
            (node.x, node.y)
        };
        let zoom = if let Some(z) = self.last_zoom {
            if sample_time <= z.start {
                z.from
            } else {
                z.value(sample_time)
            }
        } else {
            node.zoom
        };
        let (rotation, rot_int) = if let Some(r) = self.last_rotate {
            if sample_time <= r.start {
                (
                    [
                        f64::from(r.from[0]),
                        f64::from(r.from[1]),
                        f64::from(r.from[2]),
                    ],
                    r.from,
                )
            } else {
                (r.value_f64(sample_time), r.value(sample_time))
            }
        } else {
            (node.rotation, node.rot_int)
        };
        BlurPose {
            x,
            y,
            zoom,
            rotation,
            rot_int,
        }
    }

    /// Returns `true` while any trail sample lags behind the node's current pose.
    pub(crate) fn is_trailing(&self, node: &Node, now: u64) -> bool {
        let max_end = self
            .last_move
            .map_or(0, |t| t.end)
            .max(self.last_bezier.as_ref().map_or(0, |b| b.end))
            .max(self.last_rotate.map_or(0, |t| t.end))
            .max(self.last_zoom.map_or(0, |t| t.end));
        if max_end == 0 {
            return false;
        }
        let catch_up = max_end.saturating_add(u64::from(self.samples) * self.delay_ms);
        if now < catch_up {
            return true;
        }
        // Also check if the oldest sample still differs from the current pose.
        let oldest = self.sample_pose(
            node,
            now.saturating_sub(u64::from(self.samples) * self.delay_ms),
        );
        oldest.x != node.x
            || oldest.y != node.y
            || oldest.zoom != node.zoom
            || oldest.rot_int != node.rot_int
    }
}

/// Wave frequency presets for `DrawEffect` (`0x425640`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaveKind {
    LowWave,
    MiddleWave,
    HighWave,
    SuperWave,
}

impl WaveKind {
    pub(crate) fn parse(token: &[u8]) -> Option<Self> {
        let word = token
            .split(|b| matches!(b, b' ' | b'\t' | 0))
            .next()
            .unwrap_or_default();
        if word.eq_ignore_ascii_case(b"LowWave") {
            Some(Self::LowWave)
        } else if word.eq_ignore_ascii_case(b"MiddleWave") {
            Some(Self::MiddleWave)
        } else if word.eq_ignore_ascii_case(b"HighWave") {
            Some(Self::HighWave)
        } else if word.eq_ignore_ascii_case(b"SuperWave") {
            Some(Self::SuperWave)
        } else {
            None
        }
    }

    pub const fn frequency(self) -> u32 {
        match self {
            Self::LowWave => 64,
            Self::MiddleWave => 512,
            Self::HighWave => 1024,
            Self::SuperWave => 4096,
        }
    }
}

/// Active horizontal sine-wave distortion (`0x425640` / `0x4259B0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WaveState {
    pub kind: WaveKind,
    pub tween: Tween<1>,
    pub from: i32,
    pub to: i32,
    pub current_amp: i32,
    pub phase_offset: u8,
    pub last_step_ms: u64,
}

impl WaveState {
    pub(crate) fn new(
        now: u64,
        duration: i32,
        kind: WaveKind,
        from: i32,
        to: i32,
        ease: Ease,
        sprite_width: i32,
    ) -> Option<Self> {
        if !(0..=1000).contains(&from) || !(0..=1000).contains(&to) || sprite_width <= 0 {
            return None;
        }
        let half = f64::from(sprite_width >> 1);
        let amp_from = (half * f64::from(from) / 1000.0) as i32;
        let amp_to = (half * f64::from(to) / 1000.0) as i32;
        let tween = Tween::timed(now, duration, [amp_from], [amp_to], ease)
            .unwrap_or_else(|| Tween::finished(now, [amp_to]));
        Some(Self {
            kind,
            tween,
            from,
            to,
            current_amp: if duration > 0 { amp_from } else { amp_to },
            phase_offset: 0,
            last_step_ms: now,
        })
    }

    /// Advance wave animation. Returns `false` when the effect finished at `to == 0` and should be removed.
    pub(crate) fn advance(&mut self, now: u64) -> bool {
        let finished = self.tween.left(now) == 0;
        self.current_amp = self.tween.value(now)[0];
        if finished && self.to == 0 {
            return false;
        }
        let elapsed = now.saturating_sub(self.last_step_ms);
        if elapsed > 32 {
            let steps = (elapsed / 33).max(1);
            self.phase_offset = self.phase_offset.wrapping_add((steps & 0xFF) as u8);
            self.last_step_ms = now;
        }
        true
    }

    /// Compute the per-scanline horizontal shift table for `height` rows (`0x4259B0`).
    pub(crate) fn row_offsets(&self, height: usize) -> Vec<i16> {
        if height == 0 {
            return Vec::new();
        }
        let step_fp = (self.kind.frequency() << 16) / (height as u32).max(1);
        let amp = f64::from(self.current_amp);
        (0..height)
            .map(|y| {
                let base_phase = ((y as u32 * step_fp) >> 16) as u8;
                let phase = base_phase.wrapping_add(self.phase_offset);
                let s = (f64::from(phase) * std::f64::consts::PI * 0.0078125).sin();
                (s * amp) as i16
            })
            .collect()
    }
}

/// Shatter grid presets for `DrawEffect` (`0x426380`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitKind {
    SoftSplit,
    Split,
    HardSplit,
}

impl SplitKind {
    pub(crate) fn parse(token: &[u8]) -> Option<Self> {
        let word = token
            .split(|b| matches!(b, b' ' | b'\t' | 0))
            .next()
            .unwrap_or_default();
        if word.eq_ignore_ascii_case(b"SoftSplit") {
            Some(Self::SoftSplit)
        } else if word.eq_ignore_ascii_case(b"Split") {
            Some(Self::Split)
        } else if word.eq_ignore_ascii_case(b"HardSplit") {
            Some(Self::HardSplit)
        } else {
            None
        }
    }

    pub const fn grid(self) -> usize {
        match self {
            Self::SoftSplit => 4,
            Self::Split => 8,
            Self::HardSplit => 12,
        }
    }
}

/// One right-triangle shatter shard (`0x426380` / `0x46FB40`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitShard {
    /// Local triangle vertices around the shard's own center (`(x, y)` in pixels).
    pub local_xy: [[i32; 2]; 3],
    /// Texture coordinates `(u, v)` in pixels for the 3 triangle vertices.
    pub uv: [[u16; 2]; 3],
    /// Current screen-space center offset relative to the sprite's `(x, y)`.
    pub offset: [i32; 2],
    /// Accumulated `(rx, rz)` rotation degrees.
    pub rot_deg: [i32; 2],
    /// Per-tick velocity/rotation speed in `1..=3` (`0x42688B`).
    pub speed: i32,
    /// Alternating horizontal drift sign (`+1` or `-1`).
    pub alt_sign: i32,
}

/// Active triangular shatter animation (`0x426380` / `0x426A70`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SplitState {
    pub kind: SplitKind,
    pub tween: Tween<1>,
    pub from: i32,
    pub to: i32,
    pub start_y: i32,
    pub last_step_ms: u64,
    /// True once the shatter tween has reached `tween.end` with `end_y < 600` (`0x426D09`):
    /// shards remain frozen on screen without spinning further.
    pub settled: bool,
    pub shards: Vec<SplitShard>,
}

impl SplitState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        now: u64,
        duration: i32,
        kind: SplitKind,
        from: i32,
        to: i32,
        ease: Ease,
        sprite_w: i32,
        sprite_h: i32,
        start_y: i32,
    ) -> Option<Self> {
        if !(0..=1000).contains(&from)
            || !(0..=1000).contains(&to)
            || sprite_w <= 0
            || sprite_h <= 0
        {
            return None;
        }
        let grid = kind.grid();
        let cell_w = (sprite_w as usize / grid).max(1);
        let cell_h = (sprite_h as usize / grid).max(1);
        let mut shards = Vec::with_capacity((grid * grid * 2).min(300));
        // Deterministic LCG seeded from dimensions & grid so tests and snapshots stay reproducible.
        let mut rng: u32 = (sprite_w as u32)
            .wrapping_mul(2654435761)
            .wrapping_add((sprite_h as u32).wrapping_mul(2246822519))
            .wrapping_add(grid as u32 * 97);
        let mut next_rand = || -> u32 {
            rng = rng.wrapping_mul(1103515245).wrapping_add(12345);
            (rng >> 16) & 0x7FFF
        };
        let mut alt = 1i32;
        'outer: for gy in 0..grid {
            let y0 = gy * cell_h;
            let y1 = if gy + 1 == grid {
                (sprite_h as usize).saturating_sub(1)
            } else {
                ((gy + 1) * cell_h).min(sprite_h as usize - 1)
            };
            let h = (y1.saturating_sub(y0) + 1) as i32;
            let hh = h >> 1;
            for gx in 0..grid {
                let x0 = gx * cell_w;
                let x1 = if gx + 1 == grid {
                    (sprite_w as usize).saturating_sub(1)
                } else {
                    ((gx + 1) * cell_w).min(sprite_w as usize - 1)
                };
                let w = (x1.saturating_sub(x0) + 1) as i32;
                let hw = w >> 1;
                let cx = x0 as i32 + hw;
                let cy = y0 as i32 + hh;

                // Upper-left triangle: (x0, y0), (x1, y0), (x0, y1)
                if shards.len() >= 300 {
                    break 'outer;
                }
                let speed1 = (next_rand() % 3) as i32 + 1;
                shards.push(SplitShard {
                    local_xy: [[-hw, hh], [hw, hh], [-hw, -hh]],
                    uv: [
                        [x0 as u16, y0 as u16],
                        [x1 as u16, y0 as u16],
                        [x0 as u16, y1 as u16],
                    ],
                    offset: [cx, cy],
                    rot_deg: [0, 0],
                    speed: speed1,
                    alt_sign: alt,
                });
                alt = -alt;

                // Lower-right triangle: (x1, y0), (x1, y1), (x0, y1)
                if shards.len() >= 300 {
                    break 'outer;
                }
                let speed2 = (next_rand() % 3) as i32 + 1;
                shards.push(SplitShard {
                    local_xy: [[hw, hh], [hw, -hh], [-hw, -hh]],
                    uv: [
                        [x1 as u16, y0 as u16],
                        [x1 as u16, y1 as u16],
                        [x0 as u16, y1 as u16],
                    ],
                    offset: [cx, cy],
                    rot_deg: [0, 0],
                    speed: speed2,
                    alt_sign: alt,
                });
                alt = -alt;
            }
        }
        let target_from = start_y + ((600 - start_y) as f64 * f64::from(from) / 1000.0) as i32;
        let target_to = start_y + ((600 - start_y) as f64 * f64::from(to) / 1000.0) as i32;
        let tween = Tween::timed(now, duration, [target_from], [target_to], ease)
            .unwrap_or_else(|| Tween::finished(now, [target_to]));
        Some(Self {
            kind,
            tween,
            from,
            to,
            start_y,
            last_step_ms: now,
            settled: false,
            shards,
        })
    }

    /// Advance the shatter animation. Returns `(new_y, still_active)`.
    pub(crate) fn advance(&mut self, now: u64) -> (i32, bool) {
        if self.settled {
            return (self.tween.to[0], false);
        }
        let new_y = self.tween.value(now)[0];
        let step_now = now.min(self.tween.end);
        let elapsed = step_now.saturating_sub(self.last_step_ms);
        let ticks = (elapsed / 16) as i32;
        if ticks > 0 {
            for shard in &mut self.shards {
                let step = shard.speed * ticks;
                shard.rot_deg[0] = shard.rot_deg[0].wrapping_add(step);
                shard.rot_deg[1] = shard.rot_deg[1].wrapping_add(step);
                shard.offset[0] = shard.offset[0].saturating_add(shard.alt_sign * step);
                shard.offset[1] = shard.offset[1].saturating_add(step);
            }
            self.last_step_ms = self.last_step_ms.saturating_add(ticks as u64 * 16);
        }
        let active = self.tween.left(now) > 0;
        if !active {
            self.settled = true;
        }
        (new_y, active)
    }
}

/// Active `DrawEffect` attached to a drawable node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DrawEffectState {
    Wave(WaveState),
    Split(SplitState),
}

impl DrawEffectState {
    pub(crate) fn left(&self, now: u64) -> u64 {
        match self {
            Self::Wave(w) => w.tween.left(now),
            Self::Split(s) => s.tween.left(now),
        }
    }

    pub(crate) fn duration(&self) -> u64 {
        match self {
            Self::Wave(w) => w.tween.duration(),
            Self::Split(s) => s.tween.duration(),
        }
    }
}

/// Standalone `CreateEffect(..., "Lens")` scene object (`0x434EE0` / `0x428330`).
pub struct LensEffect {
    pub(crate) node: Node,
    pub width: u32,
    pub height: u32,
    pub curvature: f64,
    pub distance: f64,
    pub(crate) map: LensMap,
}

impl LensEffect {
    pub(crate) fn new(node: Node, size: u32, curvature: f64, distance: f64) -> Self {
        let map = LensMap::build(size, curvature, distance);
        Self {
            node,
            width: size,
            height: size,
            curvature,
            distance,
            map,
        }
    }
}

impl std::ops::Deref for LensEffect {
    type Target = Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}
