//! FreeType glyph rasterizer with CP932/Cyrillic decoding and native 8-way directional
//! outlines (`0x432EE0`, `0x433580`, `0x4336D0`).

use crate::image::ImageSurface;
use crate::vfs::{display_bytes, Vfs};
use anyhow::{Context, Result};
use freetype::face::{LoadFlag, StyleFlag};
use freetype::{Face, Library, Matrix, Vector};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Full style state matching native `SetFont` + inline `<FONT>` / `<I>` / `<U>` / `<S>` tags.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FontStyle {
    pub face: Vec<u8>,
    pub size: i32,
    pub weight: i32,
    pub fill_rgb: u32,
    pub outline_rgb: u32,
    pub direction: u32,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
}

impl FontStyle {
    pub fn from_config(cfg: &crate::config::SystemConfig) -> Self {
        Self {
            face: cfg.font_face.clone(),
            size: cfg.font_size.max(1),
            weight: cfg.font_weight,
            fill_rgb: cfg.font_inline_rgb & 0x00FF_FFFF,
            outline_rgb: cfg.font_outline_rgb & 0x00FF_FFFF,
            direction: cfg.font_direction,
            italic: false,
            underline: false,
            strikeout: false,
        }
    }
}

/// Metrics and BGRA pixels for one cached rasterized glyph (`0x4336D0` + `0x432EE0`).
#[derive(Clone, Debug)]
pub struct RasterizedGlyph {
    pub width: i32,
    pub height: i32,
    /// Tightly packed BGRA pixels (`width * height * 4` bytes).
    pub pixels: Vec<u8>,
    /// Horizontal offset from pen X (`gmptGlyphOrigin.x`).
    pub origin_x: i32,
    /// Vertical offset from line top (`tmAscent - gmptGlyphOrigin.y`).
    pub top_offset: i32,
    /// Horizontal advance (`gmCellIncX`).
    pub cell_inc_x: i32,
    /// Font line height (`tmHeight`).
    pub line_height: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GlyphKey {
    style: FontStyle,
    code: u16,
}

enum LoadedFont {
    FreeType(Face),
    Fallback,
}

/// Per-scene FreeType font loader and rasterized glyph cache.
pub struct FontEngine {
    library: Option<Library>,
    vfs: std::sync::Arc<Vfs>,
    faces: HashMap<Vec<u8>, usize>,
    loaded: Vec<LoadedFont>,
    fallback_face: Option<usize>,
    glyphs: HashMap<GlyphKey, Rc<RasterizedGlyph>>,
}

impl FontEngine {
    pub fn new(vfs: std::sync::Arc<Vfs>) -> Self {
        let library = Library::init().ok();
        Self {
            library,
            vfs,
            faces: HashMap::new(),
            loaded: Vec::new(),
            fallback_face: None,
            glyphs: HashMap::new(),
        }
    }

    /// Decode a 1- or 2-byte CP932 guest character code (`u16`) to Unicode `char`.
    pub fn decode_cp932(code: u16) -> char {
        if code <= 0x7F {
            return code as u8 as char;
        }
        let bytes = if code <= 0xFF {
            [code as u8, 0]
        } else {
            code.to_be_bytes()
        };
        let slice = if code <= 0xFF {
            &bytes[..1]
        } else {
            &bytes[..2]
        };
        let (decoded, _) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(slice);
        decoded.chars().next().unwrap_or('\u{FFFD}')
    }

