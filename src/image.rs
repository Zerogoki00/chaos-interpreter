mod png;

use crate::render::{compose_cpu, Layer, FRAME_CLEAR, FRAME_HEIGHT, FRAME_WIDTH};
use anyhow::{bail, ensure, Context, Result};
use std::sync::atomic::{AtomicU64, Ordering};
use turbojpeg::{Colorspace, Decompressor, Image, PixelFormat};

/// Unique identifier for a persistent image surface across frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceId(pub u64);

impl SurfaceId {
    pub fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Identity and content revision of a persistent surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceKey {
    pub id: SurfaceId,
    pub revision: u64,
}

/// Visible top-down BGRA rows, as read by the native sprite compositor.
#[derive(Debug, PartialEq, Eq)]
pub struct ImageSurface {
    pub id: SurfaceId,
    pub revision: u64,
    pub width: i32,
    pub height: i32,
    /// Distance between the starts of neighboring rows in bytes.
    pub stride: usize,
    pub pixels: Vec<u8>,
    /// Whether the sprite compositor uses the alpha channel of each source pixel.
    pub has_alpha: bool,
}

impl ImageSurface {
    pub fn surface_key(&self) -> SurfaceKey {
        SurfaceKey {
            id: self.id,
            revision: self.revision,
        }
    }

