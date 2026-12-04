use anyhow::Result;
use chaos_interpreter::movie::MovieDecoder;
use chaos_interpreter::render::{
    compose_cpu, BlendMode, Layer, Mask, Rect, SpritePixel, Surface, SurfaceId, SurfaceKey,
    Transition, Vulkan, FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH,
};
use sha2::{Digest, Sha256};
use std::path::Path;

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
        smoothing: false,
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
    let image = Surface::ephemeral_bgra(&pixels, 3, 2, 14);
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
    let invalid = Surface::ephemeral_bgra(&[0; 8], 2, 2, usize::MAX);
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
        let full = Surface::ephemeral_bgra(&large, 800, 600, 3200);
        let preview = layer(full, rect(1, 8, 19, 11));
        let pair_bytes = [
            241, 33, 0, 255, 24, 6, 86, 255, 25, 226, 233, 0, 13, 33, 237, 5, 0xaa, 0xbb, 251, 33,
            0, 255, 13, 126, 11, 0, 55, 26, 211, 154, 26, 31, 17, 255,
        ];
        let pattern = Surface::ephemeral_bgra(&pair_bytes, 4, 2, 18);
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
        Surface::ephemeral_bgra(pixels, 8, 1, 32)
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
            surface: Surface::ephemeral_bgra(&mask_pixels, width, 1, width as usize * 4),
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

fn fill_bgra(width: usize, height: usize, stride: usize, seed: u8) -> Vec<u8> {
    let mut bytes = vec![0xaa; stride * height];
    for y in 0..height {
        for x in 0..width {
            let i = y * stride + x * 4;
            bytes[i] = seed.wrapping_add((x * 3 + y * 5) as u8);
            bytes[i + 1] = seed.wrapping_mul(3).wrapping_add((x * 7 + y) as u8);
            bytes[i + 2] = seed.wrapping_mul(7).wrapping_add((x + y * 11) as u8);
            bytes[i + 3] = 255;
        }
    }
    bytes
}