    /// Measure and rasterize one CP932 glyph, caching by `(FontStyle, code)`.
    pub fn rasterize(&mut self, style: &FontStyle, code: u16) -> Rc<RasterizedGlyph> {
        let key = GlyphKey {
            style: style.clone(),
            code,
        };
        if let Some(cached) = self.glyphs.get(&key) {
            return Rc::clone(cached);
        }

        let face_idx = self.resolve_face_index(&style.face);
        let ch = Self::decode_cp932(code);
        let missing_in_primary = !ch.is_whitespace()
            && matches!(
                &self.loaded[face_idx],
                LoadedFont::FreeType(face) if face.get_char_index(ch as usize).unwrap_or(0) == 0
            );
        let effective_idx = if missing_in_primary {
            let fb_idx = self.resolve_fallback_face_index();
            if fb_idx != face_idx
                && matches!(
                    &self.loaded[fb_idx],
                    LoadedFont::FreeType(face) if face.get_char_index(ch as usize).unwrap_or(0) != 0
                )
            {
                fb_idx
            } else {
                face_idx
            }
        } else {
            face_idx
        };
        let glyph = match &mut self.loaded[effective_idx] {
            LoadedFont::FreeType(face) => rasterize_freetype(face, style, code),
            LoadedFont::Fallback => rasterize_fallback(style, code),
        };
        let rc = Rc::new(glyph);
        self.glyphs.insert(key, Rc::clone(&rc));
        rc
    }

    /// Approximate line height for `style` (used for empty lines / `<BR>`).
    pub fn line_height(&mut self, style: &FontStyle) -> i32 {
        self.rasterize(style, b' ' as u16)
            .line_height
            .max(style.size.max(1))
    }

    fn resolve_face_index(&mut self, face_name: &[u8]) -> usize {
        if let Some(&idx) = self.faces.get(face_name) {
            return idx;
        }
        let loaded = self.load_face(face_name);
        let idx = self.loaded.len();
        self.loaded.push(loaded);
        self.faces.insert(face_name.to_vec(), idx);
        idx
    }

    fn resolve_fallback_face_index(&mut self) -> usize {
        if let Some(idx) = self.fallback_face {
            return idx;
        }
        let loaded = self.load_face(b"");
        let idx = self.loaded.len();
        self.loaded.push(loaded);
        self.fallback_face = Some(idx);
        idx
    }