    pub(crate) fn mark_dirty(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub(crate) fn clone_fresh(&self) -> Self {
        Self {
            id: SurfaceId::next(),
            revision: 1,
            width: self.width,
            height: self.height,
            stride: self.stride,
            pixels: self.pixels.clone(),
            has_alpha: self.has_alpha,
        }
    }

    /// Copy a sub-rectangle `(x, y, w, h)` into a freshly allocated surface (`0x408620` / `0x40AA30`).
    /// Returns `Ok(None)` when the requested region is empty or outside the source dimensions.
    pub(crate) fn crop(&self, x: i32, y: i32, w: i32, h: i32) -> Result<Option<Self>> {
        if x < 0
            || y < 0
            || w <= 0
            || h <= 0
            || i64::from(x) + i64::from(w) > i64::from(self.width)
            || i64::from(y) + i64::from(h) > i64::from(self.height)
        {
            return Ok(None);
        }
        let backing_width = (i64::from(w) + 3) & !3;
        let mut out = Self::allocate(w, h, backing_width, self.has_alpha)?;
        let row_bytes = w as usize * 4;
        let src_x_bytes = x as usize * 4;
        for row in 0..h as usize {
            let src_start = (y as usize + row) * self.stride + src_x_bytes;
            let dst_start = row * out.stride;
            out.pixels[dst_start..dst_start + row_bytes]
                .copy_from_slice(&self.pixels[src_start..src_start + row_bytes]);
        }
        Ok(Some(out))
    }

    /// Allocate a filled BGRA surface matching native `0x452650` (`LoadColor`).
    pub(crate) fn solid(width: i32, height: i32, argb: u32) -> Result<Self> {
        let aligned = ((i64::from(width) + 3) & !3) as i32;
        let has_alpha = (argb >> 24) < 255;
        let mut out = Self::allocate(aligned, height, i64::from(aligned), has_alpha)?;
        let pixel = argb.to_le_bytes();
        for chunk in out.pixels.as_chunks_mut::<4>().0 {
            *chunk = pixel;
        }
        Ok(out)
    }

    pub(crate) fn capture_screen(layers: &[Layer<'_>]) -> Result<Self> {
        let mut surface = Self::allocate(
            FRAME_WIDTH as i32,
            FRAME_HEIGHT as i32,
            i64::from(FRAME_WIDTH),
            false,
        )?;
        compose_cpu(FRAME_CLEAR, layers, &mut surface.pixels)?;
        // The native SCREEN reader copies RGB from the canvas and sets each alpha byte to 255.
        for pixel in surface.pixels.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        Ok(surface)
    }

    /// Downscale into a 100 × 75 opaque BGRA thumbnail matching native `0x452A60`.
    /// For an 800 × 600 source, this samples `(col * 8, row * 8)` with alpha forced to `0xFF`.
    pub fn make_thumbnail_100x75(&self) -> Result<Self> {
        const THUM_W: i32 = 100;
        const THUM_H: i32 = 75;
        ensure!(
            self.width > 0 && self.height > 0,
            "cannot build thumbnail from empty surface ({}x{})",
            self.width,
            self.height
        );
        let mut out = Self::allocate(THUM_W, THUM_H, i64::from(THUM_W), false)?;
        let src_w = self.width as usize;
        let src_h = self.height as usize;
        // Native `0x452A60` steps with 16.16 fixed point `(width << 16) / 100` (exact 8.0 for 800x600).
        let step_x = ((src_w as u64) << 16) / (THUM_W as u64);
        let step_y = ((src_h as u64) << 16) / (THUM_H as u64);
        for row in 0..THUM_H as usize {
            let sy = (((row as u64) * step_y) >> 16) as usize;
            let sy = sy.min(src_h - 1);
            let src_row = sy * self.stride;
            let dst_row = row * out.stride;
            for col in 0..THUM_W as usize {
                let sx = (((col as u64) * step_x) >> 16) as usize;
                let sx = sx.min(src_w - 1);
                let s = src_row + sx * 4;
                let d = dst_row + col * 4;
                out.pixels[d] = self.pixels[s];
                out.pixels[d + 1] = self.pixels[s + 1];
                out.pixels[d + 2] = self.pixels[s + 2];
                out.pixels[d + 3] = 0xFF;
            }
        }
        Ok(out)
    }

    pub(crate) fn allocate(
        width: i32,
        height: i32,
        backing_width: i64,
        has_alpha: bool,
    ) -> Result<Self> {
        // The native allocator reserves two guard rows and adds up to 127 bytes of padding.
        ensure!(
            backing_width * (i64::from(height) + 2) <= (i64::from(u32::MAX) - 127) / 4,
            "image surface exceeds the native address space"
        );
        let stride = width as usize * 4;
        let len = stride * height as usize;
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(len)
            .context("allocating image surface")?;
        pixels.resize(len, 0);
        Ok(Self {
            id: SurfaceId::next(),
            revision: 1,
            width,
            height,
            stride,
            pixels,
            has_alpha,
        })
    }
}

/// Native NPSI (`0x452B90` / `0x452D30`) magic prefix: `"NPSI"` + `0xF1F2BBC4` LE.
pub const NPSI_MAGIC: &[u8; 8] = b"NPSI\xc4\xbb\xf2\xf1";
/// Native NPSI header byte length (`4 magic + 4 version + 2 fmt + 4*4 dims = 26`).
pub const NPSI_HEADER_LEN: usize = 26;
/// Native NPSI 32-bit BGRA surface format tag (`0x452A60` / `0x452D30`).
pub const NPSI_FORMAT_BGRA32: u16 = 19;

/// Encode a BGRA surface into the native `NPSI` binary format (`0x452D30`).
pub fn encode_npsi(surface: &ImageSurface) -> Vec<u8> {
    let w = surface.width.max(0) as u32;
    let h = surface.height.max(0) as u32;
    let row_bytes = (w as usize) * 4;
    let mut out = Vec::with_capacity(NPSI_HEADER_LEN + row_bytes * (h as usize));
    out.extend_from_slice(NPSI_MAGIC);
    out.extend_from_slice(&NPSI_FORMAT_BGRA32.to_le_bytes());
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    for y in 0..h as usize {
        let start = y * surface.stride;
        out.extend_from_slice(&surface.pixels[start..start + row_bytes]);
    }
    out
}

/// Decode a native `NPSI` binary image (`0x452B90`).
pub fn decode_npsi(bytes: &[u8]) -> Result<ImageSurface> {
    ensure!(
        bytes.len() >= NPSI_HEADER_LEN && bytes.starts_with(NPSI_MAGIC),
        "reading NPSI header: truncated or invalid signature"
    );
    let _format = u16::from_le_bytes([bytes[8], bytes[9]]);
    let width = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
    let _disp_width = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    let height = u32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]);
    let _disp_height = u32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]);
    ensure!(
        width > 0 && height > 0 && width <= 16_384 && height <= 16_384,
        "reading NPSI header: invalid dimensions ({width}x{height})"
    );
    let pixel_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .context("reading NPSI header: pixel size overflow")?;
    let payload = &bytes[NPSI_HEADER_LEN..];
    ensure!(
        payload.len() >= pixel_bytes,
        "reading NPSI pixels: expected {pixel_bytes} bytes, got {}",
        payload.len()
    );
    let pixels = &payload[..pixel_bytes];
    let has_alpha = pixels.as_chunks::<4>().0.iter().any(|px| px[3] < 255);
    let mut surface =
        ImageSurface::allocate(width as i32, height as i32, i64::from(width), has_alpha)?;
    surface.pixels.copy_from_slice(pixels);
    Ok(surface)
}

