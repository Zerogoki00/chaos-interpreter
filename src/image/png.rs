use super::ImageSurface;
use anyhow::{ensure, Context, Result};
use png::{BitDepth, ColorType, Decoder, ScaledFloat, Transformations};
use std::io::Cursor;

pub(super) fn decode(bytes: &[u8]) -> Result<Option<ImageSurface>> {
    let mut decoder = Decoder::new(Cursor::new(bytes));
    let header = decoder.read_header_info().context("reading PNG header")?;
    ensure!(!header.interlaced, "interlaced PNG decoding is pending");
    // The native noninterlaced loader declines grayscale and grayscale-alpha files.
    if matches!(
        header.color_type,
        ColorType::Grayscale | ColorType::GrayscaleAlpha
    ) {
        return Ok(None);
    }
    ensure!(
        header.bit_depth != BitDepth::Sixteen,
        "16-bit PNG decoding is pending"
    );
    let width = i32::try_from(header.width)?;
    let height = i32::try_from(header.height)?;
    let padded_width = width
        .checked_add(width & 1)
        .context("PNG width exceeds the native address space")?;
    let source_color = header.color_type;
    if source_color == ColorType::Indexed {
        // Only palette images expand tRNS; a truecolor RGB key is ignored by the game.
        decoder.set_transformations(Transformations::EXPAND);
    }
    let mut reader = decoder.read_info().context("reading PNG metadata")?;
    ensure!(
        reader.info().animation_control.is_none(),
        "animated PNG decoding is pending"
    );
    let (color, depth) = reader.output_color_type();
    ensure!(
        depth == BitDepth::Eight && matches!(color, ColorType::Rgb | ColorType::Rgba),
        "unsupported PNG pixel format"
    );
    let channels = color.samples();
    let gamma = color_table(reader.info().gamma(), source_color);
    let mut surface = ImageSurface::allocate(padded_width, height, i64::from(padded_width), true)?;
    for dst in surface.pixels.chunks_exact_mut(surface.stride) {
        let row = reader
            .next_row()
            .context("decoding PNG row")?
            .context("missing PNG row")?;
        let src = row.data();
        ensure!(
            src.len() == width as usize * channels,
            "invalid PNG row size"
        );
        // Padding keeps the zero-filled transparent black pixel from the native allocation.
        let (pixels, _) = dst.as_chunks_mut::<4>();
        for (pixel, out) in src.chunks_exact(channels).zip(pixels) {
            *out = [
                gamma[usize::from(pixel[2])],
                gamma[usize::from(pixel[1])],
                gamma[usize::from(pixel[0])],
                pixel.get(3).copied().unwrap_or(255),
            ];
        }
    }
    reader.finish().context("finishing PNG")?;
    Ok(Some(surface))
}