fn assert_gpu_matches_cpu(
    gpu: &mut Vulkan,
    clear: u32,
    layers: &[Layer<'_>],
    label: &str,
) -> Result<()> {
    let mut expected = vec![0; FRAME_BYTES];
    compose_cpu(clear, layers, &mut expected)?;
    let actual = gpu.compose(clear, layers)?;
    assert_eq!(actual.len(), FRAME_BYTES);
    assert_eq!(
        actual.iter().zip(&expected).position(|(a, b)| a != b),
        None,
        "first mismatched BGRA byte in {label}"
    );
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_surface_pool_caches_static_updates_revisions_and_keeps_ephemeral_fresh() -> Result<()> {
    let mut gpu = Vulkan::new()?;

    // Static persistent surface with padded stride: uploaded once, then reused with zero copies.
    let mut static_pixels = fill_bgra(32, 16, 32 * 4 + 12, 17);
    let static_id = SurfaceId::next();
    let static_surface = Surface::Bgra {
        pixels: &static_pixels,
        width: 32,
        height: 16,
        stride: 32 * 4 + 12,
        key: Some(SurfaceKey {
            id: static_id,
            revision: 1,
        }),
    };
    let static_layer = layer(static_surface, rect(10, 20, 64, 32));
    assert_gpu_matches_cpu(&mut gpu, 0xff102030, &[static_layer], "static frame 1")?;
    let s1 = gpu.upload_stats();
    assert_eq!(s1.surface_uploads, 1);
    assert_eq!(s1.ephemeral_uploads, 0);
    assert_eq!(s1.resident_surfaces, 1);
    assert_eq!(s1.resident_bytes, 32 * 16 * 4);

    // Repeating the same static frame incurs zero CPU-to-GPU pixel uploads.
    for frame_idx in 2..=4 {
        assert_gpu_matches_cpu(
            &mut gpu,
            0xff102030,
            &[static_layer],
            &format!("static frame {frame_idx}"),
        )?;
        let stats = gpu.upload_stats();
        assert_eq!(stats.surface_uploads, 1);
        assert_eq!(stats.ephemeral_uploads, 0);
    }

    // Mutating pixels and bumping revision overwrites the resident slot in place.
    static_pixels[0] ^= 0xff;
    static_pixels[1] ^= 0x55;
    let updated_surface = Surface::Bgra {
        pixels: &static_pixels,
        width: 32,
        height: 16,
        stride: 32 * 4 + 12,
        key: Some(SurfaceKey {
            id: static_id,
            revision: 2,
        }),
    };
    assert_gpu_matches_cpu(
        &mut gpu,
        0xff102030,
        &[layer(updated_surface, rect(10, 20, 64, 32))],
        "static revision 2",
    )?;
    let s2 = gpu.upload_stats();
    assert_eq!(s2.surface_uploads, 2);
    assert_eq!(s2.resident_surfaces, 1);
    assert_eq!(s2.surface_evictions, 0);

    // MovieDecoder::sample bumps ImageSurface::revision only when a new picture is decoded.
    let movie_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/movie_timestamps.nut");
    let mut movie = MovieDecoder::open(&movie_path, false)?.unwrap();
    let movie_rev_initial = movie.surface().revision;
    fn movie_layer(m: &MovieDecoder) -> Layer<'_> {
        layer(Surface::from_image(m.surface()), rect(100, 50, 4, 2))
    }
    assert_gpu_matches_cpu(&mut gpu, 0xff000000, &[movie_layer(&movie)], "movie t=0")?;
    let m1 = gpu.upload_stats();
    assert_eq!(m1.surface_uploads, 3);
    assert_eq!(m1.resident_surfaces, 2);

    // Same picture at 39 ms -> revision unchanged -> zero re-uploads.
    movie.sample(39, false)?;
    assert_eq!(movie.surface().revision, movie_rev_initial);
    assert_gpu_matches_cpu(&mut gpu, 0xff000000, &[movie_layer(&movie)], "movie t=39")?;
    assert_eq!(gpu.upload_stats().surface_uploads, 3);

    // New picture at 40 ms -> copy_pixels calls mark_dirty() -> exactly 1 in-place upload.
    movie.sample(40, false)?;
    assert_eq!(movie.surface().revision, movie_rev_initial + 1);
    assert_gpu_matches_cpu(&mut gpu, 0xff000000, &[movie_layer(&movie)], "movie t=40")?;
    let m2 = gpu.upload_stats();
    assert_eq!(m2.surface_uploads, 4);
    assert_eq!(m2.resident_surfaces, 2);

    // Ephemeral (`key: None`) surfaces mutated in place must never serve stale pixels.
    let mut ephemeral_pixels = fill_bgra(16, 8, 64, 9);
    for step in 0..3u8 {
        for byte in &mut ephemeral_pixels {
            *byte = byte.wrapping_add(step * 41 + 7);
        }
        let ephemeral = Surface::ephemeral_bgra(&ephemeral_pixels, 16, 8, 64);
        assert_gpu_matches_cpu(
            &mut gpu,
            0xff050607,
            &[layer(ephemeral, rect(200, 120, 16, 8))],
            &format!("ephemeral mutation {step}"),
        )?;
    }
    assert_eq!(gpu.upload_stats().ephemeral_uploads, 3);
    assert_eq!(gpu.upload_stats().surface_uploads, 4);
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_surface_pool_lru_eviction_and_overflow_fallback() -> Result<()> {
    // 128 KiB pool holds at most two 128x128 BGRA surfaces (64 KiB each).
    let mut gpu = Vulkan::with_surface_pool_limit(128 * 1024)?;
    let px_a = fill_bgra(128, 128, 128 * 4, 11);
    let px_b = fill_bgra(128, 128, 128 * 4, 73);
    let px_c = fill_bgra(128, 128, 128 * 4, 199);
    fn surf(pixels: &[u8], id: SurfaceId) -> Surface<'_> {
        Surface::Bgra {
            pixels,
            width: 128,
            height: 128,
            stride: 128 * 4,
            key: Some(SurfaceKey { id, revision: 1 }),
        }
    }
    let id_a = SurfaceId::next();
    let id_b = SurfaceId::next();
    let id_c = SurfaceId::next();
    let la = layer(surf(&px_a, id_a), rect(0, 0, 128, 128));
    let lb = layer(surf(&px_b, id_b), rect(128, 0, 128, 128));
    let lc = layer(surf(&px_c, id_c), rect(256, 0, 128, 128));

    // Frame 1: A and B fill the 128 KiB pool.
    assert_gpu_matches_cpu(&mut gpu, 0xff000000, &[la, lb], "lru frame 1 (A+B)")?;
    let s1 = gpu.upload_stats();
    assert_eq!(s1.surface_uploads, 2);
    assert_eq!(s1.surface_evictions, 0);
    assert_eq!(s1.resident_surfaces, 2);

    // Frame 2: touch B so A becomes strictly least-recently-used.
    assert_gpu_matches_cpu(&mut gpu, 0xff000000, &[lb], "lru frame 2 (B)")?;
    assert_eq!(gpu.upload_stats().surface_uploads, 2);

    // Frame 3: C evicts A (LRU), keeping B resident.
    assert_gpu_matches_cpu(&mut gpu, 0xff000000, &[lc], "lru frame 3 (C)")?;
    let s3 = gpu.upload_stats();
    assert_eq!(s3.surface_uploads, 3);
    assert_eq!(s3.surface_evictions, 1);
    assert_eq!(s3.resident_surfaces, 2);

    // Frame 4: B and C are both still resident -> zero uploads!
    assert_gpu_matches_cpu(&mut gpu, 0xff000000, &[lb, lc], "lru frame 4 (B+C)")?;
    assert_eq!(gpu.upload_stats().surface_uploads, 3);

    // Frame 5: drawing all three (192 KiB > 128 KiB) in one frame falls back to frame_data
    // for the third surface without evicting current-frame residents.
    assert_gpu_matches_cpu(&mut gpu, 0xff000000, &[lb, lc, la], "lru frame 5 (B+C+A)")?;
    let s5 = gpu.upload_stats();
    assert_eq!(s5.surface_uploads, 3);
    assert_eq!(s5.ephemeral_uploads, 1);
    assert_eq!(s5.resident_surfaces, 2);
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_surface_pool_grows_preserving_resident_surfaces() -> Result<()> {
    let mut gpu = Vulkan::new()?;
    let stride = FRAME_WIDTH as usize * 4;
    let px1 = fill_bgra(FRAME_WIDTH as usize, FRAME_HEIGHT as usize, stride, 23);
    let mut px2 = fill_bgra(FRAME_WIDTH as usize, FRAME_HEIGHT as usize, stride, 89);
    let px3 = fill_bgra(FRAME_WIDTH as usize, FRAME_HEIGHT as usize, stride, 151);
    let id1 = SurfaceId::next();
    let id2 = SurfaceId::next();
    let id3 = SurfaceId::next();
    fn full_surf(pixels: &[u8], id: SurfaceId, revision: u64) -> Surface<'_> {
        Surface::Bgra {
            pixels,
            width: FRAME_WIDTH,
            height: FRAME_HEIGHT,
            stride: FRAME_WIDTH as usize * 4,
            key: Some(SurfaceKey { id, revision }),
        }
    }

    // Frame 1: two 800x600 surfaces (3.84 MB) fit within the initial 4 MiB pool.
    let l1 = layer(full_surf(&px1, id1, 1), rect(0, 0, 400, 600));
    let l2_v1 = layer(full_surf(&px2, id2, 1), rect(400, 0, 400, 600));
    assert_gpu_matches_cpu(&mut gpu, 0xff000000, &[l1, l2_v1], "grow frame 1")?;
    let s1 = gpu.upload_stats();
    assert_eq!(s1.surface_uploads, 2);
    assert_eq!(s1.surface_evictions, 0);
    assert_eq!(s1.resident_surfaces, 2);

    // Frame 2: keep S1 untouched, bump S2's revision in place, and add S3 (5.76 MB > 4 MiB).
    // This triggers GPU-side pool growth (copying S1 from the old pool) plus staged writes
    // for S2's revision update and S3's initial upload in the same submission.
    for byte in px2.iter_mut().step_by(17) {
        *byte ^= 0x5a;
    }
    let l2_v2 = layer(full_surf(&px2, id2, 2), rect(266, 0, 267, 600));
    let l3 = layer(full_surf(&px3, id3, 1), rect(533, 0, 267, 600));
    assert_gpu_matches_cpu(
        &mut gpu,
        0xff000000,
        &[
            layer(full_surf(&px1, id1, 1), rect(0, 0, 266, 600)),
            l2_v2,
            l3,
        ],
        "grow frame 2",
    )?;
    let s2 = gpu.upload_stats();
    assert_eq!(s2.surface_uploads, 4);
    assert_eq!(s2.surface_evictions, 0);
    assert_eq!(s2.resident_surfaces, 3);
    assert_eq!(s2.resident_bytes, 3 * FRAME_BYTES as u64);

    // Frame 3: all three stay resident in the grown pool with zero uploads.
    assert_gpu_matches_cpu(
        &mut gpu,
        0xff000000,
        &[
            layer(full_surf(&px1, id1, 1), rect(0, 0, 266, 600)),
            l2_v2,
            l3,
        ],
        "grow frame 3",
    )?;
    assert_eq!(gpu.upload_stats().surface_uploads, 4);
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_ordered_mask_800x600_matches_cpu_for_add_and_subtract() -> Result<()> {
    let mut gpu = Vulkan::new()?;
    let w = FRAME_WIDTH as usize;
    let h = FRAME_HEIGHT as usize;

    // Build a full 800x600 background, a varied source with small & large channel values
    // (to exercise both unsaturated multi-row carry chains and 255-clamped delta chains),
    // and a rich 800x600 mask covering:
    // - row 0..3: partial mask resets setting high non-zero carry (vital for Subtract!)
    // - rows 4..20: pure white runs spanning many rows (unsaturated + saturating deltas)
    // - rows 21..25: all-black rows preserving carry and earlier frame pixels
    // - rows 26..40: mixed white pairs, black pairs, partial-mask resets, white runs
    // - rows 41..599: patterned combinations across the entire 800x600 frame.
    let mut bg = vec![0u8; FRAME_BYTES];
    let mut src = vec![0u8; FRAME_BYTES];
    let mut mask = vec![0u8; FRAME_BYTES];

    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            bg[i] = (140 + ((x * 5 + y * 3) % 110)) as u8;
            bg[i + 1] = (130 + ((x * 7 + y * 11) % 120)) as u8;
            bg[i + 2] = (120 + ((x * 13 + y * 17) % 130)) as u8;
            bg[i + 3] = (160 + ((x + y) % 95)) as u8;

            // Keep values small in rows 4..12 so multi-row white runs don't saturate immediately,
            // and larger in rows 13..20 so deltas saturate to 255 across rows.
            let (sb, sg, sr, sa) = if (4..12).contains(&y) {
                (
                    ((x + y) % 3) as u8,
                    ((x * 2 + y) % 2) as u8,
                    (usize::from((x + y * 3) % 7 == 0)) as u8,
                    ((x + y) % 2) as u8,
                )
            } else {
                (
                    ((x * 19 + y * 29 + 5) & 0xff) as u8,
                    ((x * 31 + y * 13 + 11) & 0xff) as u8,
                    ((x * 43 + y * 7 + 17) & 0xff) as u8,
                    ((x * 11 + y * 23 + 3) & 0xff) as u8,
                )
            };
            src[i] = sb;
            src[i + 1] = sg;
            src[i + 2] = sr;
            src[i + 3] = sa;

            let mask_word: u32 = if y < 4 {
                // Partial masks with varying RGB & alpha (some zero-alpha -> sampleMask returns 0).
                if (x / 2) % 5 == 0 {
                    0x00ff_ffff
                } else {
                    0xc080_4020 ^ (((x * 17 + y * 31) as u32) & 0x3f7f_7f7f)
                }
            } else if (4..21).contains(&y) {
                // Continuous multi-row pure-white pairs (including non-255 alpha in white masks).
                if y == 10 {
                    0x80ff_ffff
                } else {
                    0xffff_ffff
                }
            } else if (21..26).contains(&y) {
                // All-black rows: skip writes and preserve carry across 5 full rows.
                0xff00_0000
            } else {
                // Mix of white pairs, black pairs, and partial masks per pair.
                match ((x / 2) + y * 3) % 7 {
                    0..=2 => 0xffff_ffff,
                    3 => 0xff00_0000,
                    4 => 0x0012_3456, // alpha == 0 -> sampleMask == 0
                    5 => {
                        // One pixel white, partner partial -> partial pair.
                        if x & 1 == 0 {
                            0xffff_ffff
                        } else {
                            0xff80_40c0
                        }
                    }
                    _ => 0x9040_c020 ^ (((x * 7 + y * 13) as u32) & 0x4f3f_3f3f),
                }
            };
            mask[i..i + 4].copy_from_slice(&mask_word.to_le_bytes());
        }
    }

    let bg_id = SurfaceId::next();
    let src_id = SurfaceId::next();
    let mask_id = SurfaceId::next();
    let bg_surface = Surface::Bgra {
        pixels: &bg,
        width: FRAME_WIDTH,
        height: FRAME_HEIGHT,
        stride: FRAME_WIDTH as usize * 4,
        key: Some(SurfaceKey {
            id: bg_id,
            revision: 1,
        }),
    };
    let src_surface = Surface::Bgra {
        pixels: &src,
        width: FRAME_WIDTH,
        height: FRAME_HEIGHT,
        stride: FRAME_WIDTH as usize * 4,
        key: Some(SurfaceKey {
            id: src_id,
            revision: 1,
        }),
    };
    let mask_surface = Surface::Bgra {
        pixels: &mask,
        width: FRAME_WIDTH,
        height: FRAME_HEIGHT,
        stride: FRAME_WIDTH as usize * 4,
        key: Some(SurfaceKey {
            id: mask_id,
            revision: 1,
        }),
    };

    for (mode, mode_name) in [(BlendMode::Add, "Add"), (BlendMode::Subtract, "Subtract")] {
        // 1. Full 800x600 orderedMask with pre-pass background and post-pass overlay.
        let mut ordered_full = layer(src_surface, rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT));
        ordered_full.mode = mode;
        ordered_full.mask = Some(Mask {
            surface: mask_surface,
            destination: rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
        });
        let mut post_overlay = layer(Surface::Solid(0x8033_5577), rect(50, 40, 211, 137));
        post_overlay.opacity = 96;
        assert_gpu_matches_cpu(
            &mut gpu,
            0xff22_3344,
            &[
                layer(bg_surface, rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT)),
                ordered_full,
                post_overlay,
            ],
            &format!("800x600 orderedMask {mode_name} with pre/post layers"),
        )?;

        // 2. Odd-width (799px) clipped orderedMask starting at odd x=1, exercising right-edge
        //    odd tails resetting lane 0 to blended and lane 1 to 0 across all 600 rows,
        //    followed immediately by a second consecutive orderedMask draw (no regular pass between).
        let mut ordered_odd = ordered_full;
        ordered_odd.clip = Some(rect(1, 0, FRAME_WIDTH - 1, FRAME_HEIGHT));
        let mut ordered_second = layer(Surface::Solid(0x0305_0709), rect(3, 5, 795, 590));
        ordered_second.mode = if mode == BlendMode::Add {
            BlendMode::Subtract
        } else {
            BlendMode::Add
        };
        ordered_second.mask = Some(Mask {
            surface: mask_surface,
            destination: rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
        });
        assert_gpu_matches_cpu(
            &mut gpu,
            0xff88_7766,
            &[
                layer(bg_surface, rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT)),
                ordered_odd,
                ordered_second,
            ],
            &format!("odd-width 799x600 + consecutive orderedMask {mode_name}"),
        )?;

        // 3. orderedMask as the very first layer (empty clear pass before orderedMask).
        assert_gpu_matches_cpu(
            &mut gpu,
            0xffe0_c0a0,
            &[ordered_full],
            &format!("first-layer 800x600 orderedMask {mode_name}"),
        )?;
    }

    Ok(())
}