/// A file that none of the native image readers recognize has no surface.
pub(crate) fn decode_image(bytes: &[u8]) -> Result<Option<ImageSurface>> {
    if bytes.starts_with(NPSI_MAGIC) {
        return decode_npsi(bytes).map(Some);
    }
    // The original loader at 0x454230 compares these eleven bytes before entering IJG.
    if bytes.starts_with(b"\xff\xd8\xff\xe0\x00\x10JFIF\0") {
        return decode_jpeg(bytes).map(Some);
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return png::decode(bytes);
    }
    if bytes.starts_with(b"BM") {
        return decode_bmp(bytes).map(Some);
    }
    Ok(None)
}

/// Decode an uncompressed Windows BMP (`0x404F20`: 24-bit BGR, 8-bit palettized, and 32-bit BGRA).
fn decode_bmp(bytes: &[u8]) -> Result<ImageSurface> {
    ensure!(
        bytes.len() >= 54 && bytes.starts_with(b"BM"),
        "reading BMP header: truncated file"
    );
    let data_offset = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]) as usize;
    let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    let width = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]);
    let height_raw = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]);
    let bpp = u16::from_le_bytes([bytes[28], bytes[29]]);
    let compression = u32::from_le_bytes([bytes[30], bytes[31], bytes[32], bytes[33]]);
    ensure!(
        dib_size >= 40 && width > 0 && height_raw != 0 && width <= 16_384,
        "reading BMP header: invalid dimensions ({width}x{height_raw})"
    );
    let top_down = height_raw < 0;
    let height = height_raw
        .checked_abs()
        .context("reading BMP header: invalid height")?;
    ensure!(
        height <= 16_384,
        "reading BMP header: invalid height {height}"
    );
    ensure!(
        compression == 0,
        "reading BMP header: unsupported compression {compression}"
    );
    ensure!(
        data_offset <= bytes.len(),
        "reading BMP header: pixel offset {data_offset} past EOF"
    );
    let w = width as usize;
    let h = height as usize;
    let padded_width = (i64::from(width) + 3) & !3;
    match bpp {
        24 => {
            // Native `0x404FD5`: 4-byte aligned 3-bytes-per-pixel rows, alpha forced to 0xFF.
            let src_stride = (w * 3 + 3) & !3;
            let needed = src_stride
                .checked_mul(h)
                .and_then(|n| data_offset.checked_add(n))
                .context("reading BMP pixels: size overflow")?;
            ensure!(
                bytes.len() >= needed,
                "reading BMP pixels: expected {needed} bytes, got {}",
                bytes.len()
            );
            let mut surface = ImageSurface::allocate(width, height, padded_width, false)?;
            for dst_y in 0..h {
                let src_y = if top_down { dst_y } else { h - 1 - dst_y };
                let srow = data_offset + src_y * src_stride;
                let drow = dst_y * surface.stride;
                for x in 0..w {
                    let sp = srow + x * 3;
                    let dp = drow + x * 4;
                    surface.pixels[dp] = bytes[sp];
                    surface.pixels[dp + 1] = bytes[sp + 1];
                    surface.pixels[dp + 2] = bytes[sp + 2];
                    surface.pixels[dp + 3] = 255;
                }
            }
            Ok(surface)
        }
        8 => {
            // Native `0x404F69` / `0x405080`: 256-entry BGRA palette starting at byte 54.
            let palette_offset = 14usize + dib_size as usize;
            let palette_end = data_offset.min(bytes.len());
            ensure!(
                palette_end >= palette_offset + 4,
                "reading BMP palette: truncated palette"
            );
            let palette = &bytes[palette_offset..palette_end];
            let entries = palette.len() / 4;
            let src_stride = (w + 3) & !3;
            let needed = src_stride
                .checked_mul(h)
                .and_then(|n| data_offset.checked_add(n))
                .context("reading BMP pixels: size overflow")?;
            ensure!(
                bytes.len() >= needed,
                "reading BMP pixels: expected {needed} bytes, got {}",
                bytes.len()
            );
            let mut surface = ImageSurface::allocate(width, height, padded_width, false)?;
            for dst_y in 0..h {
                let src_y = if top_down { dst_y } else { h - 1 - dst_y };
                let srow = data_offset + src_y * src_stride;
                let drow = dst_y * surface.stride;
                for x in 0..w {
                    let idx = usize::from(bytes[srow + x]);
                    let dp = drow + x * 4;
                    if idx < entries {
                        let p = idx * 4;
                        surface.pixels[dp] = palette[p];
                        surface.pixels[dp + 1] = palette[p + 1];
                        surface.pixels[dp + 2] = palette[p + 2];
                        surface.pixels[dp + 3] = 255;
                    } else {
                        surface.pixels[dp..dp + 4].copy_from_slice(&[0, 0, 0, 255]);
                    }
                }
            }
            Ok(surface)
        }
        32 => {
            let src_stride = w * 4;
            let needed = src_stride
                .checked_mul(h)
                .and_then(|n| data_offset.checked_add(n))
                .context("reading BMP pixels: size overflow")?;
            ensure!(
                bytes.len() >= needed,
                "reading BMP pixels: expected {needed} bytes, got {}",
                bytes.len()
            );
            let mut any_nonzero_alpha = false;
            let mut any_partial_alpha = false;
            let mut surface = ImageSurface::allocate(width, height, padded_width, false)?;
            for dst_y in 0..h {
                let src_y = if top_down { dst_y } else { h - 1 - dst_y };
                let srow = data_offset + src_y * src_stride;
                let drow = dst_y * surface.stride;
                let dst_slice = &mut surface.pixels[drow..drow + src_stride];
                dst_slice.copy_from_slice(&bytes[srow..srow + src_stride]);
                for px in dst_slice.as_chunks::<4>().0 {
                    if px[3] != 0 {
                        any_nonzero_alpha = true;
                    }
                    if px[3] < 255 {
                        any_partial_alpha = true;
                    }
                }
            }
            if !any_nonzero_alpha {
                // Standard Windows 32-bit BI_RGB BGRX BMPs leave the 4th byte as 0; treat as opaque.
                for dst_y in 0..h {
                    let drow = dst_y * surface.stride;
                    for px in surface.pixels[drow..drow + src_stride]
                        .as_chunks_mut::<4>()
                        .0
                    {
                        px[3] = 255;
                    }
                }
                surface.has_alpha = false;
            } else {
                surface.has_alpha = any_partial_alpha;
            }
            Ok(surface)
        }
        other => bail!("reading BMP header: unsupported bit depth {other}"),
    }
}

