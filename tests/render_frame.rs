use anyhow::Result;
use nss_emulator::render::{
    compose_cpu, BlendMode, Layer, Rect, SpritePixel, Surface, Vulkan, FRAME_BYTES, FRAME_WIDTH,
};

fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn layer(surface: Surface<'_>, destination: Rect) -> Layer<'_> {
    Layer {
        surface,
        destination,
        clip: None,
        has_alpha: false,
        opacity: 255,
        mode: BlendMode::Normal,
    }
}

fn pixel(frame: &[u8], x: usize, y: usize) -> u32 {
    let offset = (y * FRAME_WIDTH as usize + x) * 4;
    u32::from_le_bytes(frame[offset..offset + 4].try_into().unwrap())
}

#[test]
fn clipped_scanlines_form_new_pairs_and_keep_the_native_odd_tail() -> Result<()> {
    // Captured from the original 0x4131D0 with an 8-pixel span clipped to x=1..=5.
    let clear = 0x804020d0;
    let mut frame = vec![0; FRAME_BYTES];
    let source = Surface::Solid(0xffe08020);
    let mut d = layer(source, rect(0, 0, 8, 1));
    d.clip = Some(rect(1, 0, 5, 1));
    d.has_alpha = true;
    compose_cpu(clear, &[d], &mut frame)?;
    assert_eq!(
        (0..8).map(|x| pixel(&frame, x, 0)).collect::<Vec<_>>(),
        [clear, 0xffe08020, 0xffe08020, 0xffe08020, 0xffe08020, 0xfedf7f20, clear, clear]
    );
    d.has_alpha = false;
    d.opacity = 128;
    d.mode = BlendMode::Add;
    compose_cpu(clear, &[d], &mut frame)?;
    assert_eq!(
        (0..8).map(|x| pixel(&frame, x, 0)).collect::<Vec<_>>(),
        [clear, 0xffb060e0, 0xffb060e0, 0xffb060e0, 0xffb060e0, 0x7f9040e0, clear, clear]
    );
    Ok(())
}

#[test]
fn positions_clips_and_order_preserve_top_down_rows_and_scaled_source_coordinates() -> Result<()> {
    let pixels = [
        0x21, 0, 0, 255, 0x22, 0, 0, 255, 0x23, 0, 0, 255, 0xde, 0xad, 0x31, 0, 0, 255, 0x32, 0, 0,
        255, 0x33, 0, 0, 255,
    ];
    let image = Surface::Bgra {
        pixels: &pixels,
        width: 3,
        height: 2,
        stride: 14,
    };
    let background = layer(Surface::Solid(0xff112233), rect(0, 0, 6, 5));
    let mut sprite = layer(image, rect(-1, -1, 6, 4));
    sprite.clip = Some(rect(1, 0, 3, 3));
    let mut overlay = layer(Surface::Solid(0xff010101), rect(2, 2, 1, 1));
    overlay.mode = BlendMode::Subtract;
    let mut frame = vec![0; FRAME_BYTES];
    compose_cpu(0, &[background, sprite, overlay], &mut frame)?;
    assert_eq!(pixel(&frame, 0, 0), 0xff112233);
    assert_eq!(pixel(&frame, 1, 0), 0xff000022);
    assert_eq!(pixel(&frame, 3, 0), 0xff000023);
    assert_eq!(pixel(&frame, 1, 1), 0xff000032);
    assert_eq!(pixel(&frame, 2, 2), 0x00000031);
    assert_eq!(pixel(&frame, 3, 2), 0xff000033);
    assert_eq!(pixel(&frame, 4, 2), 0xff112233);
    assert_eq!(pixel(&frame, 0, 599), 0);
    sprite.destination = rect(i32::MIN, 0, u32::MAX, 1);
    sprite.clip = Some(rect(5, 0, 1, 1));
    compose_cpu(7, &[sprite], &mut frame)?;
    assert_eq!(pixel(&frame, 5, 0), 0xff000022);
    Ok(())
}

#[test]
fn invalid_visible_sources_leave_the_output_untouched() {
    let mut frame = vec![0x7d; FRAME_BYTES];
    let invalid = Surface::Bgra {
        pixels: &[0; 8],
        width: 2,
        height: 2,
        stride: usize::MAX,
    };
    let valid = layer(Surface::Solid(0xffff0000), rect(0, 0, 5, 1));
    let bad = layer(invalid, rect(0, 1, 2, 2));
    assert!(compose_cpu(0, &[valid, bad], &mut frame).is_err());
    assert!(frame.iter().all(|&v| v == 0x7d));
    assert!(compose_cpu(0, &[valid], &mut frame[..4]).is_err());
    let mut hidden = bad;
    hidden.destination.x = -2;
    compose_cpu(0, &[valid, hidden], &mut frame).unwrap();
    assert_eq!(pixel(&frame, 4, 0), 0xffff0000);
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_composes_repeated_overlapping_frames_and_matches_the_reference() -> Result<()> {
    let mut gpu = Vulkan::new()?;
    let mut expected = vec![0; FRAME_BYTES];
    {
        let empty = gpu.compose(0x748da6bf, &[])?;
        assert_eq!(pixel(empty, 799, 599), 0x748da6bf);
    }
    let mut large = vec![0; FRAME_BYTES];
    for (i, pixel) in large.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *pixel = [i as u8, (i >> 5) as u8, (i >> 12) as u8, 255];
    }
    // The output buffer first grows for a full image. The same source allocation
    // is changed between frames and drawn twice within each frame.
    for frame_index in 0..2 {
        large[37] ^= 0xfa;
        let full = Surface::Bgra {
            pixels: &large,
            width: 800,
            height: 600,
            stride: 3200,
        };
        let preview = layer(full, rect(1, 8, 19, 11));
        let pair_bytes = [
            241, 33, 0, 255, 24, 6, 86, 255, 25, 226, 233, 0, 13, 33, 237, 5, 0xaa, 0xbb, 251, 33,
            0, 255, 13, 126, 11, 0, 55, 26, 211, 154, 26, 31, 17, 255,
        ];
        let pattern = Surface::Bgra {
            pixels: &pair_bytes,
            width: 4,
            height: 2,
            stride: 18,
        };
        let mut layers = vec![layer(full, rect(0, 0, 800, 600)), preview];
        for (i, mode) in [BlendMode::Normal, BlendMode::Add, BlendMode::Subtract]
            .into_iter()
            .enumerate()
        {
            for (j, opacity) in [0, 1, 128, 255].into_iter().enumerate() {
                for has_alpha in [false, true] {
                    let x = (4 * j + i) as i32 - 2;
                    let y = (2 * i + j) as i32;
                    let mut d = layer(pattern, rect(x, y, 11, 5));
                    d.clip = Some(rect(x + 1, 0, 9, 40));
                    d.mode = mode;
                    d.opacity = opacity;
                    d.has_alpha = has_alpha;
                    layers.push(d);
                }
            }
        }
        layers.push(layer(Surface::Solid(0xff891237), rect(780, 599, 199, 120)));
        let clear = 0x9876ab01;
        compose_cpu(clear, &layers, &mut expected)?;
        let actual = gpu.compose(clear, &layers)?;
        assert_eq!(actual.len(), FRAME_BYTES);
        assert_eq!(
            actual.iter().zip(&expected).position(|(a, b)| a != b),
            None,
            "first mismatched BGRA byte on frame {frame_index}"
        );
        // This switches the shared descriptor to the verifier's buffer. The next
        // frame must rebind the cached frame allocation.
        let p = SpritePixel {
            mode: BlendMode::Normal,
            opacity: 255,
            has_alpha: false,
            source: 0x12345678,
            neighbor: None,
            destination: 0,
        };
        let mut output = [0];
        gpu.blend(&[p], &mut output)?;
        assert_eq!(output, [p.source]);
    }
    let last = gpu.compose(0x3210def1, &[])?;
    assert_eq!(pixel(last, 0, 0), 0x3210def1);
    assert_eq!(pixel(last, 799, 599), 0x3210def1);
    Ok(())
}