fn make_labeled_cube_faces(size: usize) -> [Vec<u8>; 6] {
    let base_colors: [(u8, u8, u8); 6] = [
        (220, 40, 40),  // 0: Front (red)
        (40, 200, 40),  // 1: Back (green)
        (40, 80, 220),  // 2: Right (blue)
        (220, 200, 40), // 3: Left (yellow)
        (210, 40, 210), // 4: Top (magenta)
        (40, 210, 210), // 5: Bottom (cyan)
    ];
    base_colors.map(|(r0, g0, b0)| {
        let mut pixels = vec![0u8; size * size * 4];
        for y in 0..size {
            for x in 0..size {
                let (r, g, b) = if x < 4 || x >= size - 4 || y < 4 || y >= size - 4 {
                    (120, 120, 120)
                } else if (12..36).contains(&x) && (12..36).contains(&y) {
                    (255, 255, 255)
                } else if (size - 36..size - 12).contains(&x) && (12..36).contains(&y) {
                    (16, 16, 16)
                } else if (12..64).contains(&x) && (size - 32..size - 12).contains(&y) {
                    (255, 140, 0)
                } else if (x as isize - (size / 2) as isize).abs() < 2
                    || (y as isize - (size / 2) as isize).abs() < 2
                {
                    (
                        r0.saturating_add(40),
                        g0.saturating_add(40),
                        b0.saturating_add(40),
                    )
                } else {
                    (r0, g0, b0)
                };
                let off = (y * size + x) * 4;
                pixels[off..off + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
        pixels
    })
}

fn cube_spec<'a>(
    faces: &'a [Vec<u8>; 6],
    keys: [SurfaceKey; 6],
    size: u32,
    pos: [i32; 3],
    rot_deg: [f64; 3],
    fov_deg: u32,
) -> chaos_interpreter::render::CubeSpec<'a> {
    use chaos_interpreter::render::{CubeFace, CubeSpec};
    let stride = size as usize * 4;
    CubeSpec {
        faces: std::array::from_fn(|i| CubeFace {
            pixels: &faces[i],
            size,
            stride,
            key: Some(keys[i]),
        }),
        pos,
        rot_deg,
        scale: [1000, 1000, 1000],
        fov_deg,
    }
}

#[test]
fn cpu_cube_renders_all_six_faces_watertight_with_expected_orientations() -> Result<()> {
    use chaos_interpreter::render::render_cube_cpu;

    let size = 128usize;
    let faces = make_labeled_cube_faces(size);
    let keys = std::array::from_fn(|_| SurfaceKey {
        id: SurfaceId::next(),
        revision: 1,
    });
    let mut frame = vec![0u8; FRAME_BYTES];

    // Check every principal face orientation reaches screen center (400, 300) and leaves
    // zero transparent/clear cracks anywhere across all 800x600 pixels.
    // Note center crosshair adds +40 to base RGB.
    let cases = [
        ([0.0, 0.0, 0.0], (255, 80, 80), "front"),
        ([0.0, 180.0, 0.0], (80, 240, 80), "back"),
        ([0.0, -90.0, 0.0], (80, 120, 255), "right"),
        ([0.0, 90.0, 0.0], (255, 240, 80), "left"),
        ([90.0, 0.0, 0.0], (250, 80, 250), "top"),
        ([-90.0, 0.0, 0.0], (80, 250, 250), "bottom"),
    ];
    for (rot, (er, eg, eb), name) in cases {
        let spec = cube_spec(&faces, keys, size as u32, [0, 0, 0], rot, 60);
        render_cube_cpu(&spec, &mut frame);
        let center = pixel(&frame, 400, 300).to_le_bytes();
        assert!(
            center[2].abs_diff(er) <= 2
                && center[1].abs_diff(eg) <= 2
                && center[0].abs_diff(eb) <= 2,
            "cube {name} center RGB {:?} != expected ({er},{eg},{eb})",
            (center[2], center[1], center[0])
        );
        // Every pixel inside the closed cube must be opaque and non-black.
        let black_pixels = frame
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] == 0 && p[1] == 0 && p[2] == 0)
            .count();
        assert_eq!(
            black_pixels, 0,
            "cube {name} had {black_pixels} crack pixels"
        );
    }

    // Also verify FOV 90 (shows 3 walls at once: yellow left, red front, blue right) is watertight.
    let spec_fov90 = cube_spec(&faces, keys, size as u32, [0, 0, 0], [0.0, 0.0, 0.0], 90);
    render_cube_cpu(&spec_fov90, &mut frame);
    let left_wall = pixel(&frame, 40, 300).to_le_bytes();
    let mid_wall = pixel(&frame, 400, 300).to_le_bytes();
    let right_wall = pixel(&frame, 760, 300).to_le_bytes();
    assert!(
        left_wall[2] > 200 && left_wall[1] > 180 && left_wall[0] < 90,
        "expected yellow left wall"
    );
    assert!(
        mid_wall[2] > 200 && mid_wall[1] < 100 && mid_wall[0] < 100,
        "expected red front wall"
    );
    assert!(
        right_wall[0] > 200 && right_wall[2] < 100,
        "expected blue right wall"
    );
    assert_eq!(
        frame
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] == 0 && p[1] == 0 && p[2] == 0)
            .count(),
        0,
        "FOV 90 cube must have zero seam cracks"
    );
    Ok(())
}

