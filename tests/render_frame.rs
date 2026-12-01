use anyhow::Result;
use nss_emulator::render::{
    compose_cpu, BlendMode, Layer, Mask, Rect, SpritePixel, Surface, Transition, Vulkan,
    FRAME_BYTES, FRAME_WIDTH,
};
use sha2::{Digest, Sha256};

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
        mask: None,
        transition: None,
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

#[test]
fn native_transition_lookup_for_revealing_and_hiding_the_background() {
    // Over 300 native ticks the first update advances 0.85 units. It changes the
    // lookup even though the integral byte position is still zero.
    let initial = Transition::new(Surface::Solid(0), 0, 255, 0, 100, false);
    let first_tick = Transition::new(Surface::Solid(0), 0, 255, 0, 100, true);
    assert_eq!(&initial.levels[..4], &[255, 0, 0, 0]);
    assert_eq!(&first_tick.levels[..4], &[255, 255, 0, 0]);
    // 0x446820, guest edge=100 and 100 linear ticks: hashes cover all green values.
    for (tick, reveal, hide) in [
        (
            1,
            "fc8c6d7e1bfceade1382a5e2df973991c36d5426a47112275ec4298399a842af",
            "4458a8a5934ce6f77510f77c637973f52573f30248e80b739b02293f2f2c5672",
        ),
        (
            10,
            "2734ede7bb02ce605382c78cd5a229a16b780c08b899026545981db59b8e3053",
            "c14b54c40dc7555c05212aa4f0932d52f0b61a09dc922c2346d1ecf613648238",
        ),
        (
            25,
            "d63e3ca9b2419bb602c034f1237635c92d906b9b7447309bd08a0d81cb37afe7",
            "5a909b6491088311917f6d3d5131e12d446bd2b39110fa6830bf78ba5c8a01bd",
        ),
        (
            50,
            "360f861a4697a2100a6bba24f3a46643b5afdc5326621e3ae7400a3dabda8e31",
            "a2201f66fe604d10b2cf72cf9f61b1dd5ce885bd032e026dcfcbcdeb408c1bae",
        ),
        (
            75,
            "731fa4ee73eec9daeab43b2175be666df988819fcece4bca139126538e85a86e",
            "09036f672e6addcb37328f9edd5bba974d907241bf983c6e77fd8d872c8af859",
        ),
        (
            99,
            "db033708adc04f5e066de2363c2584aaf442a93da8242e52c2d5e629e286adfd",
            "f8d84c8d63f439dab7cb7177325210efc98a5115936f4eb215d46b482fd144ae",
        ),
        (
            100,
            "3d6876a0146de8576eb2395a858de1213d1b92c65b779df3a331cfd5a4584546",
            "5341e6b2646979a70e57653007a1f310169421ec9bdd9f1a5648f75ade005af1",
        ),
    ] {
        let progress = (255 * tick / 100) as u8;
        for (from, to, level, expected) in
            [(0, 255, progress, reveal), (255, 0, 255 - progress, hide)]
        {
            let t = Transition::new(Surface::Solid(0), from, to, level, 100, true);
            assert_eq!(
                hex::encode(Sha256::digest(t.levels)),
                expected,
                "tick {tick}, {from} to {to}"
            );
        }
    }
}

fn compare_native_effects(
    mut compare: impl FnMut(Layer<'_>, &[u32; 8]) -> Result<()>,
) -> Result<()> {
    let bytes = |words: [u32; 8]| words.map(u32::to_le_bytes).concat();
    let pixels = bytes([
        0x00e08020, 0x01e08020, 0x7fe08020, 0x80e08020, 0xfee08020, 0xffe08020, 0xffe08020,
        0xffe08020,
    ]);
    let masks = bytes([
        0x54000000, 0x027f1124, 0x432712f2, 0x14ffffff, 0xcd324354, 0x1280a030, 0xe0ffffff,
        0x87ffffff,
    ]);
    let ramp = bytes([0, 64, 128, 255, 65, 93, 131, 255].map(|v| 0xff9900cc | v << 8));
    fn row(pixels: &[u8]) -> Surface<'_> {
        Surface::Bgra {
            pixels,
            width: 8,
            height: 1,
            stride: 32,
        }
    }
    let rect = rect(11, 7, 8, 1);
    let mask = Mask {
        surface: row(&masks),
        destination: rect,
    };
    let transition = Transition {
        surface: row(&ramp),
        levels: std::array::from_fn(|i| i as u8),
    };
    // Original 0x4131D0 and 0x413200, with full pairs and clipped odd tails.
    // The additive, alpha-bearing stencil path is the one used by FlashStart.
    let mut count = 0;
    for line in include_str!("../fixtures/masked_pixels.tsv")
        .lines()
        .filter(|l| !l.starts_with('#'))
    {
        let fields: Vec<_> = line.split('\t').collect();
        let mut d = layer(row(&pixels), rect);
        d.mode = match fields[1] {
            "101" => BlendMode::Normal,
            "2" => BlendMode::Add,
            "3" => BlendMode::Subtract,
            _ => panic!("unknown captured mode"),
        };
        d.has_alpha = fields[2] == "1";
        d.opacity = fields[3].parse()?;
        d.clip = Some(Rect {
            width: fields[4].parse()?,
            ..rect
        });
        if fields[0] != "transition" {
            d.mask = Some(mask);
        }
        if fields[0] != "mask" {
            d.transition = Some(transition);
        }
        let expected: Vec<_> = fields[5..]
            .iter()
            .map(|w| u32::from_str_radix(w, 16))
            .collect::<Result<_, _>>()?;
        compare(d, &expected.try_into().expect("eight native pixels"))?;
        count += 1;
    }
    assert_eq!(count, 72);
    // Native MM0 seeded to zero. Leading white pairs accumulate source bytes,
    // black pairs leave the previous active result in MM0, and a scaled blit reloads its destination.
    let small = bytes(std::array::from_fn(|i| 0x01020304 + 0x01010101 * i as u32));
    let mut d = layer(row(&small), rect);
    d.mode = BlendMode::Add;
    d.mask = Some(Mask {
        surface: Surface::Solid(0xffffffff),
        destination: rect,
    });
    compare(
        d,
        &[
            0x01020304, 0x02030405, 0x0406080a, 0x06080a0c, 0x090c0f12, 0x0c0f1215, 0x1014181c,
            0x14181c20,
        ],
    )?;
    let runs = bytes([
        0x804080c0, 0x804080c0, 0xff000000, 0xff000000, 0xffffffff, 0xffffffff, 0xffffffff,
        0xffffffff,
    ]);
    d.mask = Some(Mask {
        surface: row(&runs),
        destination: rect,
    });
    compare(
        d,
        &[
            0x804021d3, 0x814022d3, 0x804020d0, 0x804020d0, 0x854628db, 0x87472adc, 0x8c4e31e5,
            0x8f5034e7,
        ],
    )?;
    d.destination.width = 16;
    d.mask = Some(Mask {
        surface: Surface::Solid(0xffffffff),
        destination: rect,
    });
    compare(
        d,
        &[
            0x814223d4, 0x814223d4, 0x824324d5, 0x824324d5, 0x834425d6, 0x834425d6, 0x844526d7,
            0x844526d7,
        ],
    )
}