fn color_table(file_gamma: Option<ScaledFloat>, color: ColorType) -> [u8; 256] {
    // The native RGB reader skips differences within 0.05. Both alpha-capable paths
    // apply their libpng 1.2.5 correction whenever the file specifies a positive gamma.
    if let Some(gamma) = file_gamma {
        let file = f64::from(gamma.into_scaled()) / 100_000.0;
        let product = 2.2 * file;
        if product > 0.0 && (color != ColorType::Rgb || (product - 1.0).abs() > 0.05) {
            let exponent = 1.0 / (f64::from(file as f32) * f64::from(2.2f32));
            return std::array::from_fn(|i| {
                (255.0 * (i as f64 / 255.0).powf(exponent)).round() as u8
            });
        }
    }
    std::array::from_fn(|i| i as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use png::Encoder;

    fn sample(
        color: ColorType,
        depth: BitDepth,
        rows: &[u8],
        configure: impl FnOnce(&mut Encoder<'_, &mut Vec<u8>>),
    ) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        let mut encoder = Encoder::new(&mut data, 3, 2);
        encoder.set_color(color);
        encoder.set_depth(depth);
        configure(&mut encoder);
        encoder.write_header()?.write_image_data(rows)?;
        Ok(data)
    }

    #[test]
    fn odd_rgb_rows_apply_native_gamma_and_ignore_the_transparent_key() -> Result<()> {
        let rows = [
            3, 1, 2, 200, 99, 4, 17, 63, 82, 6, 0, 255, 14, 1, 33, 155, 63, 91,
        ];
        let bytes = sample(ColorType::Rgb, BitDepth::Eight, &rows, |enc| {
            enc.set_source_gamma(ScaledFloat::from_scaled(50_000));
            enc.set_trns([0, 3, 0, 1, 0, 2].as_slice());
        })?;
        let surface = decode(&bytes)?.unwrap();
        assert_eq!((surface.width, surface.height, surface.stride), (4, 2, 16));
        assert!(surface.has_alpha);
        // BGRA bytes captured from both x86 output rows, including their extra pixel.
        assert_eq!(
            surface.pixels,
            [
                3, 2, 4, 255, 6, 108, 204, 255, 91, 72, 22, 255, 0, 0, 0, 0, 255, 0, 8, 255, 40, 2,
                18, 255, 100, 72, 162, 255, 0, 0, 0, 0,
            ]
        );
        Ok(())
    }

    #[test]
    fn png_gamma_tables_use_single_precision_inputs_for_the_exponent() {
        for (gamma, input, expected) in [(48_888, 63, 70), (11_575, 227, 162)] {
            let lut = color_table(Some(ScaledFloat::from_scaled(gamma)), ColorType::Rgb);
            assert_eq!(lut[input], expected);
        }
    }

    #[test]
    fn near_identity_gamma_depends_on_the_original_png_color_type() -> Result<()> {
        let gamma = ScaledFloat::from_scaled(47_000);
        let rgb = sample(ColorType::Rgb, BitDepth::Eight, &[64; 18], |enc| {
            enc.set_source_gamma(gamma);
        })?;
        let rgba = sample(ColorType::Rgba, BitDepth::Eight, &[64; 24], |enc| {
            enc.set_source_gamma(gamma);
        })?;
        let indexed = sample(ColorType::Indexed, BitDepth::Eight, &[0; 6], |enc| {
            enc.set_source_gamma(gamma);
            enc.set_palette([200, 99, 4].as_slice());
            enc.set_trns([64].as_slice());
        })?;
        // Original libpng paths leave alpha uncorrected for palette and RGBA sources.
        for (file, expected) in [
            (rgb, [64, 64, 64, 255]),
            (rgba, [67, 67, 67, 64]),
            (indexed, [5, 102, 202, 64]),
        ] {
            assert_eq!(&decode(&file)?.unwrap().pixels[..4], &expected);
        }
        Ok(())
    }

    #[test]
    fn palette_transparency_survives_unpacking_and_row_padding() -> Result<()> {
        let bytes = sample(ColorType::Indexed, BitDepth::Two, &[0x18, 0x90], |enc| {
            enc.set_palette([3, 1, 2, 200, 99, 4, 17, 63, 82].as_slice());
            enc.set_trns([0, 128, 255].as_slice());
        })?;
        let surface = decode(&bytes)?.unwrap();
        assert_eq!(
            surface.pixels,
            [
                2, 1, 3, 0, 4, 99, 200, 128, 82, 63, 17, 255, 0, 0, 0, 0, 82, 63, 17, 255, 4, 99,
                200, 128, 2, 1, 3, 0, 0, 0, 0, 0,
            ]
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires the analyzed game installation"]
    fn title_art_matches_native_alpha_and_gamma() -> Result<()> {
        use crate::vfs::Vfs;
        use sha2::{Digest, Sha256};
        use std::path::PathBuf;
        let root =
            std::env::var_os("NSS_GAME_DIR").map_or_else(|| PathBuf::from(".."), PathBuf::from);
        let vfs = Vfs::mount(&root)?;
        for (path, width, height, expected) in [
            (
                "cg/sys/title/title-logo.png",
                370,
                157,
                "516f40317003509901673427ae58f1df3b41f7434c90a962251c8314854f286e",
            ),
            (
                "cg/sys/title/title-logo2.png",
                200,
                18,
                "9c2015d597893fe4308bd7c2163e38279a55b272f1006dbf7795241ce5f54386",
            ),
            (
                "cg/sys/title/st-001.png",
                76,
                20,
                "ae428892ed418e9eb0a94dd987283c6d14c095971b0b239c2212a1ea4490911e",
            ),
            (
                "cg/data/title.png",
                800,
                600,
                "144a18a0f25be88e0dd2d12c96fbf5f957d6afab23dc17d5d6fc79a3f95b3f61",
            ),
        ] {
            let bytes = vfs.resolve(path.as_bytes())?.read_all()?;
            let surface = decode(&bytes)?.unwrap();
            assert_eq!((surface.width, surface.height), (width, height));
            assert!(surface.has_alpha);
            assert_eq!(
                format!("{:x}", Sha256::digest(&surface.pixels)),
                expected,
                "{path}"
            );
        }
        Ok(())
    }
}