#[test]
fn cpu_quad_spans_lens_map_and_bilinear_smoothing_edge_cases() -> Result<()> {
    use chaos_interpreter::render::{
        apply_wave_offsets, build_quad_spans, build_triangle_spans, CameraParams, LensMap,
        QuadCornersMode, QuadTransform, SpanSource,
    };

    // 1. Default quad (`0x470A40`) vs explicit `SetVertex` (`0x470B20`) height & 2x zoom spans.
    let default_2x = build_quad_spans(&QuadTransform {
        width: 64,
        height: 64,
        pivot: (32, 32),
        corners_mode: QuadCornersMode::Default,
        pos: (50, 50),
        z_offset: 0,
        scale: [2000, 2000],
        rot_deg: [0.0, 0.0, 0.0],
        uv_rect: (0, 0, 63, 63),
        camera: None,
    });
    assert_eq!(default_2x.min_y, 18);
    assert_eq!(default_2x.rows.len(), 127); // 18..=144 inclusive via bottom horizontal edge!
    assert_eq!(
        (default_2x.rows[0].x_left, default_2x.rows[0].x_right),
        (18, 146)
    );
    assert_eq!(default_2x.rows[0].du_dx, 32_256); // (63 << 16) / 128

    let custom_piv = build_quad_spans(&QuadTransform {
        width: 64,
        height: 64,
        pivot: (0, 0),
        corners_mode: QuadCornersMode::Vertex,
        pos: (140, 300),
        z_offset: 0,
        scale: [1000, 1000],
        rot_deg: [0.0, 0.0, 45.0],
        uv_rect: (0, 0, 63, 63),
        camera: None,
    });
    // At Z=45°, the apex at (140, 300) has zero width (`x_left == x_right`), so the first
    // non-empty span starts at y = 301 (verified bit-exact against Wine x86).
    assert_eq!(custom_piv.min_y, 301);
    assert!(!custom_piv.rows.is_empty());

    // 2. Camera perspective & wave offsets & triangle shard spans.
    let mut cam_spans = build_quad_spans(&QuadTransform {
        width: 64,
        height: 64,
        pivot: (32, 32),
        corners_mode: QuadCornersMode::Default,
        pos: (368, 268),
        z_offset: 200,
        scale: [1000, 1000],
        rot_deg: [15.0, 25.0, 10.0],
        uv_rect: (0, 0, 63, 63),
        camera: Some(CameraParams {
            x: 10,
            y: -5,
            z: 1000,
            rot_deg: [5.0, -5.0, 0.0],
        }),
    });
    assert!(!cam_spans.rows.is_empty());
    let orig_left = cam_spans.rows[0].x_left;
    let first_v = (cam_spans.rows[0].v0 >> 16).clamp(0, 63) as usize;
    let mut wave = [0i16; 64];
    wave[first_v] = 12;
    apply_wave_offsets(&mut cam_spans, &wave);
    assert_eq!(cam_spans.rows[0].x_left, orig_left + 12);

    let tri = build_triangle_spans(
        [[0.0, 0.0], [40.0, 0.0], [20.0, -40.0]],
        [[0, 0], [39, 0], [20, 39]],
        (0, 0),
        (100, 100),
        [1000, 1000],
        [0.0, 0.0, 20.0],
        None,
        40,
    );
    assert!(!tri.rows.is_empty());

    // 3. LensMap pass-through outside radius and non-zero warp inside circle.
    let lens = LensMap::build(200, 1.0, 1.0);
    assert!(lens.sample_entry(0, 0).is_none());
    assert!(lens.sample_entry(199, 199).is_none());
    let inner = lens.sample_entry(85, 85).expect("inside lens circle");
    assert!(inner.0 != 0 || inner.1 != 0);

    // 4. Bilinear smoothing `+4` alpha bump & `0xFF00FF00` fast copy (paired) vs odd tail.
    let mut pat = vec![0u8; 4 * 4 * 4];
    for y in 0..4usize {
        for x in 0..4usize {
            let off = (y * 4 + x) * 4;
            pat[off..off + 4].copy_from_slice(&[18, 0, 18, 255]);
        }
    }
    let src = SpanSource::Bgra {
        pixels: &pat,
        width: 4,
        height: 4,
        stride: 16,
        key: None,
    };
    let spans = build_quad_spans(&QuadTransform {
        width: 4,
        height: 4,
        pivot: (0, 0),
        corners_mode: QuadCornersMode::Vertex,
        pos: (10, 10),
        z_offset: 0,
        scale: [2000, 2000],
        rot_deg: [0.0, 0.0, 0.0],
        uv_rect: (0, 0, 3, 3),
        camera: None,
    });
    let mut l = layer(
        Surface::Spans {
            source: src,
            spans: &spans.rows,
            min_y: spans.min_y,
        },
        rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
    );
    l.has_alpha = true;
    l.smoothing = true;
    let mut frame = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff102030, &[l], &mut frame)?;
    // `((18 * 255) >> 8) = 17`, `((17 * 255) >> 8) = 16`; paired pixels hit `bumped_a == 255`
    // fast-copy and preserve B == R == 16 with zero bleed from the asymmetric `#102030` backdrop.
    let p = pixel(&frame, 10, 10).to_le_bytes();
    assert_eq!((p[0], p[1], p[2]), (16, 0, 16));
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_and_cpu_render_3d_cubes_with_all_orientations_fov_movecube_and_effects() -> Result<()> {
    let mut gpu = Vulkan::new()?;
    assert!(
        gpu.has_graphics_cube_pass(),
        "expected Vulkan 1.1 graphics cube pass to be active on graphics+compute device"
    );

    let size = 128usize;
    let faces = make_labeled_cube_faces(size);
    let keys = std::array::from_fn(|_| SurfaceKey {
        id: SurfaceId::next(),
        revision: 1,
    });
    let mask_px = fill_bgra(
        FRAME_WIDTH as usize,
        FRAME_HEIGHT as usize,
        FRAME_WIDTH as usize * 4,
        55,
    );
    let mask_surf = Surface::Bgra {
        pixels: &mask_px,
        width: FRAME_WIDTH,
        height: FRAME_HEIGHT,
        stride: FRAME_WIDTH as usize * 4,
        key: Some(SurfaceKey {
            id: SurfaceId::next(),
            revision: 1,
        }),
    };

    let cases: [([i32; 3], [f64; 3], u32, &str); 7] = [
        ([0, 0, 0], [0.0, 0.0, 0.0], 60, "default FOV60"),
        ([0, 0, 0], [0.0, 90.0, 0.0], 60, "RotY=+90"),
        ([0, 0, 0], [0.0, -60.0, 0.0], 60, "RotY=-60"),
        ([0, 0, 0], [45.0, 0.0, 0.0], 60, "RotX=+45"),
        ([0, 0, 0], [20.0, 35.0, 30.0], 60, "Rot(20,35,30)"),
        ([0, 0, 0], [0.0, 0.0, 0.0], 90, "FOV90"),
        ([150, -80, 100], [0.0, 0.0, 0.0], 45, "FOV45+MoveCube"),
    ];
    let mut cpu_buf = vec![0u8; FRAME_BYTES];

    for (pos, rot, fov, label) in cases {
        let spec = cube_spec(&faces, keys, size as u32, pos, rot, fov);
        let cube_layer = layer(Surface::Cube(spec), rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT));
        compose_cpu(0xff102030, &[cube_layer], &mut cpu_buf)?;
        let gpu_buf = gpu.compose(0xff102030, &[cube_layer])?;
        let max_diff = cpu_buf
            .iter()
            .zip(gpu_buf)
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap_or(0);
        assert!(
            max_diff <= 1,
            "cube {label}: CPU vs Vulkan graphics max diff = {max_diff} (expected <= 1)"
        );
    }

    // Also verify cube composited with partial opacity, Mask, Transition, and window clip!
    let spec = cube_spec(&faces, keys, size as u32, [0, 0, 0], [20.0, 35.0, 30.0], 60);
    let mut faded = layer(Surface::Cube(spec), rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT));
    faded.opacity = 160;
    faded.clip = Some(rect(80, 60, 640, 480));
    faded.mask = Some(Mask {
        surface: mask_surf,
        destination: rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
    });
    faded.transition = Some(Transition::new(mask_surf, 0, 255, 128, 60, true));
    let bg = layer(
        Surface::Solid(0xff334455),
        rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
    );
    compose_cpu(0xff000000, &[bg, faded], &mut cpu_buf)?;
    let gpu_buf = gpu.compose(0xff000000, &[bg, faded])?;
    let max_diff = cpu_buf
        .iter()
        .zip(gpu_buf)
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff <= 1,
        "masked/faded/clipped cube: CPU vs Vulkan max diff = {max_diff} (expected <= 1)"
    );
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_matches_cpu_for_smoothing_subrect_spans_rotate_camera_wave_split_and_lens() -> Result<()>
{
    use chaos_interpreter::render::{
        apply_wave_offsets, build_quad_spans, build_triangle_spans, CameraParams, LensMap,
        QuadCornersMode, QuadTransform, SpanSource,
    };

    let mut gpu = Vulkan::new()?;
    let w = 64usize;
    let h = 64usize;
    let pat = fill_bgra(w, h, w * 4, 29);
    let mut alpha_pat = pat.clone();
    for y in 0..h {
        for x in 0..w {
            let off = (y * w + x) * 4 + 3;
            alpha_pat[off] = if x < 8 || y < 8 || x >= w - 8 || y >= h - 8 {
                0
            } else if x < 24 {
                96
            } else if x < 44 {
                180
            } else {
                255
            };
        }
    }
    let pat_key = SurfaceKey {
        id: SurfaceId::next(),
        revision: 1,
    };
    let alpha_key = SurfaceKey {
        id: SurfaceId::next(),
        revision: 1,
    };
    let pat_surf = Surface::Bgra {
        pixels: &pat,
        width: w as u32,
        height: h as u32,
        stride: w * 4,
        key: Some(pat_key),
    };
    let sub_surf = Surface::SubRect {
        pixels: &alpha_pat,
        width: w as u32,
        height: h as u32,
        stride: w * 4,
        src_x: 10,
        src_y: 8,
        src_width: 44,
        src_height: 48,
        key: Some(alpha_key),
    };
    let pat_span_src = SpanSource::Bgra {
        pixels: &pat,
        width: w as u32,
        height: h as u32,
        stride: w * 4,
        key: Some(pat_key),
    };
    let alpha_span_src = SpanSource::Bgra {
        pixels: &alpha_pat,
        width: w as u32,
        height: h as u32,
        stride: w * 4,
        key: Some(alpha_key),
    };

    // 1. Bilinear smoothing on Bgra + SubRect + Add/Sub bypass + 1:1 bypass + odd width.
    let mut sm_bgra = layer(pat_surf, rect(20, 20, 129, 127));
    sm_bgra.smoothing = true;
    let mut sm_sub = layer(sub_surf, rect(180, 20, 99, 97));
    sm_sub.smoothing = true;
    sm_sub.has_alpha = true;
    let mut sm_sub_50 = sm_sub;
    sm_sub_50.destination.x = 320;
    sm_sub_50.opacity = 128;
    let mut sm_add_bypass = layer(pat_surf, rect(460, 20, 128, 128));
    sm_add_bypass.smoothing = true;
    sm_add_bypass.mode = BlendMode::Add;
    let mut sm_1to1 = layer(pat_surf, rect(620, 20, 64, 64));
    sm_1to1.smoothing = true;
    assert_gpu_matches_cpu(
        &mut gpu,
        0xff102030,
        &[sm_bgra, sm_sub, sm_sub_50, sm_add_bypass, sm_1to1],
        "rect bilinear smoothing + SubRect + Add bypass",
    )?;

    // 2. 3-axis Rotate spans (Z/X/Y/flip/SetVertex) + Camera + Wave + Split + Spans smoothing.
    let rot_z = build_quad_spans(&QuadTransform {
        width: 64,
        height: 64,
        pivot: (32, 32),
        corners_mode: QuadCornersMode::Default,
        pos: (80, 200),
        z_offset: 0,
        scale: [1500, 1500],
        rot_deg: [20.0, 35.0, 40.0],
        uv_rect: (0, 0, 63, 63),
        camera: None,
    });
    let mut rot_cam_wave = build_quad_spans(&QuadTransform {
        width: 64,
        height: 64,
        pivot: (0, 0),
        corners_mode: QuadCornersMode::Vertex,
        pos: (280, 200),
        z_offset: 120,
        scale: [1200, 1200],
        rot_deg: [15.0, -30.0, 25.0],
        uv_rect: (0, 0, 63, 63),
        camera: Some(CameraParams {
            x: 10,
            y: -15,
            z: 1000,
            rot_deg: [5.0, 10.0, 0.0],
        }),
    });
    let mut wave_offsets = [0i16; 64];
    for (y, slot) in wave_offsets.iter_mut().enumerate() {
        *slot = (((y as f64) * 0.2).sin() * 14.0) as i16;
    }
    apply_wave_offsets(&mut rot_cam_wave, &wave_offsets);
    let tri_split = build_triangle_spans(
        [[-20.0, 20.0], [30.0, 15.0], [5.0, -25.0]],
        [[0, 0], [63, 0], [32, 63]],
        (0, 0),
        (520, 280),
        [1000, 1000],
        [30.0, 45.0, 60.0],
        None,
        64,
    );
    let mut l_rot_z = layer(
        Surface::Spans {
            source: alpha_span_src,
            spans: &rot_z.rows,
            min_y: rot_z.min_y,
        },
        rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
    );
    l_rot_z.has_alpha = true;
    l_rot_z.smoothing = true;
    let mut l_wave = layer(
        Surface::Spans {
            source: pat_span_src,
            spans: &rot_cam_wave.rows,
            min_y: rot_cam_wave.min_y,
        },
        rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
    );
    l_wave.opacity = 200;
    let l_tri = layer(
        Surface::Spans {
            source: pat_span_src,
            spans: &tri_split.rows,
            min_y: tri_split.min_y,
        },
        rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
    );
    assert_gpu_matches_cpu(
        &mut gpu,
        0xff182838,
        &[l_rot_z, l_wave, l_tri],
        "3-axis Rotate + Camera + Wave + Split + Spans smoothing",
    )?;

    // 3. Spherical Lens effect over multi-layer scene + overlay drawn on top of Lens,
    //    plus shipped negative-origin `(-200, -300, 1200, 1200)` and zoomed `1.5x` Lens parity.
    let lens = LensMap::build(180, 1.2, 1.0);
    let bg_pat = layer(pat_surf, rect(150, 120, 500, 360));
    let lens_layer = layer(
        Surface::Lens {
            map: &lens,
            origin: (310, 210),
        },
        rect(310, 210, 180, 180),
    );
    let top_overlay = layer(Surface::Solid(0x80ff4020), rect(350, 250, 100, 100));
    let mut top_alpha = top_overlay;
    top_alpha.has_alpha = true;
    assert_gpu_matches_cpu(
        &mut gpu,
        0xff102030,
        &[bg_pat, lens_layer, top_alpha],
        "Lens effect + overlay",
    )?;

    let zoomed_lens = layer(
        Surface::Lens {
            map: &lens,
            origin: (310, 210),
        },
        rect(265, 165, 270, 269),
    );
    assert_gpu_matches_cpu(
        &mut gpu,
        0xff102030,
        &[bg_pat, zoomed_lens],
        "Zoomed Lens GPU == CPU parity",
    )?;

    let neg_lens_map = LensMap::build(1200, 1.0, 1.0);
    let neg_lens_layer = layer(
        Surface::Lens {
            map: &neg_lens_map,
            origin: (-200, -300),
        },
        rect(-200, -300, 1200, 1200),
    );
    assert_gpu_matches_cpu(
        &mut gpu,
        0xff102030,
        &[bg_pat, neg_lens_layer],
        "Shipped negative-origin Lens GPU == CPU parity",
    )?;

    // Confirm lens actually warped pixels inside the circle compared to without lens.
    let mut without_lens = vec![0u8; FRAME_BYTES];
    let mut with_lens = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff102030, &[bg_pat], &mut without_lens)?;
    compose_cpu(0xff102030, &[bg_pat, lens_layer], &mut with_lens)?;
    assert_ne!(
        pixel(&without_lens, 360, 260),
        pixel(&with_lens, 360, 260),
        "lens interior must warp background"
    );
    assert_eq!(
        pixel(&without_lens, 310, 210),
        pixel(&with_lens, 310, 210),
        "lens corner outside radius must pass through unchanged"
    );
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_cube_pass_eviction_stress_and_compute_only_fallback() -> Result<()> {
    use chaos_interpreter::render::{CubeFace, CubeSpec};

    let mut gpu = Vulkan::new()?;
    let size = 32u32;
    let stride = (size * 4) as usize;
    let make_face = |seed: u8| -> Vec<u8> {
        let mut buf = vec![0u8; (size * size * 4) as usize];
        for y in 0..size {
            for x in 0..size {
                let off = ((y * size + x) * 4) as usize;
                buf[off] = seed.wrapping_add((x * 7) as u8);
                buf[off + 1] = seed.wrapping_add((y * 7) as u8);
                buf[off + 2] = seed.wrapping_mul(3).wrapping_add(((x ^ y) * 5) as u8);
                buf[off + 3] = 255;
            }
        }
        buf
    };

    // 1. Eviction stress: 5 consecutive frames with 6 brand-new cached face keys each (30 > 18)
    //    plus an ephemeral cube in the same frame must never hit VK_ERROR_OUT_OF_POOL_MEMORY.
    let eph_faces_data: [Vec<u8>; 6] = std::array::from_fn(|i| make_face(200 + i as u8));
    for round in 0..5u8 {
        let cached_data: [Vec<u8>; 6] =
            std::array::from_fn(|i| make_face(round.wrapping_mul(20) + i as u8));
        let cached_keys: [SurfaceKey; 6] = std::array::from_fn(|_| SurfaceKey {
            id: SurfaceId::next(),
            revision: 1,
        });
        let cached_spec = CubeSpec {
            faces: std::array::from_fn(|i| CubeFace {
                pixels: &cached_data[i],
                size,
                stride,
                key: Some(cached_keys[i]),
            }),
            pos: [0, 0, 0],
            rot_deg: [10.0 * f64::from(round), 25.0 * f64::from(round), 0.0],
            scale: [1000, 1000, 1000],
            fov_deg: 60,
        };
        let eph_spec = CubeSpec {
            faces: std::array::from_fn(|i| CubeFace {
                pixels: &eph_faces_data[i],
                size,
                stride,
                key: None,
            }),
            pos: [0, 0, 0],
            rot_deg: [0.0, 45.0, 0.0],
            scale: [1000, 1000, 1000],
            fov_deg: 60,
        };
        let mut l1 = layer(
            Surface::Cube(cached_spec),
            rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
        );
        l1.opacity = 255;
        let mut l2 = layer(
            Surface::Cube(eph_spec),
            rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
        );
        l2.opacity = 128;
        let out = gpu.compose(0xff000000, &[l1, l2])?;
        assert_eq!(out.len(), FRAME_BYTES);
    }

    // 2. Compute-only fallback (`cube_pass == None`): Vulkan must fall back to `render_cube_cpu`
    //    and match `compose_cpu` bit-for-bit!
    gpu.disable_cube_pass();
    assert!(!gpu.has_graphics_cube_pass());
    let fallback_spec = CubeSpec {
        faces: std::array::from_fn(|i| CubeFace {
            pixels: &eph_faces_data[i],
            size,
            stride,
            key: None,
        }),
        pos: [40, -25, 120],
        rot_deg: [15.0, 35.0, -10.0],
        scale: [1000, 1000, 1000],
        fov_deg: 70,
    };
    let cube_layer = layer(
        Surface::Cube(fallback_spec),
        rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
    );
    assert_gpu_matches_cpu(
        &mut gpu,
        0xff000000,
        &[cube_layer],
        "Vulkan compute-only cube CPU fallback",
    )?;
    Ok(())
}