fn decode_jpeg(bytes: &[u8]) -> Result<ImageSurface> {
    let mut decoder = Decompressor::new()?;
    let header = decoder.read_header(bytes).context("reading JPEG header")?;
    ensure!(
        !header.is_lossless
            && !header.is_arithmetic
            && matches!(
                header.colorspace,
                Colorspace::Gray | Colorspace::YCbCr | Colorspace::RGB
            ),
        "unsupported JPEG encoding"
    );
    let width = i32::try_from(header.width)?;
    let height = i32::try_from(header.height)?;
    // The JPEG reader writes packed rows into an allocation rounded to four pixels.
    let padded_width = (i64::from(width) + 3) & !3;
    let mut surface = ImageSurface::allocate(width, height, padded_width, false)?;
    // TurboJPEG's accurate integer IDCT and fancy chroma upsampling match IJG 6b.
    decoder
        .decompress(
            bytes,
            Image {
                pixels: &mut surface.pixels,
                width: header.width,
                height: header.height,
                pitch: surface.stride,
                format: PixelFormat::BGRA,
            },
        )
        .context("decoding JPEG pixels")?;
    Ok(surface)
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLOR: &[u8] = include_bytes!("../fixtures/three_by_two.jpg");

    #[test]
    fn jpeg_rows_match_the_native_decoder() -> Result<()> {
        // An original 3 × 2 synthetic image encoded with 1:1 sampling.
        let surface = decode_image(COLOR)?.unwrap();
        assert_eq!((surface.width, surface.height, surface.stride), (3, 2, 12));
        assert!(!surface.has_alpha);
        // Captured from the RGB-to-BGRA loop at 0x4540E4.
        assert_eq!(
            surface.pixels,
            [
                10, 3, 248, 255, 25, 243, 5, 255, 226, 22, 5, 255, 7, 128, 232, 255, 247, 144, 17,
                255, 215, 27, 132, 255,
            ]
        );
        Ok(())
    }

    #[test]
    fn jpeg_reader_requires_the_native_signature_and_valid_dimensions() {
        let mut wrong_prefix = COLOR.to_vec();
        wrong_prefix[3] = 0xe1;
        assert!(decode_image(&wrong_prefix).unwrap().is_none());
        assert!(decode_image(&COLOR[..11]).is_err());
        let mut oversized = COLOR.to_vec();
        let sof = oversized
            .windows(2)
            .position(|m| m == [0xff, 0xc0])
            .unwrap();
        oversized[sof + 5..sof + 9].copy_from_slice(&[0xea, 0x60, 0xea, 0x60]);
        assert!(decode_image(&oversized)
            .unwrap_err()
            .to_string()
            .contains("native address space"));
    }

    #[test]
    fn surface_ids_are_unique_and_mark_dirty_bumps_revision() -> Result<()> {
        let mut a = ImageSurface::allocate(2, 2, 2, false)?;
        let b = ImageSurface::allocate(2, 2, 2, false)?;
        assert_ne!(a.id, b.id);
        assert!(a.id.0 >= 1);
        assert_eq!(a.revision, 1);
        assert_eq!(
            a.surface_key(),
            SurfaceKey {
                id: a.id,
                revision: 1
            }
        );
        a.mark_dirty();
        assert_eq!(a.revision, 2);
        assert_eq!(
            a.surface_key(),
            SurfaceKey {
                id: a.id,
                revision: 2
            }
        );
        Ok(())
    }

    #[test]
    fn npsi_encode_decode_and_100x75_thumbnail_match_native() -> Result<()> {
        let mut src = ImageSurface::allocate(800, 600, 800, true)?;
        for y in 0..600usize {
            for x in 0..800usize {
                let off = y * src.stride + x * 4;
                src.pixels[off] = (x & 0xFF) as u8;
                src.pixels[off + 1] = (y & 0xFF) as u8;
                src.pixels[off + 2] = ((x + y) & 0xFF) as u8;
                src.pixels[off + 3] = 0x40;
            }
        }
        let thumb = src.make_thumbnail_100x75()?;
        assert_eq!((thumb.width, thumb.height, thumb.stride), (100, 75, 400));
        assert!(!thumb.has_alpha);
        // Native 0x452A60 samples exact (col * 8, row * 8) with alpha forced to 0xFF.
        for row in [0usize, 1, 37, 74] {
            for col in [0usize, 1, 50, 99] {
                let off = row * thumb.stride + col * 4;
                let sx = col * 8;
                let sy = row * 8;
                assert_eq!(
                    &thumb.pixels[off..off + 4],
                    &[
                        (sx & 0xFF) as u8,
                        (sy & 0xFF) as u8,
                        ((sx + sy) & 0xFF) as u8,
                        0xFF,
                    ]
                );
            }
        }
        let encoded = encode_npsi(&thumb);
        assert_eq!(encoded.len(), NPSI_HEADER_LEN + 100 * 75 * 4);
        assert_eq!(&encoded[..8], NPSI_MAGIC);
        assert_eq!(u16::from_le_bytes([encoded[8], encoded[9]]), 19);
        let decoded = decode_image(&encoded)?.expect("decoded NPSI");
        assert_eq!((decoded.width, decoded.height), (100, 75));
        assert!(!decoded.has_alpha);
        assert_eq!(decoded.pixels, thumb.pixels);

        // Truncated header is rejected cleanly.
        assert!(decode_image(NPSI_MAGIC)
            .unwrap_err()
            .to_string()
            .contains("reading NPSI header"));
        Ok(())
    }

    fn build_bmp(width: i32, height_raw: i32, bpp: u16, palette: &[u8], payload: &[u8]) -> Vec<u8> {
        let data_offset = 54 + palette.len();
        let file_size = data_offset + payload.len();
        let mut out = vec![0u8; 54];
        out[0..2].copy_from_slice(b"BM");
        out[2..6].copy_from_slice(&(file_size as u32).to_le_bytes());
        out[10..14].copy_from_slice(&(data_offset as u32).to_le_bytes());
        out[14..18].copy_from_slice(&40u32.to_le_bytes());
        out[18..22].copy_from_slice(&width.to_le_bytes());
        out[22..26].copy_from_slice(&height_raw.to_le_bytes());
        out[26..28].copy_from_slice(&1u16.to_le_bytes());
        out[28..30].copy_from_slice(&bpp.to_le_bytes());
        out.extend_from_slice(palette);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn bmp_decodes_24bit_8bit_and_32bit_matching_native() -> Result<()> {
        // 1. 24-bit bottom-up BMP with odd width (3x2, stride 12 with 3 bytes row padding).
        let mut payload_24 = Vec::new();
        // Bottom row (y = 1): B,G,R for 3 pixels + 3 padding bytes.
        payload_24.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 0xAA, 0xBB, 0xCC]);
        // Top row (y = 0):
        payload_24.extend_from_slice(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 0xDD, 0xEE, 0xFF]);
        let bmp24 = build_bmp(3, 2, 24, &[], &payload_24);
        let s24 = decode_image(&bmp24)?.expect("decoded 24-bit BMP");
        assert_eq!((s24.width, s24.height, s24.stride), (3, 2, 12));
        assert!(!s24.has_alpha);
        assert_eq!(
            s24.pixels,
            [
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, // row 0
                1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, // row 1
            ]
        );

        // 2. 24-bit top-down BMP (negative height).
        let bmp24_td = build_bmp(3, -2, 24, &[], &payload_24);
        let s24_td = decode_image(&bmp24_td)?.expect("decoded top-down 24-bit BMP");
        assert_eq!(&s24_td.pixels[0..4], &[1, 2, 3, 255]);
        assert_eq!(&s24_td.pixels[12..16], &[10, 20, 30, 255]);

        // 3. 8-bit palettized bottom-up BMP (2x2, 4-byte padded rows).
        let palette = [11, 22, 33, 0, 44, 55, 66, 0];
        let payload_8 = [1, 0, 0, 0, 0, 1, 0, 0];
        let bmp8 = build_bmp(2, 2, 8, &palette, &payload_8);
        let s8 = decode_image(&bmp8)?.expect("decoded 8-bit BMP");
        assert_eq!((s8.width, s8.height), (2, 2));
        assert!(!s8.has_alpha);
        assert_eq!(
            s8.pixels,
            [
                11, 22, 33, 255, 44, 55, 66, 255, // top row
                44, 55, 66, 255, 11, 22, 33, 255, // bottom row
            ]
        );

        // 4. 32-bit BGRA BMP preserves real alpha, while all-zero-alpha BGRX is treated as opaque.
        let payload_32 = [5, 6, 7, 128, 8, 9, 10, 255];
        let bmp32 = build_bmp(2, -1, 32, &[], &payload_32);
        let s32 = decode_image(&bmp32)?.expect("decoded 32-bit BMP");
        assert!(s32.has_alpha);
        assert_eq!(s32.pixels, payload_32);

        let payload_bgrx = [1, 2, 3, 0, 4, 5, 6, 0];
        let bmp32_bgrx = build_bmp(2, -1, 32, &[], &payload_bgrx);
        let s32_bgrx = decode_image(&bmp32_bgrx)?.expect("decoded 32-bit BGRX BMP");
        assert!(!s32_bgrx.has_alpha);
        assert_eq!(s32_bgrx.pixels, [1, 2, 3, 255, 4, 5, 6, 255]);

        // 5. Truncated and unsupported bit-depth BMPs error cleanly.
        assert!(decode_image(b"BM")
            .unwrap_err()
            .to_string()
            .contains("reading BMP header"));
        let bmp16 = build_bmp(2, 2, 16, &[], &[0; 16]);
        assert!(decode_image(&bmp16)
            .unwrap_err()
            .to_string()
            .contains("unsupported bit depth 16"));
        Ok(())
    }

    #[test]
    #[ignore = "requires the analyzed game installation"]
    fn installed_config_bmps_decode_cleanly() -> Result<()> {
        let root = std::env::var_os("NSS_GAME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".."));
        let vfs = crate::vfs::Vfs::mount(&root)?;
        for (path, w, h) in [
            (b"cg/sys/config/url.bmp".as_slice(), 145, 26),
            (b"cg/sys/config/qr.bmp".as_slice(), 50, 50),
        ] {
            let bytes = vfs.resolve(path)?.read_all()?;
            let surface = decode_image(&bytes)?.expect("decoded installed BMP");
            assert_eq!((surface.width, surface.height), (w, h));
            assert!(!surface.has_alpha);
        }
        Ok(())
    }
}
