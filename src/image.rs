use anyhow::{bail, ensure, Context, Result};
use turbojpeg::{Colorspace, Decompressor, Image, PixelFormat};

/// Visible top-down BGRA rows, as read by the native sprite compositor.
#[derive(Debug, PartialEq, Eq)]
pub struct ImageSurface {
    pub width: i32,
    pub height: i32,
    /// Distance between the starts of neighboring rows in bytes.
    pub stride: usize,
    pub pixels: Vec<u8>,
    /// Whether the sprite compositor uses the alpha channel of each source pixel.
    pub has_alpha: bool,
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
        bail!("PNG texture decoding is pending");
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
    // The x86 allocator reserves two guard rows, aligns their width to four pixels,
    // and adds up to 127 bytes of padding. The JPEG reader itself writes packed rows.
    let padded_width = (i64::from(width) + 3) & !3;
    ensure!(
        padded_width * (i64::from(height) + 2) <= (i64::from(u32::MAX) - 127) / 4,
        "JPEG surface exceeds the native address space"
    );
    let stride = header.width * 4;
    let len = stride * header.height;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(len)
        .context("allocating JPEG surface")?;
    pixels.resize(len, 0);
    // TurboJPEG's accurate integer IDCT and fancy chroma upsampling match IJG 6b.
    decoder
        .decompress(
            bytes,
            Image {
                pixels: &mut pixels,
                width: header.width,
                height: header.height,
                pitch: stride,
                format: PixelFormat::BGRA,
            },
        )
        .context("decoding JPEG pixels")?;
    Ok(ImageSurface {
        width,
        height,
        stride,
        pixels,
        has_alpha: false,
    })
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
}
