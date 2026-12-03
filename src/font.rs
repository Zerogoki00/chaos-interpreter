//! FreeType glyph rasterizer with CP932/Cyrillic decoding and native 8-way directional
//! outlines (`0x432EE0`, `0x433580`, `0x4336D0`).

use crate::image::ImageSurface;
use crate::vfs::{display_bytes, AssetKey, Vfs};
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
            size: cfg.font_size,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GlyphKey {
    face_idx: usize,
    size: i32,
    weight: i32,
    fill_rgb: u32,
    outline_rgb: u32,
    direction: u32,
    flags: u8,
    code: u16,
}

impl GlyphKey {
    #[inline]
    fn new(face_idx: usize, style: &FontStyle, code: u16) -> Self {
        let flags = u8::from(style.italic)
            | (u8::from(style.underline) << 1)
            | (u8::from(style.strikeout) << 2);
        Self {
            face_idx,
            size: style.size,
            weight: style.weight,
            fill_rgb: style.fill_rgb,
            outline_rgb: style.outline_rgb,
            direction: style.direction,
            flags,
            code,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum FontIdentity {
    Loose(PathBuf),
    Asset(AssetKey),
    Fallback,
}

enum LoadedFont {
    FreeType {
        face: Face,
        metrics: Option<VerticalMetrics>,
    },
    Fallback,
}

/// Default upper bound on cached rasterized glyphs per [`FontEngine`].
pub const DEFAULT_MAX_CACHED_GLYPHS: usize = 8_192;
/// Default upper bound on cached rasterized glyph pixel bytes per [`FontEngine`] (16 MiB).
pub const DEFAULT_MAX_GLYPH_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of face-name aliases cached before refreshing the lookup table.
const MAX_FACE_ALIASES: usize = 256;

struct GlyphSlot {
    key: GlyphKey,
    glyph: Rc<RasterizedGlyph>,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// O(1) index-linked LRU cache bounded by both entry count and pixel byte budget.
struct GlyphLru {
    index: HashMap<GlyphKey, usize>,
    slots: Vec<Option<GlyphSlot>>,
    free_slots: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    cached_bytes: usize,
    max_glyphs: usize,
    max_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl GlyphLru {
    fn new(max_glyphs: usize, max_bytes: usize) -> Self {
        Self {
            index: HashMap::new(),
            slots: Vec::new(),
            free_slots: Vec::new(),
            head: None,
            tail: None,
            cached_bytes: 0,
            max_glyphs,
            max_bytes,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    fn len(&self) -> usize {
        self.index.len()
    }

    fn get(&mut self, key: &GlyphKey) -> Option<Rc<RasterizedGlyph>> {
        if let Some(&slot_idx) = self.index.get(key) {
            self.hits += 1;
            self.move_to_front(slot_idx);
            Some(Rc::clone(&self.slots[slot_idx].as_ref().unwrap().glyph))
        } else {
            self.misses += 1;
            None
        }
    }

    fn insert(&mut self, key: GlyphKey, glyph: Rc<RasterizedGlyph>) {
        let bytes = glyph.pixels.len();
        if self.max_glyphs == 0 || bytes > self.max_bytes {
            return;
        }
        if let Some(existing) = self.index.remove(&key) {
            self.unlink(existing);
            if let Some(old) = self.slots[existing].take() {
                self.cached_bytes -= old.bytes;
                self.free_slots.push(existing);
            }
        }
        while self.index.len() >= self.max_glyphs
            || self.cached_bytes.saturating_add(bytes) > self.max_bytes
        {
            if !self.evict_lru() {
                break;
            }
        }
        let slot = GlyphSlot {
            key,
            glyph,
            bytes,
            prev: None,
            next: self.head,
        };
        let slot_idx = if let Some(idx) = self.free_slots.pop() {
            self.slots[idx] = Some(slot);
            idx
        } else {
            let idx = self.slots.len();
            self.slots.push(Some(slot));
            idx
        };
        if let Some(old_head) = self.head {
            self.slots[old_head].as_mut().unwrap().prev = Some(slot_idx);
        } else {
            self.tail = Some(slot_idx);
        }
        self.head = Some(slot_idx);
        self.index.insert(key, slot_idx);
        self.cached_bytes += bytes;
    }

    fn unlink(&mut self, idx: usize) {
        let (prev, next) = {
            let slot = self.slots[idx].as_ref().unwrap();
            (slot.prev, slot.next)
        };
        match prev {
            Some(p) => self.slots[p].as_mut().unwrap().next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.slots[n].as_mut().unwrap().prev = prev,
            None => self.tail = prev,
        }
        let slot = self.slots[idx].as_mut().unwrap();
        slot.prev = None;
        slot.next = None;
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        let old_head = self.head;
        {
            let slot = self.slots[idx].as_mut().unwrap();
            slot.prev = None;
            slot.next = old_head;
        }
        if let Some(h) = old_head {
            self.slots[h].as_mut().unwrap().prev = Some(idx);
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn evict_lru(&mut self) -> bool {
        let Some(idx) = self.tail else {
            return false;
        };
        self.unlink(idx);
        let victim = self.slots[idx].take().unwrap();
        self.index.remove(&victim.key);
        self.cached_bytes -= victim.bytes;
        self.free_slots.push(idx);
        self.evictions += 1;
        true
    }
}

/// Unscaled vertical design metrics used for Windows GDI / Wine `LOGFONT.lfHeight` scaling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VerticalMetrics {
    units_per_em: u16,
    /// Design-unit ascent (`OS/2 usWinAscent`, or `hhea.Ascender` / `face.ascender` fallback).
    ascent: i32,
    /// Positive design-unit descent (`|i16(OS/2 usWinDescent)|`, or `-hhea.Descender` fallback).
    descent: i32,
}

impl VerticalMetrics {
    #[inline]
    fn cell_sum(self) -> i32 {
        self.ascent.saturating_add(self.descent)
    }
}

/// Prefix of FreeType's `TT_HoriHeader` (`<freetype/tttables.h>`), ABI-stable since FreeType 2.0.
#[repr(C)]
#[derive(Clone, Copy)]
struct TtHoriHeaderPrefix {
    version: freetype::ffi::FT_Fixed,
    ascender: freetype::ffi::FT_Short,
    descender: freetype::ffi::FT_Short,
    line_gap: freetype::ffi::FT_Short,
}

/// Default cell height used by Windows GDI / Wine when `LOGFONTA.lfHeight == 0` (`0x42C15D`).
pub(crate) const DEFAULT_GDI_HEIGHT: i32 = 16;
/// Maximum `y_ppem` accepted by FreeType (`FT_UShort::MAX`), matching Wine's `MAX_PPEM`.
const MAX_PPEM: u32 = u16::MAX as u32;
/// Upper bound on rasterized glyph `ppem` so adversarial/corrupt font sizes cannot OOM.
const MAX_RASTER_PPEM: u32 = 1024;

/// Diagnostic counters for [`FontEngine`]'s glyph and face caches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FontCacheStats {
    pub cached_glyphs: usize,
    pub cached_bytes: usize,
    pub max_glyphs: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub loaded_faces: usize,
    pub face_aliases: usize,
}

/// Per-scene FreeType font loader and LRU-bounded rasterized glyph cache.
pub struct FontEngine {
    library: Option<Library>,
    vfs: std::sync::Arc<Vfs>,
    faces: HashMap<Vec<u8>, usize>,
    loaded_by_id: HashMap<FontIdentity, usize>,
    loaded: Vec<LoadedFont>,
    fallback_face: Option<usize>,
    glyphs: GlyphLru,
}

impl FontEngine {
    pub fn new(vfs: std::sync::Arc<Vfs>) -> Self {
        Self::with_cache_limits(
            vfs,
            DEFAULT_MAX_CACHED_GLYPHS,
            DEFAULT_MAX_GLYPH_CACHE_BYTES,
        )
    }

    /// Construct a [`FontEngine`] with explicit glyph count and pixel byte LRU cache limits.
    pub fn with_cache_limits(
        vfs: std::sync::Arc<Vfs>,
        max_glyphs: usize,
        max_bytes: usize,
    ) -> Self {
        let library = Library::init().ok();
        Self {
            library,
            vfs,
            faces: HashMap::new(),
            loaded_by_id: HashMap::new(),
            loaded: Vec::new(),
            fallback_face: None,
            glyphs: GlyphLru::new(max_glyphs, max_bytes),
        }
    }

    /// Snapshot current glyph/face cache occupancy and hit/miss counters.
    pub fn cache_stats(&self) -> FontCacheStats {
        FontCacheStats {
            cached_glyphs: self.glyphs.len(),
            cached_bytes: self.glyphs.cached_bytes,
            max_glyphs: self.glyphs.max_glyphs,
            max_bytes: self.glyphs.max_bytes,
            hits: self.glyphs.hits,
            misses: self.glyphs.misses,
            evictions: self.glyphs.evictions,
            loaded_faces: self.loaded.len(),
            face_aliases: self.faces.len(),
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

    /// Measure and rasterize one CP932 glyph, caching by resolved `(face_idx, style, code)`.
    pub fn rasterize(&mut self, style: &FontStyle, code: u16) -> Rc<RasterizedGlyph> {
        let face_idx = self.resolve_face_index(&style.face);
        let key = GlyphKey::new(face_idx, style, code);
        if let Some(cached) = self.glyphs.get(&key) {
            return cached;
        }

        let ch = Self::decode_cp932(code);
        let missing_in_primary = !ch.is_whitespace()
            && matches!(
                &self.loaded[face_idx],
                LoadedFont::FreeType { face, .. }
                    if face.get_char_index(ch as usize).unwrap_or(0) == 0
            );
        let effective_idx = if missing_in_primary {
            let fb_idx = self.resolve_fallback_face_index();
            if fb_idx != face_idx
                && matches!(
                    &self.loaded[fb_idx],
                    LoadedFont::FreeType { face, .. }
                        if face.get_char_index(ch as usize).unwrap_or(0) != 0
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
            LoadedFont::FreeType { face, metrics } => {
                rasterize_freetype(face, *metrics, style, code)
            }
            LoadedFont::Fallback => rasterize_fallback(style, code),
        };
        let rc = Rc::new(glyph);
        self.glyphs.insert(key, Rc::clone(&rc));
        rc
    }

    /// GDI `tmHeight` for `style` (used as fallback when `y_spacing == 0` on empty lines).
    pub fn line_height(&mut self, style: &FontStyle) -> i32 {
        self.rasterize(style, b' ' as u16).line_height.max(1)
    }

    fn resolve_face_index(&mut self, face_name: &[u8]) -> usize {
        if let Some(&idx) = self.faces.get(face_name) {
            return idx;
        }
        let idx = self.load_or_reuse_face(face_name);
        if self.faces.len() >= MAX_FACE_ALIASES {
            self.faces.clear();
        }
        self.faces.insert(face_name.to_vec(), idx);
        idx
    }

    fn resolve_fallback_face_index(&mut self) -> usize {
        if let Some(idx) = self.fallback_face {
            return idx;
        }
        let idx = self.load_or_reuse_face(b"");
        self.fallback_face = Some(idx);
        idx
    }

    fn insert_loaded_face(&mut self, id: FontIdentity, loaded: LoadedFont) -> usize {
        let idx = self.loaded.len();
        self.loaded.push(loaded);
        self.loaded_by_id.insert(id, idx);
        idx
    }

    fn load_or_reuse_face(&mut self, face_name: &[u8]) -> usize {
        if self.library.is_none() {
            if let Some(&idx) = self.loaded_by_id.get(&FontIdentity::Fallback) {
                return idx;
            }
            return self.insert_loaded_face(FontIdentity::Fallback, LoadedFont::Fallback);
        }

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
                let id = FontIdentity::Loose(loose_path.clone());
                if let Some(&idx) = self.loaded_by_id.get(&id) {
                    return idx;
                }
                if let Some(lib) = self.library.as_ref() {
                    if let Ok(mut face) = lib.new_face(&loose_path, 0) {
                        let metrics = extract_vertical_metrics(&mut face);
                        return self.insert_loaded_face(id, LoadedFont::FreeType { face, metrics });
                    }
                }
            }
            if let Ok(Some(asset)) = self.vfs.find(candidate) {
                let id = FontIdentity::Asset(asset.cache_key());
                if let Some(&idx) = self.loaded_by_id.get(&id) {
                    return idx;
                }
                if let Ok(bytes) = asset.read_all() {
                    if let Some(lib) = self.library.as_ref() {
                        if let Ok(mut face) = lib.new_memory_face(Rc::new(bytes), 0) {
                            let metrics = extract_vertical_metrics(&mut face);
                            return self
                                .insert_loaded_face(id, LoadedFont::FreeType { face, metrics });
                        }
                    }
                }
            }
        }

        // 2. Fallback to system TTF/OTF/TTC fonts on Linux (important for synthetic tempdir tests).
        for sys_path in system_font_candidates() {
            if sys_path.exists() {
                let id = FontIdentity::Loose(sys_path.clone());
                if let Some(&idx) = self.loaded_by_id.get(&id) {
                    return idx;
                }
                if let Some(lib) = self.library.as_ref() {
                    if let Ok(mut face) = lib.new_face(&sys_path, 0) {
                        let metrics = extract_vertical_metrics(&mut face);
                        return self.insert_loaded_face(id, LoadedFont::FreeType { face, metrics });
                    }
                }
            }
        }

        if let Some(&idx) = self.loaded_by_id.get(&FontIdentity::Fallback) {
            return idx;
        }
        self.insert_loaded_face(FontIdentity::Fallback, LoadedFont::Fallback)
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

/// Normalize broken signed-short `OS/2.usWinDescent` values, matching Wine's `get_fixed_windescent`.
#[inline]
fn fixed_win_descent(us_win_descent: u16) -> i32 {
    i32::from((us_win_descent as i16).unsigned_abs())
}

/// Extract Windows GDI / Wine vertical design metrics (`OS/2 usWinAscent`/`usWinDescent`, falling
/// back to SFNT `hhea`, then FreeType face ascender/descender).
fn extract_vertical_metrics(face: &mut Face) -> Option<VerticalMetrics> {
    if !face.is_scalable() {
        return None;
    }
    let units_per_em = face.raw().units_per_EM;
    if units_per_em == 0 {
        return None;
    }

    if face.is_sfnt() {
        let face_ptr = face.raw_mut() as *mut freetype::ffi::FT_FaceRec;
        let os2_ptr = unsafe {
            freetype::ffi::FT_Get_Sfnt_Table(face_ptr, freetype::ffi::FT_SFNT_OS2)
                as *const freetype::ffi::TT_OS2
        };
        if !os2_ptr.is_null() {
            let os2 = unsafe { *os2_ptr };
            if os2.version != 0xFFFF {
                let win_ascent = i32::from(os2.usWinAscent);
                let win_descent = fixed_win_descent(os2.usWinDescent);
                if win_ascent + win_descent > 0 {
                    return Some(VerticalMetrics {
                        units_per_em,
                        ascent: win_ascent,
                        descent: win_descent,
                    });
                }
            }
        }

        let hhea_ptr = unsafe {
            freetype::ffi::FT_Get_Sfnt_Table(face_ptr, freetype::ffi::FT_SFNT_HHEA)
                as *const TtHoriHeaderPrefix
        };
        if !hhea_ptr.is_null() {
            let hhea = unsafe { *hhea_ptr };
            let asc = i32::from(hhea.ascender);
            let desc = -i32::from(hhea.descender);
            if asc + desc > 0 {
                return Some(VerticalMetrics {
                    units_per_em,
                    ascent: asc,
                    descent: desc,
                });
            }
        }
    }

    let asc = i32::from(face.ascender());
    let desc = -i32::from(face.descender());
    if asc + desc > 0 {
        return Some(VerticalMetrics {
            units_per_em,
            ascent: asc,
            descent: desc,
        });
    }

    // Final Wine `calc_ppem_for_height` fallback: unscaled face bounding box (`bbox.yMax - yMin`).
    let bbox = face.raw().bbox;
    let bbox_asc = ft_pos_to_i64(bbox.yMax).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let bbox_desc =
        (-ft_pos_to_i64(bbox.yMin)).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    if bbox_asc.saturating_add(bbox_desc) > 0 {
        return Some(VerticalMetrics {
            units_per_em,
            ascent: bbox_asc,
            descent: bbox_desc,
        });
    }
    None
}

/// Exact positive Windows `MulDiv(a, b, c)` (round half away from zero) using `i128` intermediates.
#[inline]
fn mul_div_round_pos(a: i64, b: i64, c: i64) -> i64 {
    debug_assert!(a >= 0 && b >= 0 && c > 0);
    let num = i128::from(a) * i128::from(b) + i128::from(c) / 2;
    (num / i128::from(c)) as i64
}

/// Widen `FT_Pos` (`c_long`, 32-bit on LP32/LLP64 and 64-bit on LP64) to `i64`.
#[inline]
#[allow(clippy::useless_conversion)]
fn ft_pos_to_i64(v: freetype::ffi::FT_Pos) -> i64 {
    i64::from(v)
}

/// Symmetric round-to-nearest for signed 26.6 fixed-point FreeType pixel coordinates.
#[inline]
fn round_26_6(v: i64) -> i32 {
    let rounded = if v >= 0 {
        v.saturating_add(32) >> 6
    } else {
        let mag = (v.unsigned_abs().saturating_add(32)) >> 6;
        -(mag.min(i64::MAX as u64) as i64)
    };
    rounded.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Convert a Win32 `LOGFONTA.lfHeight` into FreeType pixels-per-EM (`ppem`), matching Windows GDI
/// and Wine `win32u/freetype.c`'s `calc_ppem_for_height`.
///
/// Native `ChäoS; HEAd.exe` (`0x432866`, `0x4329A6`, `0x432AA0`) writes positive script sizes into
/// `lfHeight`, requesting **cell height** (`tmAscent + tmDescent`). Negative `lfHeight` requests
/// EM height directly, `0` selects the GDI default height (`16`), and values whose resulting `ppem`
/// exceeds `MAX_PPEM` (`65535`) fall back to `1` just as Wine does.
fn calc_ppem_for_lf_height(lf_height: i32, metrics: Option<VerticalMetrics>) -> u32 {
    let height = if lf_height == 0 {
        DEFAULT_GDI_HEIGHT
    } else {
        lf_height
    };
    if height > 0 {
        let ppem = if let Some(vm) = metrics {
            let cell_sum = vm.cell_sum();
            if vm.units_per_em > 0 && cell_sum > 0 {
                mul_div_round_pos(
                    i64::from(vm.units_per_em),
                    i64::from(height),
                    i64::from(cell_sum),
                )
            } else {
                i64::from(height)
            }
        } else {
            i64::from(height)
        };
        if ppem > i64::from(MAX_PPEM) {
            1
        } else {
            ppem.max(1) as u32
        }
    } else {
        let abs_h = height.unsigned_abs();
        if abs_h > MAX_PPEM {
            1
        } else {
            abs_h.max(1)
        }
    }
}

/// Select `ppem` on a FreeType face, falling back to the closest fixed bitmap strike for
/// non-scalable fonts (`FT_Select_Size`) rather than leaving a stale size active.
fn select_face_size(face: &mut Face, ppem: u32) -> bool {
    if face.set_pixel_sizes(0, ppem).is_ok() {
        return true;
    }
    if face.is_scalable() {
        return false;
    }
    let raw = face.raw();
    let count = raw.num_fixed_sizes;
    let strikes = raw.available_sizes;
    if count <= 0 || strikes.is_null() {
        return false;
    }
    let target = i64::from(ppem);
    let mut best_idx = 0i32;
    let mut best_diff = i64::MAX;
    for i in 0..count {
        let strike = unsafe { *strikes.offset(i as isize) };
        let strike_h = if strike.y_ppem > 0 {
            i64::from(round_26_6(ft_pos_to_i64(strike.y_ppem)))
        } else {
            i64::from(strike.height)
        };
        let diff = (strike_h - target).abs();
        if diff < best_diff {
            best_diff = diff;
            best_idx = i;
        }
    }
    unsafe { freetype::ffi::FT_Select_Size(face.raw_mut(), best_idx) == 0 }
}

/// Compute Win32 `TEXTMETRIC` `(tmAscent, tmHeight)` for a FreeType face scaled to `ppem`,
/// matching Wine `win32u/freetype.c` (`scale_value` via `FT_MulFix(..., y_scale)`).
fn gdi_text_metrics(face: &Face, metrics: Option<VerticalMetrics>, ppem: u32) -> (i32, i32) {
    if let Some(vm) = metrics {
        if let Some(m) = face.size_metrics() {
            if m.y_scale > 0 {
                let scaled_asc = ft_pos_to_i64(unsafe {
                    freetype::ffi::FT_MulFix(vm.ascent as freetype::ffi::FT_Long, m.y_scale)
                });
                let scaled_desc = ft_pos_to_i64(unsafe {
                    freetype::ffi::FT_MulFix(vm.descent as freetype::ffi::FT_Long, m.y_scale)
                });
                let tm_ascent = round_26_6(scaled_asc).max(0);
                let tm_descent = round_26_6(scaled_desc).max(0);
                let tm_height = tm_ascent.saturating_add(tm_descent).max(1);
                return (tm_ascent, tm_height);
            }
        }
        if vm.units_per_em > 0 {
            let tm_ascent = if vm.ascent > 0 {
                mul_div_round_pos(
                    i64::from(vm.ascent),
                    i64::from(ppem),
                    i64::from(vm.units_per_em),
                )
                .clamp(0, i64::from(i32::MAX)) as i32
            } else {
                0
            };
            let tm_descent = if vm.descent > 0 {
                mul_div_round_pos(
                    i64::from(vm.descent),
                    i64::from(ppem),
                    i64::from(vm.units_per_em),
                )
                .clamp(0, i64::from(i32::MAX)) as i32
            } else {
                0
            };
            let tm_height = tm_ascent.saturating_add(tm_descent).max(1);
            return (tm_ascent, tm_height);
        }
    }

    if let Some(m) = face.size_metrics() {
        let asc = round_26_6(ft_pos_to_i64(m.ascender)).max(0);
        let desc = (-round_26_6(ft_pos_to_i64(m.descender))).max(0);
        let h = round_26_6(ft_pos_to_i64(m.height))
            .max(asc.saturating_add(desc))
            .max(1);
        return (asc, h);
    }

    let eff = (ppem as i32).max(1);
    (((eff * 4 + 2) / 5).clamp(1, eff), eff)
}

fn rasterize_freetype(
    face: &mut Face,
    metrics: Option<VerticalMetrics>,
    style: &FontStyle,
    code: u16,
) -> RasterizedGlyph {
    let ppem = calc_ppem_for_lf_height(style.size, metrics).min(MAX_RASTER_PPEM);
    if !select_face_size(face, ppem) {
        return rasterize_fallback(style, code);
    }

    // Apply synthetic italic shear (`<I>`, matching Wine's `slant_mat.xy = (1 << 16) >> 2`)
    // only when the loaded face is not already italic, otherwise reset transform to identity.
    let fake_italic = style.italic && !face.style_flags().contains(StyleFlag::ITALIC);
    let mut matrix = if fake_italic {
        Matrix {
            xx: 1 << 16,
            xy: (1 << 16) >> 2,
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

    let (ascent, line_height) = gdi_text_metrics(face, metrics, ppem);

    if !loaded {
        return rasterize_fallback(style, code);
    }

    let slot = face.glyph();
    let bitmap = slot.bitmap();
    let raw_w = bitmap.width().max(0) as usize;
    let raw_h = bitmap.rows().max(0) as usize;
    let pitch = bitmap.pitch();
    let buffer = bitmap.buffer();

    let raw_adv = round_26_6(ft_pos_to_i64(slot.advance().x));
    let ppem_i32 = (ppem as i32).max(1);
    let default_adv = if code > 0xFF {
        ppem_i32
    } else {
        (ppem_i32 / 2).max(1)
    };
    let mut cell_inc_x = if raw_adv > 0 { raw_adv } else { default_adv };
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
    // Match GDI/Wine synthetic-bold `tmOverhang = 1` by widening both bitmap and `cell_inc_x`.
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
        cell_inc_x = cell_inc_x.saturating_add(1);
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
/// Follows GDI positive-`lfHeight` cell-height and negative-`lfHeight` EM-height conventions.
fn rasterize_fallback(style: &FontStyle, code: u16) -> RasterizedGlyph {
    let lf = if style.size == 0 {
        DEFAULT_GDI_HEIGHT
    } else {
        style.size
    };
    let (em, line_height) = if lf > 0 {
        let raw_cell_h = u32::try_from(lf).unwrap_or(MAX_PPEM + 1);
        let cell_h = if raw_cell_h > MAX_PPEM {
            1
        } else {
            raw_cell_h.clamp(1, MAX_RASTER_PPEM) as i32
        };
        let em = ((cell_h * 3 + 2) / 4).max(1);
        (em, cell_h)
    } else {
        let abs_h = lf.unsigned_abs();
        let em = if abs_h > MAX_PPEM {
            1
        } else {
            abs_h.clamp(1, MAX_RASTER_PPEM) as i32
        };
        let cell_h = ((em * 4 + 2) / 3).max(em);
        (em, cell_h)
    };
    let ascent = ((line_height * 4 + 2) / 5).clamp(1, line_height);
    let is_wide = code > 0xFF;
    let cell_inc_x = if is_wide { em } else { (em / 2).max(1) };

    let is_space = matches!(code, 0x20 | 0x09 | 0x8140);
    if is_space {
        return compose_native_glyph(&[], 0, 0, 0, ascent, cell_inc_x, ascent, line_height, style);
    }

    let bw = (cell_inc_x - 2).max(1) as usize;
    let bh = (ascent - 1).max(1) as usize;
    let mut gray = vec![0u8; bw * bh];
    // Simple crisp glyph box so tests verify real painted pixels even without system fonts.
    for y in 0..bh {
        for x in 0..bw {
            if y == 0 || y + 1 == bh || x == 0 || x + 1 == bw {
                gray[y * bw + x] = 64;
            }
        }
    }
    let origin_x = i32::from(cell_inc_x > bw as i32);
    let top_offset = (ascent - bh as i32).max(0);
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
    use std::sync::Arc;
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

    #[test]
    fn gdi_ppem_scaling_and_edge_cases_match_wine() {
        let arial_tahoma = VerticalMetrics {
            units_per_em: 2048,
            ascent: 2189,
            descent: 555,
        };
        assert_eq!(calc_ppem_for_lf_height(24, Some(arial_tahoma)), 18);
        assert_eq!(calc_ppem_for_lf_height(20, Some(arial_tahoma)), 15);
        assert_eq!(calc_ppem_for_lf_height(16, Some(arial_tahoma)), 12);
        assert_eq!(calc_ppem_for_lf_height(12, Some(arial_tahoma)), 9);
        assert_eq!(calc_ppem_for_lf_height(0, Some(arial_tahoma)), 12);
        assert_eq!(calc_ppem_for_lf_height(1, Some(arial_tahoma)), 1);
        // Negative lfHeight requests EM height directly.
        assert_eq!(calc_ppem_for_lf_height(-24, Some(arial_tahoma)), 24);
        assert_eq!(calc_ppem_for_lf_height(-18, Some(arial_tahoma)), 18);
        assert_eq!(calc_ppem_for_lf_height(-1, Some(arial_tahoma)), 1);
        // Extreme sizes follow Wine `calc_ppem_for_height`: `> MAX_PPEM` falls back to 1 safely.
        assert_eq!(calc_ppem_for_lf_height(i32::MAX, Some(arial_tahoma)), 1);
        assert_eq!(calc_ppem_for_lf_height(i32::MIN, Some(arial_tahoma)), 1);
        assert_eq!(calc_ppem_for_lf_height(100_000, Some(arial_tahoma)), 1);
        assert_eq!(calc_ppem_for_lf_height(-100_000, Some(arial_tahoma)), 1);
        assert_eq!(
            calc_ppem_for_lf_height(-(MAX_PPEM as i32), Some(arial_tahoma)),
            MAX_PPEM
        );

        // As-NovaRegular (OS/2 vs hhea fallback).
        let as_nova_os2 = VerticalMetrics {
            units_per_em: 1000,
            ascent: 966,
            descent: 286,
        };
        assert_eq!(calc_ppem_for_lf_height(24, Some(as_nova_os2)), 19);
        assert_eq!(calc_ppem_for_lf_height(20, Some(as_nova_os2)), 16);

        let as_nova_hhea = VerticalMetrics {
            units_per_em: 1000,
            ascent: 966,
            descent: 306,
        };
        assert_eq!(calc_ppem_for_lf_height(24, Some(as_nova_hhea)), 19);
        assert_eq!(calc_ppem_for_lf_height(20, Some(as_nova_hhea)), 16);

        // Tall cell where raw MulDiv rounds to 0 must clamp to ppem >= 1.
        let tall = VerticalMetrics {
            units_per_em: 1000,
            ascent: 2000,
            descent: 1000,
        };
        assert_eq!(calc_ppem_for_lf_height(1, Some(tall)), 1);

        // Missing vertical metrics falls back directly to requested size.
        assert_eq!(calc_ppem_for_lf_height(24, None), 24);
        assert_eq!(calc_ppem_for_lf_height(0, None), 16);
        assert_eq!(calc_ppem_for_lf_height(-20, None), 20);

        // Wine's get_fixed_windescent normalizes signed shorts stored in u16.
        assert_eq!(fixed_win_descent(555), 555);
        assert_eq!(fixed_win_descent((-555i16) as u16), 555);
        assert_eq!(fixed_win_descent(0x8000), 32768);
        assert_eq!(fixed_win_descent(0), 0);
    }

    #[test]
    fn round_26_6_is_symmetric_for_negative_descenders() {
        assert_eq!(round_26_6(0), 0);
        assert_eq!(round_26_6(31), 0);
        assert_eq!(round_26_6(32), 1);
        assert_eq!(round_26_6(-31), 0);
        assert_eq!(round_26_6(-32), -1);
        // Previously `((-320 - 32) >> 6)` gave -6 for exact -5.00 px!
        assert_eq!(round_26_6(-320), -5);
        assert_eq!(round_26_6(-312), -5);
        assert_eq!(round_26_6(1231), 19);
        assert_eq!(round_26_6(1280), 20);
    }

    #[test]
    fn fallback_rasterizer_handles_positive_zero_negative_tiny_and_decorated_sizes() {
        let base = FontStyle {
            face: Vec::new(),
            size: 24,
            weight: 500,
            fill_rgb: 0x00FF_FFFF,
            outline_rgb: 0x0000_0000,
            direction: 0,
            italic: false,
            underline: false,
            strikeout: false,
        };
        let pos = rasterize_fallback(&base, b'A' as u16);
        assert_eq!(pos.line_height, 24);
        assert!(pos.width > 0 && pos.height > 0 && pos.cell_inc_x > 0);

        let zero = rasterize_fallback(
            &FontStyle {
                size: 0,
                ..base.clone()
            },
            b'A' as u16,
        );
        assert_eq!(zero.line_height, DEFAULT_GDI_HEIGHT);

        let neg = rasterize_fallback(
            &FontStyle {
                size: -24,
                ..base.clone()
            },
            0x82A0,
        );
        assert_eq!(neg.cell_inc_x, 24);
        assert!(neg.line_height > 24);

        let tiny_dec = rasterize_fallback(
            &FontStyle {
                size: 1,
                direction: 0x1111,
                underline: true,
                strikeout: true,
                ..base.clone()
            },
            b'A' as u16,
        );
        assert_eq!(tiny_dec.line_height, 1);
        assert!(tiny_dec.width > 0 && tiny_dec.height > 0);
        assert!(tiny_dec.pixels.as_chunks::<4>().0.iter().any(|p| p[3] > 0));

        let space = rasterize_fallback(&base, b' ' as u16);
        assert_eq!((space.width, space.height), (0, 0));
        assert_eq!(space.line_height, 24);

        // Adversarial / extreme sizes must never OOM or panic in fallback rasterization.
        let max_fallback_h = (MAX_RASTER_PPEM * 4).div_ceil(3) as i32 + 8;
        for extreme in [50_000, -50_000, i32::MAX, i32::MIN] {
            let g = rasterize_fallback(
                &FontStyle {
                    size: extreme,
                    ..base.clone()
                },
                b'A' as u16,
            );
            assert!(g.line_height >= 1 && g.cell_inc_x >= 1);
            assert!(g.width <= (MAX_RASTER_PPEM as i32) + 8);
            assert!(g.height <= max_fallback_h);
        }
    }

    #[test]
    fn freetype_distinguishes_positive_cell_height_from_negative_em_and_decorations() -> Result<()>
    {
        let dir = tempdir()?;
        let vfs = Vfs::mount(dir.path())?;
        let mut engine = FontEngine::new(vfs);

        let base = FontStyle {
            face: b"ArialTahomaUnicod MS".to_vec(),
            size: 24,
            weight: 500,
            fill_rgb: 0x00FF_FFFF,
            outline_rgb: 0x0010_2030,
            direction: 0,
            italic: false,
            underline: false,
            strikeout: false,
        };
        let cell24 = engine.rasterize(&base, b'A' as u16);
        let em24 = engine.rasterize(
            &FontStyle {
                size: -24,
                ..base.clone()
            },
            b'A' as u16,
        );
        assert!(
            (23..=25).contains(&cell24.line_height),
            "positive lfHeight=24 should produce cell height ~24, got {}",
            cell24.line_height
        );
        assert!(
            em24.line_height > cell24.line_height,
            "negative lfHeight=-24 (EM=24) must have larger line_height ({}) than cell height=24 ({})",
            em24.line_height,
            cell24.line_height
        );
        assert!(
            em24.cell_inc_x > cell24.cell_inc_x,
            "negative lfHeight=-24 must advance wider ({}) than cell height=24 ({})",
            em24.cell_inc_x,
            cell24.cell_inc_x
        );

        let zero = engine.rasterize(
            &FontStyle {
                size: 0,
                ..base.clone()
            },
            b'A' as u16,
        );
        let def16 = engine.rasterize(
            &FontStyle {
                size: 16,
                ..base.clone()
            },
            b'A' as u16,
        );
        assert_eq!(zero.line_height, def16.line_height);
        assert_eq!(zero.cell_inc_x, def16.cell_inc_x);

        let tiny = engine.rasterize(
            &FontStyle {
                size: 1,
                ..base.clone()
            },
            b'A' as u16,
        );
        assert!(tiny.line_height >= 1 && tiny.cell_inc_x >= 1);

        // Synthetic bold widens both bitmap and horizontal advance (`tmOverhang = 1`).
        let bold = engine.rasterize(
            &FontStyle {
                weight: 700,
                ..base.clone()
            },
            b'A' as u16,
        );
        assert_eq!(bold.width, cell24.width + 1);
        assert_eq!(bold.cell_inc_x, cell24.cell_inc_x + 1);

        let decorated = engine.rasterize(
            &FontStyle {
                weight: 700,
                direction: 0x0101,
                italic: true,
                underline: true,
                strikeout: true,
                ..base.clone()
            },
            b'A' as u16,
        );
        assert!(decorated.width > cell24.width);
        assert!(decorated.height >= cell24.height);
        assert!(decorated.pixels.as_chunks::<4>().0.iter().any(|p| p[3] > 0));

        // Adversarial / extreme sizes must rasterize safely without OOM.
        for extreme in [50_000, -50_000, i32::MAX, i32::MIN] {
            let g = engine.rasterize(
                &FontStyle {
                    size: extreme,
                    ..base.clone()
                },
                b'A' as u16,
            );
            assert!(g.line_height >= 1 && g.cell_inc_x >= 1);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires the analyzed game installation"]
    fn installed_bundled_fonts_match_gdi_wine_metrics_and_hhea_fallback() -> Result<()> {
        let game_dir = std::env::var_os("NSS_GAME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".."));
        let vfs = Vfs::mount(&game_dir)?;
        let mut engine = FontEngine::new(vfs);

        // 1. ArialTahomaUnicod MS.ttf: upem=2048, usWinAscent=2189, usWinDescent=555 (sum=2744).
        let arial_24 = FontStyle {
            face: b"ArialTahomaUnicod MS".to_vec(),
            size: 24,
            weight: 500,
            fill_rgb: 0x00FF_FFFF,
            outline_rgb: 0x0000_0000,
            direction: 0x0101, // LEFTDOWN
            italic: false,
            underline: false,
            strikeout: false,
        };
        let cyr_t_bytes = guest_bytes("Т")?;
        let cyr_t_code = u16::from_be_bytes([cyr_t_bytes[0], cyr_t_bytes[1]]);
        let g_t = engine.rasterize(&arial_24, cyr_t_code);
        assert_eq!(g_t.line_height, 24, "ArialTahomaUnicod MS size=24 tmHeight");
        assert_eq!(g_t.top_offset, 5, "tmAscent(19) - bitmap_top(14) = 5");
        assert_eq!(g_t.cell_inc_x, 11);

        // Count solid white fill rows of 'Т' (matches Wine screenshot cap height = 13 px).
        let mut solid_rows = Vec::new();
        for y in 0..g_t.height as usize {
            let mut has_solid_white = false;
            for x in 0..g_t.width as usize {
                let i = (y * g_t.width as usize + x) * 4;
                if g_t.pixels[i] == 255
                    && g_t.pixels[i + 1] == 255
                    && g_t.pixels[i + 2] == 255
                    && g_t.pixels[i + 3] >= 200
                {
                    has_solid_white = true;
                    break;
                }
            }
            if has_solid_white {
                solid_rows.push(y as i32);
            }
        }
        assert_eq!(
            solid_rows.len(),
            13,
            "solid cap height of Cyrillic Т at size=24"
        );
        assert_eq!(
            g_t.top_offset + solid_rows[0],
            6,
            "solid cap top of Cyrillic Т sits at pen_y + 6 (Wine L1.y = 260 + 12 + 6 = 278)"
        );

        // Check size=20 (backlog / system.ini) and size=12 (ruby for size=24).
        let arial_20 = FontStyle {
            size: 20,
            ..arial_24.clone()
        };
        assert_eq!(engine.line_height(&arial_20), 20);
        let arial_12 = FontStyle {
            size: 12,
            ..arial_24.clone()
        };
        assert_eq!(engine.line_height(&arial_12), 12);

        // Measure exact rendered pixel widths of ch00_001 [text004] lines against Wine screenshot.
        let measure_solid_white_width =
            |engine: &mut FontEngine, text: &str| -> Result<(i32, i32)> {
                let raw = guest_bytes(text)?;
                let mut surf = allocate_text_surface(512, 48)?;
                let mut pen_x = 8i32;
                let mut p = 0;
                while p < raw.len() {
                    let w = crate::vfs::guest_char_width(&raw, p);
                    let code = if w == 2 {
                        u16::from_be_bytes([raw[p], raw[p + 1]])
                    } else {
                        u16::from(raw[p])
                    };
                    let g = engine.rasterize(&arial_24, code);
                    blit_glyph(&mut surf, pen_x, 0, &g);
                    pen_x += g.cell_inc_x;
                    p += w;
                }
                let (mut min_x, mut max_x) = (i32::MAX, i32::MIN);
                for y in 0..surf.height as usize {
                    for x in 0..surf.width as usize {
                        let i = y * surf.stride + x * 4;
                        if surf.pixels[i] == 255
                            && surf.pixels[i + 1] == 255
                            && surf.pixels[i + 2] == 255
                            && surf.pixels[i + 3] >= 200
                        {
                            min_x = min_x.min(x as i32);
                            max_x = max_x.max(x as i32);
                        }
                    }
                }
                Ok((pen_x - 8, max_x - min_x + 1))
            };

        let (adv1, vis1) = measure_solid_white_width(&mut engine, "Там разрушенный город...")?;
        let (adv2, vis2) = measure_solid_white_width(&mut engine, "Там отчаяние...")?;
        assert_eq!(adv1, 215);
        assert_eq!(vis1, 213, "Line 1 solid white width must match Wine 213 px");
        assert_eq!(adv2, 128);
        assert_eq!(vis2, 126, "Line 2 solid white width must match Wine 126 px");

        // 2. As-NovaRegular.ttf: OS/2 win=(966, 286) vs hhea=(966, -306).
        let as_nova_path = game_dir.join("system/As-NovaRegular.ttf");
        let lib = Library::init()?;
        let mut nova_face = lib.new_face(&as_nova_path, 0)?;
        let nova_metrics = extract_vertical_metrics(&mut nova_face)
            .expect("As-NovaRegular must expose OS/2 vertical metrics");
        assert_eq!(
            nova_metrics,
            VerticalMetrics {
                units_per_em: 1000,
                ascent: 966,
                descent: 286,
            }
        );
        let nova_24 = FontStyle {
            face: b"As-NovaRegular".to_vec(),
            ..arial_24.clone()
        };
        let nova_20 = FontStyle {
            size: 20,
            ..nova_24.clone()
        };
        assert_eq!(engine.line_height(&nova_24), 23);
        assert_eq!(engine.line_height(&nova_20), 20);

        // 3. Real hhea fallback when OS/2 table is absent: rename SFNT tag "OS/2" -> "XXXX" in memory.
        let orig_nova = std::fs::read(&as_nova_path)?;
        let mut stripped = orig_nova.clone();
        let num_tables = u16::from_be_bytes([stripped[4], stripped[5]]) as usize;
        let mut os2_table_offset = None;
        let mut hhea_table_offset = None;
        for i in 0..num_tables {
            let off = 12 + i * 16;
            let tag = &stripped[off..off + 4];
            let tbl_off = u32::from_be_bytes([
                stripped[off + 8],
                stripped[off + 9],
                stripped[off + 10],
                stripped[off + 11],
            ]) as usize;
            if tag == b"OS/2" {
                os2_table_offset = Some(tbl_off);
                stripped[off..off + 4].copy_from_slice(b"XXXX");
            } else if tag == b"hhea" {
                hhea_table_offset = Some(tbl_off);
            }
        }
        let os2_off =
            os2_table_offset.expect("As-NovaRegular.ttf must contain an OS/2 SFNT directory entry");
        let hhea_off = hhea_table_offset
            .expect("As-NovaRegular.ttf must contain an hhea SFNT directory entry");
        let mut hhea_face = lib.new_memory_face(Rc::new(stripped), 0)?;
        let hhea_metrics = extract_vertical_metrics(&mut hhea_face)
            .expect("SFNT face without OS/2 must fall back to hhea");
        assert_eq!(
            hhea_metrics,
            VerticalMetrics {
                units_per_em: 1000,
                ascent: 966,
                descent: 306,
            }
        );

        // 4. Real hhea fallback when OS/2 is present with zeroed usWinAscent/usWinDescent
        //    (bytes 74..78 inside OS/2 table).
        let mut zeroed_win = orig_nova.clone();
        zeroed_win[os2_off + 74..os2_off + 78].fill(0);
        let mut zeroed_face = lib.new_memory_face(Rc::new(zeroed_win), 0)?;
        let zeroed_metrics = extract_vertical_metrics(&mut zeroed_face)
            .expect("OS/2 with zero winAscent+winDescent must fall back to hhea");
        assert_eq!(zeroed_metrics, hhea_metrics);

        // 5. Real FreeType `face.ascender`/`descender` fallback when both OS/2 win metrics and
        //    hhea ascender/descender are zeroed (FreeType populates face ascender/descender from
        //    OS/2 sTypoAscender/sTypoDescender = 964 / -286).
        let mut zeroed_win_and_hhea = orig_nova.clone();
        zeroed_win_and_hhea[os2_off + 74..os2_off + 78].fill(0);
        zeroed_win_and_hhea[hhea_off + 4..hhea_off + 8].fill(0);
        let mut face_fallback = lib.new_memory_face(Rc::new(zeroed_win_and_hhea), 0)?;
        let face_fallback_metrics = extract_vertical_metrics(&mut face_fallback)
            .expect("face with zero OS/2 win and hhea must fall back to face ascender/descender");
        assert_eq!(
            face_fallback_metrics,
            VerticalMetrics {
                units_per_em: 1000,
                ascent: 964,
                descent: 286,
            }
        );

        // 6. Real `bbox` fallback when OS/2 is absent and hhea ascender/descender are zeroed
        //    (falls back to head bbox yMax=905, -yMin=237).
        let mut bbox_only = orig_nova;
        for i in 0..num_tables {
            let off = 12 + i * 16;
            if &bbox_only[off..off + 4] == b"OS/2" {
                bbox_only[off..off + 4].copy_from_slice(b"XXXX");
            }
        }
        bbox_only[hhea_off + 4..hhea_off + 8].fill(0);
        let mut bbox_face = lib.new_memory_face(Rc::new(bbox_only), 0)?;
        let bbox_metrics = extract_vertical_metrics(&mut bbox_face)
            .expect("face with no OS/2 and zero hhea vertical metrics must fall back to bbox");
        assert_eq!(
            bbox_metrics,
            VerticalMetrics {
                units_per_em: 1000,
                ascent: 905,
                descent: 237,
            }
        );

        // 7. As-NovaRegular lacks Japanese hiragana -> FontEngine falls back cleanly to ArialTahomaUnicod MS.
        let jp_a = guest_bytes("あ")?;
        let jp_code = u16::from_be_bytes([jp_a[0], jp_a[1]]);
        let fb_glyph = engine.rasterize(&nova_24, jp_code);
        assert!(fb_glyph.width > 0 && fb_glyph.height > 0);
        assert!(fb_glyph.pixels.as_chunks::<4>().0.iter().any(|p| p[3] > 0));
        Ok(())
    }

    fn test_style(face: &[u8], size: i32) -> FontStyle {
        FontStyle {
            face: face.to_vec(),
            size,
            weight: 400,
            fill_rgb: 0x00FF_FFFF,
            outline_rgb: 0x0000_0000,
            direction: 0,
            italic: false,
            underline: false,
            strikeout: false,
        }
    }

    #[test]
    fn glyph_lru_evicts_least_recently_used_by_entry_count() -> Result<()> {
        let dir = tempdir()?;
        let vfs = Vfs::mount(dir.path())?;
        let mut engine = FontEngine::with_cache_limits(vfs, 3, 1024 * 1024);
        let style = test_style(b"default", 20);

        // Fill cache: A (LRU), B, C (MRU).
        let _ = engine.rasterize(&style, b'A' as u16);
        let _ = engine.rasterize(&style, b'B' as u16);
        let _ = engine.rasterize(&style, b'C' as u16);
        let stats = engine.cache_stats();
        assert_eq!(stats.cached_glyphs, 3);
        assert_eq!(stats.misses, 3);
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.evictions, 0);

        // Promote A to MRU; now B is LRU.
        let _ = engine.rasterize(&style, b'A' as u16);
        assert_eq!(engine.cache_stats().hits, 1);

        // Insert D -> must evict B, keeping A, C, D.
        let _ = engine.rasterize(&style, b'D' as u16);
        let stats = engine.cache_stats();
        assert_eq!(stats.cached_glyphs, 3);
        assert_eq!(stats.evictions, 1);
        assert_eq!(stats.misses, 4);

        // A and C must still be cache hits.
        let _ = engine.rasterize(&style, b'A' as u16);
        let _ = engine.rasterize(&style, b'C' as u16);
        assert_eq!(engine.cache_stats().hits, 3);
        assert_eq!(engine.cache_stats().misses, 4);

        // B was evicted -> must be a miss (evicting D).
        let _ = engine.rasterize(&style, b'B' as u16);
        let stats = engine.cache_stats();
        assert_eq!(stats.misses, 5);
        assert_eq!(stats.evictions, 2);
        assert_eq!(stats.cached_glyphs, 3);
        assert!(engine.glyphs.slots.len() <= 3);
        Ok(())
    }

    #[test]
    fn glyph_lru_enforces_byte_budget_and_skips_oversized_glyphs() -> Result<()> {
        let dir = tempdir()?;
        let vfs = Vfs::mount(dir.path())?;
        let mut probe = FontEngine::new(Arc::clone(&vfs));
        let small_style = test_style(b"default", 16);
        let g_a = probe.rasterize(&small_style, b'A' as u16);
        let g_b = probe.rasterize(&small_style, b'B' as u16);
        let g_c = probe.rasterize(&small_style, b'C' as u16);
        let two_budget = g_a.pixels.len() + g_b.pixels.len();
        assert!(
            two_budget > 0 && two_budget < g_a.pixels.len() + g_b.pixels.len() + g_c.pixels.len()
        );

        let mut engine = FontEngine::with_cache_limits(Arc::clone(&vfs), 128, two_budget);
        let _ = engine.rasterize(&small_style, b'A' as u16);
        let _ = engine.rasterize(&small_style, b'B' as u16);
        assert_eq!(engine.cache_stats().cached_glyphs, 2);
        assert_eq!(engine.cache_stats().cached_bytes, two_budget);

        // Inserting C forces byte-budget eviction of A while keeping cached_bytes <= two_budget.
        let _ = engine.rasterize(&small_style, b'C' as u16);
        let stats = engine.cache_stats();
        assert!(stats.cached_bytes <= two_budget);
        assert!(stats.evictions >= 1);
        let cached_before_big = stats.cached_glyphs;
        let evictions_before_big = stats.evictions;

        // An oversized glyph (> max_bytes) still rasterizes validly without evicting resident glyphs.
        let huge_style = test_style(b"default", 128);
        let huge = engine.rasterize(&huge_style, b'M' as u16);
        assert!(huge.pixels.len() > two_budget);
        assert_eq!(engine.cache_stats().cached_glyphs, cached_before_big);
        assert_eq!(engine.cache_stats().evictions, evictions_before_big);

        // Zero-entry limit disables caching cleanly.
        let mut disabled = FontEngine::with_cache_limits(vfs, 0, 1024);
        let _ = disabled.rasterize(&small_style, b'A' as u16);
        let _ = disabled.rasterize(&small_style, b'A' as u16);
        assert_eq!(disabled.cache_stats().cached_glyphs, 0);
        assert_eq!(disabled.cache_stats().hits, 0);
        assert_eq!(disabled.cache_stats().misses, 2);
        Ok(())
    }

    #[test]
    fn face_aliases_deduplicate_loaded_faces_and_stay_bounded() -> Result<()> {
        let dir = tempdir()?;
        let vfs = Vfs::mount(dir.path())?;
        let mut engine = FontEngine::new(vfs);

        // Request > MAX_FACE_ALIASES distinct unknown face names across two full passes; all
        // fall back to the same single resolved font, sharing one LoadedFont and cached glyph
        // even after the alias map clears at MAX_FACE_ALIASES.
        for _pass in 0..2 {
            for i in 0..(MAX_FACE_ALIASES + 40) {
                let name = format!("UnknownFaceAlias_{i}");
                let style = test_style(name.as_bytes(), 20);
                let _ = engine.rasterize(&style, b'Z' as u16);
            }
        }
        let stats = engine.cache_stats();
        assert_eq!(stats.loaded_faces, 1);
        assert!(stats.face_aliases <= MAX_FACE_ALIASES);
        // Only the very first alias should miss; all subsequent aliases share the same face_idx.
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.hits, (2 * (MAX_FACE_ALIASES + 40) - 1) as u64);
        assert_eq!(stats.cached_glyphs, 1);
        Ok(())
    }
}