#[test]
fn cpu_matches_native_masked_and_transition_pixels() -> Result<()> {
    let mut frame = vec![0; FRAME_BYTES];
    compare_native_effects(|d, expected| {
        compose_cpu(0x804020D0, &[d], &mut frame)?;
        assert_eq!(std::array::from_fn(|i| pixel(&frame, 11 + i, 7)), *expected);
        Ok(())
    })
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_matches_native_masked_and_transition_pixels() -> Result<()> {
    let mut gpu = Vulkan::new()?;
    compare_native_effects(|d, expected| {
        let frame = gpu.compose(0x804020D0, &[d])?;
        assert_eq!(std::array::from_fn(|i| pixel(frame, 11 + i, 7)), *expected);
        Ok(())
    })
}

fn compare_native_mask_coordinates(
    render: impl FnOnce(u32, &[Layer<'_>], &mut [u8]) -> Result<()>,
) -> Result<()> {
    let mask_pixels = [0x11, 0x25, 0x40, 0x71, 0xb3]
        .map(|blue| [blue, 0, 0, 255])
        .concat();
    // Original rows from the quad builder (0x471AA0), mask rasterizer (0x4134D0)
    // and white sprite blit (0x4131D0). The first row advances past x = -2,
    // then clips again at x = 1. Its 16.16 increment is 21845.
    let cases = [
        (5, 12, -2, 1, [0, 0x10, 0x24, 0x24, 0x24, 0x3f, 0x3f, 0x3f]),
        (5, 5, 0, 0, [0x10, 0x24, 0x3f, 0x70, 0xb2, 0, 0, 0]),
        (5, 4, 0, 0, [0x10, 0x24, 0x3f, 0x70, 0, 0, 0, 0]),
        (1, 8, 0, 0, [0x10; 8]),
        (5, 2, 0, 0, [0x10, 0x3f, 0, 0, 0, 0, 0, 0]),
    ];
    let mut draws = Vec::new();
    for (y, &(width, span, origin, left, _)) in cases.iter().enumerate() {
        let y = y as i32;
        let mut draw = layer(Surface::Solid(0xffffffff), rect(0, y, 8, 1));
        draw.clip = Some(rect(left, y, 8 - left as u32, 1));
        draw.mask = Some(Mask {
            surface: Surface::Bgra {
                pixels: &mask_pixels,
                width,
                height: 1,
                stride: width as usize * 4,
            },
            destination: rect(origin, y, span, 1),
        });
        draws.push(draw);
    }
    let mut frame = vec![0; FRAME_BYTES];
    render(0xff000000, &draws, &mut frame)?;
    for (y, (_, _, _, _, expected)) in cases.into_iter().enumerate() {
        let pixels = std::array::from_fn(|x| pixel(&frame, x, y));
        assert_eq!(pixels, expected.map(|blue| 0xff000000 | blue), "row {y}");
    }
    Ok(())
}

#[test]
fn cpu_matches_native_horizontal_mask_sampling() -> Result<()> {
    compare_native_mask_coordinates(compose_cpu)
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_matches_native_horizontal_mask_sampling() -> Result<()> {
    let mut gpu = Vulkan::new()?;
    compare_native_mask_coordinates(|clear, layers, frame| {
        frame.copy_from_slice(gpu.compose(clear, layers)?);
        Ok(())
    })
}
