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

/// A file that none of the native image readers recognize has no surface.
pub(crate) fn decode_image(bytes: &[u8]) -> Result<Option<ImageSurface>> {
    if bytes.starts_with(b"NPSI\xc4\xbb\xf2\xf1") {
        bail!("NPSI texture decoding is pending");
    }
    // The original loader at 0x454230 compares these eleven bytes before entering IJG.
    if bytes.starts_with(b"\xff\xd8\xff\xe0\x00\x10JFIF\0") {
        return decode_jpeg(bytes).map(Some);
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return png::decode(bytes);
    }
    if bytes.starts_with(b"BM") {
        bail!("BMP texture decoding is pending");
    }
    Ok(None)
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
}