#[test]
fn offscreen_and_clipped_spans_do_not_wrap_or_panic() -> Result<()> {
    use chaos_interpreter::render::{ScanSpan, SpanSource};

    let bgra = vec![
        // 4x2 solid opaque red pixels (BGRA: 0, 0, 255, 255 -> 0xffff0000)
        0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
        255, 0, 0, 255, 255, 0, 0, 255, 255,
    ];
    let make_span = |x_left: i16, x_right: i16| ScanSpan {
        x_left,
        x_right,
        u0: 0,
        v0: 0,
        du_dx: 0,
        dv_dx: 0,
    };
    let spans = vec![
        // Row 0: completely offscreen-left (previously cast negative x_right to u32 -> OOB panic!)
        make_span(-20, -5),
        // Row 1: straddling left screen edge x=0 (must draw x in 0..4)
        make_span(-6, 4),
        // Row 2: completely offscreen-right
        make_span(810, 830),
        // Row 3: straddling right screen edge x=800 (must draw x in 796..800)
        make_span(796, 812),
        // Row 4: positive span completely left of clip rect x=10..20 (sl=10 >= sr=5)
        make_span(1, 5),
    ];
    let mut sp_layer = layer(
        Surface::Spans {
            source: SpanSource::Bgra {
                pixels: &bgra,
                width: 4,
                height: 2,
                stride: 16,
                key: None,
            },
            spans: &spans,
            min_y: 0,
        },
        rect(0, 0, FRAME_WIDTH, 5),
    );
    sp_layer.opacity = 255;

    let mut frame = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff102030, &[sp_layer], &mut frame)?;
    // Row 0: untouched clear color
    assert_eq!(pixel(&frame, 0, 0), 0xff102030);
    // Row 1: clipped to [0, 4) -> red on 0..4, clear on 4
    assert_eq!(pixel(&frame, 0, 1), 0xffff0000);
    assert_eq!(pixel(&frame, 3, 1), 0xffff0000);
    assert_eq!(pixel(&frame, 4, 1), 0xff102030);
    // Row 2: untouched clear color
    assert_eq!(pixel(&frame, 799, 2), 0xff102030);
    // Row 3: clipped to [796, 800) -> clear on 795, red on 796..800
    assert_eq!(pixel(&frame, 795, 3), 0xff102030);
    assert_eq!(pixel(&frame, 796, 3), 0xffff0000);
    assert_eq!(pixel(&frame, 799, 3), 0xffff0000);

    // Also test non-zero clip.left where span.x_right < clip.left (Row 4).
    let mut clipped = sp_layer;
    clipped.clip = Some(rect(10, 0, 20, 5));
    compose_cpu(0xff102030, &[clipped], &mut frame)?;
    assert_eq!(pixel(&frame, 2, 4), 0xff102030);
    assert_eq!(pixel(&frame, 10, 4), 0xff102030);
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan 1.1 compute device"]
fn vulkan_clear_caches_releases_surfaces_and_cube_faces() -> Result<()> {
    use chaos_interpreter::render::{CubeFace, CubeSpec};
    let mut gpu = Vulkan::new()?;
    let px = vec![0x7fu8; 256 * 256 * 4];
    let face = |id: SurfaceId| CubeFace {
        pixels: &px,
        size: 256,
        stride: 256 * 4,
        key: Some(SurfaceKey { id, revision: 1 }),
    };
    let s1 = SurfaceId::next();
    let cube_ids = [
        SurfaceId::next(),
        SurfaceId::next(),
        SurfaceId::next(),
        SurfaceId::next(),
        SurfaceId::next(),
        SurfaceId::next(),
    ];
    let layers = [
        layer(
            Surface::Bgra {
                pixels: &px,
                width: 256,
                height: 256,
                stride: 256 * 4,
                key: Some(SurfaceKey {
                    id: s1,
                    revision: 1,
                }),
            },
            rect(0, 0, 256, 256),
        ),
        layer(
            Surface::Cube(CubeSpec {
                faces: cube_ids.map(face),
                pos: [0; 3],
                rot_deg: [5.0, 15.0, 0.0],
                scale: [1000; 3],
                fov_deg: 60,
            }),
            rect(0, 0, FRAME_WIDTH, FRAME_HEIGHT),
        ),
    ];
    gpu.compose(0xff000000, &layers)?;
    assert_eq!(gpu.upload_stats().resident_surfaces, 1);
    if gpu.has_graphics_cube_pass() {
        assert_eq!(gpu.cube_cached_faces(), 6);
    }

    let cap_before = gpu.surface_pool_capacity_bytes();
    gpu.clear_caches();
    assert_eq!(gpu.upload_stats().resident_surfaces, 0);
    assert_eq!(gpu.upload_stats().resident_bytes, 0);
    assert_eq!(gpu.cube_cached_faces(), 0);

    // Next session composes fresh SurfaceIds reusing the existing pool without growing.
    let s2 = SurfaceId::next();
    let fresh = [layer(
        Surface::Bgra {
            pixels: &px,
            width: 256,
            height: 256,
            stride: 256 * 4,
            key: Some(SurfaceKey {
                id: s2,
                revision: 1,
            }),
        },
        rect(0, 0, 256, 256),
    )];
    assert_gpu_matches_cpu(&mut gpu, 0xff000000, &fresh, "post clear_caches")?;
    assert_eq!(gpu.upload_stats().resident_surfaces, 1);
    assert_eq!(gpu.surface_pool_capacity_bytes(), cap_before);
    Ok(())
}