    fn load_face(&self, face_name: &[u8]) -> LoadedFont {
        let Some(lib) = &self.library else {
            return LoadedFont::Fallback;
        };

        // 1. Try matching a font file inside the mounted VFS `system/` (and root) directory.
        let mut candidates: Vec<Vec<u8>> = Vec::new();
        if !face_name.is_empty() {
            for ext in [b".ttf".as_slice(), b".otf", b".ttc"] {
                let mut p = Vec::with_capacity(7 + face_name.len() + ext.len());
                p.extend_from_slice(b"system/");
                p.extend_from_slice(face_name);
                p.extend_from_slice(ext);
                candidates.push(p);
                let mut root_p = Vec::with_capacity(face_name.len() + ext.len());
                root_p.extend_from_slice(face_name);
                root_p.extend_from_slice(ext);
                candidates.push(root_p);
            }
        }
        // Installed game defaults: ArialTahomaUnicod MS (covers Cyrillic, Japanese, Latin),
        // then As-NovaRegular.
        candidates.push(b"system/ArialTahomaUnicod MS.ttf".to_vec());
        candidates.push(b"ArialTahomaUnicod MS.ttf".to_vec());
        candidates.push(b"system/As-NovaRegular.ttf".to_vec());

        for candidate in &candidates {
            if let Ok(Some(loose_path)) = self.vfs.find_loose(candidate) {
                if let Ok(face) = lib.new_face(&loose_path, 0) {
                    return LoadedFont::FreeType(face);
                }
            }
            if let Ok(Some(asset)) = self.vfs.find(candidate) {
                if let Ok(bytes) = asset.read_all() {
                    if let Ok(face) = lib.new_memory_face(Rc::new(bytes), 0) {
                        return LoadedFont::FreeType(face);
                    }
                }
            }
        }

        // 2. Fallback to system TTF/OTF/TTC fonts on Linux (important for synthetic tempdir tests).
        for sys_path in system_font_candidates() {
            if sys_path.exists() {
                if let Ok(face) = lib.new_face(&sys_path, 0) {
                    return LoadedFont::FreeType(face);
                }
            }
        }

        LoadedFont::Fallback
    }
}

fn system_font_candidates() -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("/usr/share/fonts/TTF/DejaVuSans.ttf"),
        PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
        PathBuf::from("/usr/share/fonts/OTF/ipaexg.ttf"),
        PathBuf::from("/usr/share/fonts/wenquanyi/wqy-zenhei/wqy-zenhei.ttc"),
        PathBuf::from("/usr/share/fonts/noto/NotoSans-Regular.ttf"),
        PathBuf::from("/usr/share/fonts/liberation/LiberationSans-Regular.ttf"),
        PathBuf::from("/usr/share/fonts/liberation/LiberationSerif-Bold.ttf"),
        PathBuf::from("/usr/share/fonts/TTF/Iosevka-ExtendedBold.ttf"),
    ];
    // Keep scanning lightweight: if none of the known paths exist, inspect one level under
    // `/usr/share/fonts`.
    if !paths.iter().any(|p| p.exists()) {
        if let Ok(entries) = std::fs::read_dir(Path::new("/usr/share/fonts")) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    if let Ok(sub) = std::fs::read_dir(&p) {
                        for f in sub.flatten() {
                            let fp = f.path();
                            if fp.extension().is_some_and(|e| {
                                e.eq_ignore_ascii_case("ttf")
                                    || e.eq_ignore_ascii_case("otf")
                                    || e.eq_ignore_ascii_case("ttc")
                            }) {
                                paths.push(fp);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    paths
}

fn rasterize_freetype(face: &mut Face, style: &FontStyle, code: u16) -> RasterizedGlyph {
    let size = style.size.max(1);
    let _ = face.set_pixel_sizes(0, size as u32);

    // Apply synthetic italic shear (`<I>`) or reset transform to identity.
    let mut matrix = if style.italic {
        Matrix {
            xx: 1 << 16,
            xy: 0x3800, // ~12.5 deg forward slant
            yx: 0,
            yy: 1 << 16,
        }
    } else {
        Matrix {
            xx: 1 << 16,
            xy: 0,
            yx: 0,
            yy: 1 << 16,
        }
    };
    let mut delta = Vector { x: 0, y: 0 };
    face.set_transform(&mut matrix, &mut delta);

    let ch = FontEngine::decode_cp932(code);
    let loaded = face
        .load_char(ch as usize, LoadFlag::RENDER | LoadFlag::TARGET_NORMAL)
        .is_ok();

    let (ascent, line_height) = face
        .size_metrics()
        .map(|m| {
            let asc = ((m.ascender + 32) >> 6) as i32;
            let desc = ((m.descender - 32) >> 6) as i32;
            let h = (((m.height + 32) >> 6) as i32).max(asc - desc).max(size);
            (asc.max(0), h)
        })
        .unwrap_or((size * 4 / 5, size));

    if !loaded {
        return rasterize_fallback(style, code);
    }

    let slot = face.glyph();
    let bitmap = slot.bitmap();
    let raw_w = bitmap.width().max(0) as usize;
    let raw_h = bitmap.rows().max(0) as usize;
    let pitch = bitmap.pitch();
    let buffer = bitmap.buffer();

    let raw_adv = ((slot.advance().x + 32) >> 6) as i32;
    let default_adv = if code > 0xFF { size } else { (size / 2).max(1) };
    let cell_inc_x = if raw_adv > 0 { raw_adv } else { default_adv };
    let origin_x = slot.bitmap_left();
    let top_offset = ascent - slot.bitmap_top();

    // Convert FreeType 8-bit alpha (`0..=255`) into native GDI `GGO_GRAY8_BITMAP` levels (`0..=64`).
    let mut gray = vec![0u8; raw_w * raw_h];
    for y in 0..raw_h {
        let row_off = if pitch >= 0 {
            y * (pitch as usize)
        } else {
            (raw_h - 1 - y) * ((-pitch) as usize)
        };
        for x in 0..raw_w {
            let a = buffer.get(row_off + x).copied().unwrap_or(0);
            gray[y * raw_w + x] = alpha_to_gray64(a);
        }
    }

    // Synthetic bold when requested weight >= 600 and the loaded face is regular.
    let (bw, bh, gray) = if style.weight >= 600
        && !face.style_flags().contains(StyleFlag::BOLD)
        && raw_w > 0
        && raw_h > 0
    {
        let nw = raw_w + 1;
        let mut bold = vec![0u8; nw * raw_h];
        for y in 0..raw_h {
            for x in 0..raw_w {
                let g = gray[y * raw_w + x];
                bold[y * nw + x] = bold[y * nw + x].max(g);
                bold[y * nw + x + 1] = bold[y * nw + x + 1].max(g);
            }
        }
        (nw, raw_h, bold)
    } else {
        (raw_w, raw_h, gray)
    };

    compose_native_glyph(
        &gray,
        bw,
        bh,
        origin_x,
        top_offset,
        cell_inc_x,
        ascent,
        line_height,
        style,
    )
}

/// Deterministic fallback glyph when no TrueType/OpenType font is available at all.
fn rasterize_fallback(style: &FontStyle, code: u16) -> RasterizedGlyph {
    let size = style.size.max(4);
    let is_wide = code > 0xFF;
    let cell_inc_x = if is_wide { size } else { (size / 2).max(2) };
    let line_height = size + (size / 5).max(1);
    let ascent = (size * 4 / 5).max(1);

    let is_space = matches!(code, 0x20 | 0x09 | 0x8140);
    if is_space {
        return compose_native_glyph(&[], 0, 0, 0, ascent, cell_inc_x, ascent, line_height, style);
    }

    let bw = (cell_inc_x - 2).max(2) as usize;
    let bh = (ascent - 1).max(2) as usize;
    let mut gray = vec![0u8; bw * bh];
    // Simple crisp glyph box so tests verify real painted pixels even without system fonts.
    for y in 0..bh {
        for x in 0..bw {
            if y == 0 || y + 1 == bh || x == 0 || x + 1 == bw {
                gray[y * bw + x] = 64;
            }
        }
    }
    compose_native_glyph(&gray, bw, bh, 1, 1, cell_inc_x, ascent, line_height, style)
}

#[inline]
fn alpha_to_gray64(a: u8) -> u8 {
    if a == 0 {
        0
    } else {
        (((u32::from(a) * 64 + 127) / 255).clamp(1, 64)) as u8
    }
}

/// Composite a `0..=64` grayscale glyph bitmap using native `0x432EE0`'s exact 8-way directional
/// outline passes, plus optional `<U>` underline and `<S>` strikeout strokes.
#[allow(clippy::too_many_arguments)]
fn compose_native_glyph(
    gray: &[u8],
    bw: usize,
    bh: usize,
    origin_x: i32,
    top_offset: i32,
    cell_inc_x: i32,
    ascent: i32,
    line_height: i32,
    style: &FontStyle,
) -> RasterizedGlyph {
    let dir = style.direction;
    let fill = rgb_to_bgr(style.fill_rgb);
    let outline = rgb_to_bgr(style.outline_rgb);

    let (mut out_w, mut out_h, mut pixels, mut out_origin_x, mut out_top) = if bw == 0 || bh == 0 {
        (0usize, 0usize, Vec::new(), origin_x, top_offset)
    } else if dir == 0 {
        let mut buf = vec![0u8; bw * bh * 4];
        for y in 0..bh {
            for x in 0..bw {
                let g = gray[y * bw + x];
                if g != 0 {
                    let dst = (y * bw + x) * 4;
                    let alpha = (u32::from(g) * 4 + 31).min(255) as u8;
                    buf[dst] = fill[0];
                    buf[dst + 1] = fill[1];
                    buf[dst + 2] = fill[2];
                    buf[dst + 3] = alpha;
                }
            }
        }
        (bw, bh, buf, origin_x, top_offset)
    } else {
        let ow = bw + 4;
        let oh = bh + 4;
        let mut buf = vec![0u8; ow * oh * 4];
        let fill_x = usize::from((dir & 0x0010) != 0);
        let fill_y = usize::from((dir & 0x1000) != 0);

        let mut stamp_outline = |ox: usize, oy: usize| {
            for y in 0..bh {
                for x in 0..bw {
                    let g = gray[y * bw + x];
                    if g != 0 {
                        let dst = ((y + oy) * ow + (x + ox)) * 4;
                        let alpha = (u32::from(g) * 4).saturating_sub(1).min(255) as u8;
                        if buf[dst + 3] != 0 {
                            // Native 0x4330D0..0x433429 saturating RGB add over prior outline pass.
                            buf[dst] = buf[dst].saturating_add(outline[0]);
                            buf[dst + 1] = buf[dst + 1].saturating_add(outline[1]);
                            buf[dst + 2] = buf[dst + 2].saturating_add(outline[2]);
                            buf[dst + 3] = buf[dst + 3].max(alpha);
                        } else {
                            buf[dst] = outline[0];
                            buf[dst + 1] = outline[1];
                            buf[dst + 2] = outline[2];
                            buf[dst + 3] = alpha;
                        }
                    }
                }
            }
        };

        let around = dir == 0x1111;
        // Exact native pass conditions from 0x432EE0:
        if around || ((dir & 0x0100) != 0 && (dir & 0x0001) != 0) {
            stamp_outline(fill_x + 1, fill_y + 1);
        }
        if around || ((dir & 0x0100) != 0 && (dir & 0x0001) == 0) {
            stamp_outline(0, fill_y + 1);
        }
        if around || ((dir & 0x0100) == 0 && (dir & 0x0001) != 0) {
            stamp_outline(fill_x + 1, 0);
        }
        if around || (dir & 0x1000) != 0 || (dir & 0x0010) != 0 {
            stamp_outline(0, 0);
        }

        // Final fill pass at `(fill_x, fill_y)`.
        for y in 0..bh {
            for x in 0..bw {
                let g = gray[y * bw + x];
                if g != 0 {
                    let dst = ((y + fill_y) * ow + (x + fill_x)) * 4;
                    let alpha = (u32::from(g) * 4 + 31).min(255) as u8;
                    buf[dst] = fill[0];
                    buf[dst + 1] = fill[1];
                    buf[dst + 2] = fill[2];
                    buf[dst + 3] = alpha;
                }
            }
        }

        (ow, oh, buf, origin_x, top_offset)
    };

    // Apply `<U>` underline and/or `<S>` strikeout bars across `[0..cell_inc_x)`.
    if (style.underline || style.strikeout) && cell_inc_x > 0 {
        let mut min_x = if out_w > 0 { out_origin_x.min(0) } else { 0 };
        let mut max_x = if out_w > 0 {
            (out_origin_x + out_w as i32).max(cell_inc_x)
        } else {
            cell_inc_x
        };
        let underline_y = (ascent + 1).clamp(0, line_height.saturating_sub(1));
        let strike_y = (ascent / 2).max(0);
        let mut min_y = if out_h > 0 { out_top } else { line_height };
        let mut max_y = if out_h > 0 { out_top + out_h as i32 } else { 0 };
        if style.underline {
            min_y = min_y.min(underline_y);
            max_y = max_y.max(underline_y + 2);
        }
        if style.strikeout {
            min_y = min_y.min(strike_y);
            max_y = max_y.max(strike_y + 2);
        }
        min_x = min_x.min(0);
        max_x = max_x.max(cell_inc_x);
        let new_w = (max_x - min_x).max(0) as usize;
        let new_h = (max_y - min_y).max(0) as usize;
        if new_w > 0 && new_h > 0 {
            let mut expanded = vec![0u8; new_w * new_h * 4];
            if out_w > 0 && out_h > 0 {
                let dx = (out_origin_x - min_x) as usize;
                let dy = (out_top - min_y) as usize;
                for y in 0..out_h {
                    let src_row = y * out_w * 4;
                    let dst_row = ((y + dy) * new_w + dx) * 4;
                    expanded[dst_row..dst_row + out_w * 4]
                        .copy_from_slice(&pixels[src_row..src_row + out_w * 4]);
                }
            }
            let bar_x0 = (0 - min_x) as usize;
            let bar_x1 = (cell_inc_x - min_x) as usize;
            let mut draw_bar = |bar_y: i32| {
                let y0 = (bar_y - min_y) as usize;
                if dir != 0 && y0 + 1 < new_h {
                    for x in bar_x0..bar_x1 {
                        let dst = ((y0 + 1) * new_w + x) * 4;
                        if expanded[dst + 3] == 0 {
                            expanded[dst] = outline[0];
                            expanded[dst + 1] = outline[1];
                            expanded[dst + 2] = outline[2];
                            expanded[dst + 3] = 255;
                        }
                    }
                }
                if y0 < new_h {
                    for x in bar_x0..bar_x1 {
                        let dst = (y0 * new_w + x) * 4;
                        expanded[dst] = fill[0];
                        expanded[dst + 1] = fill[1];
                        expanded[dst + 2] = fill[2];
                        expanded[dst + 3] = 255;
                    }
                }
            };
            if style.underline {
                draw_bar(underline_y);
            }
            if style.strikeout {
                draw_bar(strike_y);
            }
            out_w = new_w;
            out_h = new_h;
            pixels = expanded;
            out_origin_x = min_x;
            out_top = min_y;
        }
    }

    RasterizedGlyph {
        width: out_w as i32,
        height: out_h as i32,
        pixels,
        origin_x: out_origin_x,
        top_offset: out_top,
        cell_inc_x,
        line_height,
    }
}

#[inline]
fn rgb_to_bgr(rgb: u32) -> [u8; 3] {
    [
        (rgb & 0xFF) as u8,
        ((rgb >> 8) & 0xFF) as u8,
        ((rgb >> 16) & 0xFF) as u8,
    ]
}

/// Alpha-composite a rasterized glyph onto a destination BGRA text `ImageSurface` at pen `(x, y)`.
pub fn blit_glyph(dst: &mut ImageSurface, x: i32, y: i32, glyph: &RasterizedGlyph) {
    if glyph.width <= 0 || glyph.height <= 0 || dst.width <= 0 || dst.height <= 0 {
        return;
    }
    let dst_x0 = x.saturating_add(glyph.origin_x);
    let dst_y0 = y.saturating_add(glyph.top_offset);
    let gw = glyph.width as usize;
    let gh = glyph.height as usize;

    for sy in 0..gh {
        let dy = dst_y0 + sy as i32;
        if dy < 0 || dy >= dst.height {
            continue;
        }
        let dst_row = dy as usize * dst.stride;
        let src_row = sy * gw * 4;
        for sx in 0..gw {
            let dx = dst_x0 + sx as i32;
            if dx < 0 || dx >= dst.width {
                continue;
            }
            let si = src_row + sx * 4;
            let sa = glyph.pixels[si + 3];
            if sa == 0 {
                continue;
            }
            let di = dst_row + dx as usize * 4;
            let da = dst.pixels[di + 3];
            if sa == 255 || da == 0 {
                dst.pixels[di..di + 4].copy_from_slice(&glyph.pixels[si..si + 4]);
            } else {
                // Porter-Duff source-over (straight alpha) so adjacent glyph outlines merge cleanly.
                let sa_u = u32::from(sa);
                let inv_sa = 255 - sa_u;
                let da_u = u32::from(da);
                let out_a = sa_u + (da_u * inv_sa + 127) / 255;
                if let Some(denom) = std::num::NonZeroU32::new(out_a) {
                    let denom = denom.get();
                    for c in 0..3 {
                        let sc = u32::from(glyph.pixels[si + c]);
                        let dc = u32::from(dst.pixels[di + c]);
                        let num = sc * sa_u + (dc * da_u * inv_sa + 127) / 255;
                        dst.pixels[di + c] = ((num + denom / 2) / denom).min(255) as u8;
                    }
                    dst.pixels[di + 3] = denom.min(255) as u8;
                }
            }
        }
    }
    dst.mark_dirty();
}

/// Validate a font face name for diagnostics without panicking.
pub fn format_face(face: &[u8]) -> String {
    display_bytes(face).into_owned()
}

/// Allocate a transparent BGRA text surface of `(width, height)`.
pub fn allocate_text_surface(width: i32, height: i32) -> Result<ImageSurface> {
    let w = width.max(1);
    let h = height.max(1);
    ImageSurface::allocate(w, h, i64::from(w), true)
        .with_context(|| format!("allocating {w}x{h} text surface"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::guest_bytes;
    use tempfile::tempdir;

    #[test]
    fn decodes_cp932_cyrillic_and_japanese_code_units() -> Result<()> {
        // CP932 Cyrillic 'Я' = 0x845F, 'а' = 0x8470, Japanese 'あ' = 0x82A0.
        let ya = guest_bytes("Я")?;
        assert_eq!(ya.len(), 2);
        assert_eq!(
            FontEngine::decode_cp932(u16::from_be_bytes([ya[0], ya[1]])),
            'Я'
        );
        let a_jp = guest_bytes("あ")?;
        assert_eq!(
            FontEngine::decode_cp932(u16::from_be_bytes([a_jp[0], a_jp[1]])),
            'あ'
        );
        assert_eq!(FontEngine::decode_cp932(b'A' as u16), 'A');
        Ok(())
    }

    #[test]
    fn rasterizes_plain_and_8way_outlined_glyphs() -> Result<()> {
        let dir = tempdir()?;
        let vfs = Vfs::mount(dir.path())?;
        let mut engine = FontEngine::new(vfs);

        let plain_style = FontStyle {
            face: b"ArialTahomaUnicod MS".to_vec(),
            size: 20,
            weight: 500,
            fill_rgb: 0x00FF_FFFF,
            outline_rgb: 0x0000_0000,
            direction: 0,
            italic: false,
            underline: false,
            strikeout: false,
        };
        let plain = engine.rasterize(&plain_style, b'A' as u16);
        assert!(plain.width > 0 && plain.height > 0);
        assert!(plain.cell_inc_x > 0);
        assert!(plain
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] > 0 && p[2] == 255));

        let around_style = FontStyle {
            outline_rgb: 0x0010_2030,
            direction: 0x1111, // AROUND
            ..plain_style.clone()
        };
        let around = engine.rasterize(&around_style, b'A' as u16);
        assert_eq!(around.width, plain.width + 4);
        assert_eq!(around.height, plain.height + 4);
        // Both fill (white) and outline (non-white nonzero alpha) pixels must exist.
        assert!(around
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] > 0 && p[0] == 255 && p[1] == 255 && p[2] == 255));
        assert!(around
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] > 0 && (p[0] != 255 || p[1] != 255 || p[2] != 255)));

        // Blitting onto a text surface paints visible pixels.
        let mut surface = allocate_text_surface(64, 64)?;
        blit_glyph(&mut surface, 8, 8, &around);
        assert!(surface.pixels.as_chunks::<4>().0.iter().any(|p| p[3] > 0));
        Ok(())
    }
}
