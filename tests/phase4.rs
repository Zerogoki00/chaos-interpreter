use anyhow::Result;
use chaos_interpreter::host::{DisplayProfile, HeadlessHost};
use chaos_interpreter::render::{compose_cpu, Surface, FRAME_BYTES, FRAME_WIDTH};
use chaos_interpreter::save::{Snapshot, SCHEMA_VERSION};
use chaos_interpreter::scene::{ShadeLevel, ToneKind};
use chaos_interpreter::script::vm::{Value, Vm};
use chaos_interpreter::script::ScriptContext;
use chaos_interpreter::vfs::Vfs;
use std::path::Path;
use tempfile::tempdir;

fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(path)?;
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    Ok(())
}

fn make_gradient_rgba(width: u32, height: u32, r_bias: u8, g_bias: u8, b_bias: u8) -> Vec<u8> {
    let mut out = vec![0u8; (width * height * 4) as usize];
    for y in 0..height {
        for x in 0..width {
            let off = ((y * width + x) * 4) as usize;
            out[off] = r_bias.wrapping_add((x * 4) as u8);
            out[off + 1] = g_bias.wrapping_add((y * 4) as u8);
            out[off + 2] = b_bias.wrapping_add(((x ^ y) * 3) as u8);
            out[off + 3] = 255;
        }
    }
    out
}

fn make_solid_rgba(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..(width * height) {
        out.extend_from_slice(&rgba);
    }
    out
}

fn run_to_end(vm: &mut Vm) -> Result<()> {
    for _ in 0..50_000 {
        match vm.step()? {
            Some(_) => {}
            None => {
                if let Some(deadline) = vm.next_deadline() {
                    vm.advance_to(deadline)?;
                } else {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn run_until_var(vm: &mut Vm, var: &[u8], expected: f64) -> Result<()> {
    for _ in 0..50_000 {
        if vm.variables.get(var) == Some(&Value::Number(expected)) {
            return Ok(());
        }
        match vm.step()? {
            Some(_) => {}
            None => {
                if let Some(deadline) = vm.next_deadline() {
                    vm.advance_to(deadline)?;
                } else {
                    break;
                }
            }
        }
    }
    anyhow::bail!(
        "timed out waiting for {} == {expected} (got {:?})",
        String::from_utf8_lossy(var),
        vm.variables.get(var)
    );
}

fn pixel(frame: &[u8], x: usize, y: usize) -> [u8; 4] {
    let off = (y * FRAME_WIDTH as usize + x) * 4;
    frame[off..off + 4].try_into().unwrap()
}

#[test]
fn max_texture_size_clamps_to_native_tiers_survives_clear_score_and_allows_override() -> Result<()>
{
    // Native `0x45221F..0x45228B`: `<=256 -> 256`, `257..=512 -> 512`, `513..=1024 -> 1024`, `>1024 -> 2048`.
    for (raw, expected) in [
        (0, 256),
        (128, 256),
        (256, 256),
        (257, 512),
        (511, 512),
        (512, 512),
        (513, 1024),
        (1023, 1024),
        (1024, 1024),
        (1025, 2048),
        (2048, 2048),
        (4096, 2048),
    ] {
        let profile = DisplayProfile {
            max_texture_size: raw,
            ..DisplayProfile::default()
        };
        assert_eq!(profile.clamped_max_texture_size(), expected, "raw={raw}");
    }
    assert_eq!(DisplayProfile::default().clamped_max_texture_size(), 2048);

    let tmp = tempdir()?;
    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            $initial = #SYSTEM_max_texture_size;\r\n\
            ClearScore(GLOBAL);\r\n\
            $after_clear = #SYSTEM_max_texture_size;\r\n\
            #SYSTEM_max_texture_size = 1024;\r\n\
            $after_override = #SYSTEM_max_texture_size;\r\n\
            $before_all = 1;\r\n\
            ClearScore(ALL);\r\n\
            $after_clear_all = #SYSTEM_max_texture_size;\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut host = HeadlessHost::default();
    host.display_profile = DisplayProfile {
        max_texture_size: 400, // native tier 257..=512 -> 512
        ..DisplayProfile::default()
    };
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(host));
    run_until_var(&mut vm, b"$before_all", 1.0)?;

    assert_eq!(vm.variables.get(b"$initial"), Some(&Value::Number(512.0)));
    assert_eq!(
        vm.variables.get(b"$after_clear"),
        Some(&Value::Number(512.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_override"),
        Some(&Value::Number(1024.0))
    );

    run_to_end(&mut vm)?;
    // ClearScore(ALL) cleared `$initial` and the override, falling back to DisplayProfile tier 512.
    assert!(vm.variables.get(b"$initial").is_none());
    assert_eq!(
        vm.variables.get(b"$after_clear_all"),
        Some(&Value::Number(512.0))
    );
    Ok(())
}

#[test]
fn equal_priority_draw_order_preserves_registration_order() -> Result<()> {
    let tmp = tempdir()?;
    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"first\", 100, 10, 10, 40, 40, #FF0000);\r\n\
            CreateColor(\"second\", 100, 20, 20, 40, 40, #00FF00);\r\n\
            CreateColor(\"third\", 100, 30, 30, 40, 40, #0000FF);\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;

    let layers = vm.scene().unwrap().layers();
    let mut frame = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &layers, &mut frame)?;
    // (15, 15) -> first (red), (25, 25) -> second (green), (35, 35) -> third (blue).
    assert_eq!(pixel(&frame, 15, 15), [0, 0, 255, 255]);
    assert_eq!(pixel(&frame, 25, 25), [0, 255, 0, 255]);
    assert_eq!(pixel(&frame, 35, 35), [255, 0, 0, 255]);
    Ok(())
}

#[test]
fn cube_fov_rotate_movecube_and_camera_transforms() -> Result<()> {
    let tmp = tempdir()?;
    let colors: [(&str, [u8; 4]); 6] = [
        ("cg/f.png", [220, 20, 20, 255]),
        ("cg/b.png", [20, 220, 20, 255]),
        ("cg/r.png", [20, 20, 220, 255]),
        ("cg/l.png", [220, 220, 20, 255]),
        ("cg/t.png", [220, 20, 220, 255]),
        ("cg/d.png", [20, 220, 220, 255]),
    ];
    for (rel, rgba) in colors {
        write_png(
            &tmp.path().join(rel),
            32,
            32,
            &make_solid_rgba(32, 32, rgba),
        )?;
    }
    write_png(
        &tmp.path().join("cg/sprite.png"),
        64,
        64,
        &make_gradient_rgba(64, 64, 40, 80, 120),
    )?;

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateCube(\"room\", 10, \"cg/f.png\", \"cg/b.png\", \"cg/r.png\", \"cg/l.png\", \"cg/t.png\", \"cg/d.png\");\r\n\
            SetFov(\"room\", 75);\r\n\
            $dy = 90;\r\n\
            Rotate(\"room\", 100, 0, @$dy, 0, AxlDxl, true);\r\n\
            $t_after_rot = MilliTime();\r\n\
            MoveCube(\"room\", 100, 100, -50, 200, null, true);\r\n\
            $t_after_move = MilliTime();\r\n\
            CreateCamera(\"cam\", 0, 0, 1000);\r\n\
            CreateTexture(\"cam/card\", 20, 368, 268, \"cg/sprite.png\");\r\n\
            MoveCamera(\"cam\", 50, 30, -20, 1200, null, true);\r\n\
            Rotate(\"cam\", 50, 10, 15, 0, null, true);\r\n\
            $done = 1;\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;

    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$t_after_rot"),
        Some(&Value::Number(100.0))
    );
    assert_eq!(
        vm.variables.get(b"$t_after_move"),
        Some(&Value::Number(200.0))
    );

    let scene = vm.scene().unwrap();
    let layers = scene.layers();
    assert!(layers.iter().any(|l| matches!(l.surface, Surface::Cube(_))));
    // Child of camera must emit projected Surface::Spans, while camera Move did NOT overwrite child's node.x/y!
    assert!(layers
        .iter()
        .any(|l| matches!(l.surface, Surface::Spans { .. })));
    let card = scene.texture(b"cam/card").unwrap();
    assert_eq!((card.x, card.y), (368, 268));

    // Render and confirm the Left (yellow) face is visible in the main view (e.g. x=650, y=300)
    // while MoveCube(+100, -50, +200) at FOV 75 brings the Back (green) wall into the left edge (50, 300).
    let mut frame = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &layers, &mut frame)?;
    let left_edge = pixel(&frame, 50, 300);
    assert!(
        left_edge[1] > 200 && left_edge[2] < 40 && left_edge[0] < 40,
        "expected green back cube wall at (50, 300), got {left_edge:?}"
    );
    let right_side = pixel(&frame, 650, 300);
    assert!(
        right_side[2] > 200 && right_side[1] > 200 && right_side[0] < 40,
        "expected yellow left cube face at (650, 300), got {right_side:?}"
    );
    Ok(())
}

#[test]
fn shake_bezier_move_parent_child_inheritance_and_relative_var_fade() -> Result<()> {
    let tmp = tempdir()?;
    write_png(
        &tmp.path().join("cg/sheet.png"),
        64,
        64,
        &make_gradient_rgba(64, 64, 10, 20, 30),
    )?;
    // Exercises:
    // - Shake (period=0 every-tick oscillation + WaitShake + return to baseline)
    // - BezierMove (multi-segment + 3-brace typo + @$var + inline wait)
    // - Parent-child Move/Fade/Zoom/Rotate inheritance (function_stand pattern)
    // - Non-inheriting CreateName / CreateChoice / CreateMask(..., false)
    // - Fade(..., @$delta) positive & missing-var no-op
    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"shaker\", 10, 100, 100, 20, 20, #FFFFFF);\r\n\
            Shake(\"shaker\", 100, 20, 10, -20, -10, 0, null, false);\r\n\
            $mid_shake = 1;\r\n\
            WaitShake(\"shaker\", null);\r\n\
            $after_shake = 1;\r\n\
            \r\n\
            CreateColor(\"bez\", 10, 0, 0, 20, 20, #00FF00);\r\n\
            $bx = 400;\r\n\
            BezierMove(\"bez\", 100, (0,0){100,200}{300,200}($bx,100), null, true);\r\n\
            $after_bez = 1;\r\n\
            \r\n\
            // 3-brace typo form matching shipped script (`(p0){c1}{c2}{c3}(p3)`)\r\n\
            BezierMove(\"bez\", 0, (400,100){450,50}{480,20}{500,50}(550,250), null, true);\r\n\
            \r\n\
            // Parent-child inheritance (stand texture + clipped child eye, function_stand pattern)\r\n\
            CreateTexture(\"stand\", 20, 100, 50, \"cg/sheet.png\");\r\n\
            CreateClipTexture(\"stand/eye\", 21, 10, 12, 0, 0, 16, 16, \"cg/sheet.png\");\r\n\
            // Relative Move on parent shifts both stand (100->200, 50->80) and child eye (110->210, 62->92)\r\n\
            Move(\"stand\", 0, @100, @30, null, true);\r\n\
            $after_parent_move = 1;\r\n\
            // Absolute child Move adds fixed creation parent_origin (100, 50) -> (105, 56) per 0x43E03F\r\n\
            Move(\"stand/eye\", 0, 5, 6, null, true);\r\n\
            \r\n\
            // CreateName & CreateChoice & CreateMask(..., false) do NOT inherit position\r\n\
            CreateName(\"grp\");\r\n\
            Move(\"grp\", 0, 300, 200, null, true);\r\n\
            CreateColor(\"grp/item\", 30, 15, 25, 10, 10, #112233);\r\n\
            Move(\"grp\", 0, 400, 250, null, true);\r\n\
            \r\n\
            // Relative variable Fade (@$var) and missing-var no-op\r\n\
            CreateColor(\"fader\", 40, 0, 0, 10, 10, #FFFFFF);\r\n\
            Fade(\"fader\", 0, 400, null, true);\r\n\
            $df = 250;\r\n\
            Fade(\"fader\", 0, @$df, null, true);\r\n\
            Fade(\"fader\", 0, @$nonexistent_var, null, true);\r\n\
            $done = 1;\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);

    // Stop right after Shake starts to verify mid-shake displacement at t=20ms!
    run_until_var(&mut vm, b"$mid_shake", 1.0)?;
    vm.advance_to(20)?;
    let shaker_mid = vm.scene().unwrap().sprite_rect(b"shaker").unwrap();
    assert_ne!(
        (shaker_mid.x, shaker_mid.y),
        (100, 100),
        "mid-shake should displace shaker from (100, 100)"
    );

    run_until_var(&mut vm, b"$after_shake", 1.0)?;
    let shaker_end = vm.scene().unwrap().sprite_rect(b"shaker").unwrap();
    assert_eq!(
        (shaker_end.x, shaker_end.y),
        (100, 100),
        "shake must return to baseline on completion"
    );

    run_until_var(&mut vm, b"$after_bez", 1.0)?;
    let bez_mid = vm.scene().unwrap().sprite_rect(b"bez").unwrap();
    assert_eq!((bez_mid.x, bez_mid.y), (400, 100));

    run_until_var(&mut vm, b"$after_parent_move", 1.0)?;
    {
        let scene = vm.scene().unwrap();
        let stand = scene.texture(b"stand").unwrap();
        let eye = scene.texture(b"stand/eye").unwrap();
        assert_eq!((stand.x, stand.y), (200, 80));
        assert_eq!((eye.x, eye.y), (210, 92));
    }

    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));

    let scene = vm.scene().unwrap();
    // 3-brace typo bezier moved bez to (550, 250).
    let bez_end = scene.sprite_rect(b"bez").unwrap();
    assert_eq!((bez_end.x, bez_end.y), (550, 250));
    // Stand parent stayed at (200, 80); child absolute Move(5, 6) added creation parent_origin (100, 50) -> (105, 56)!
    let stand = scene.texture(b"stand").unwrap();
    let eye = scene.texture(b"stand/eye").unwrap();
    assert_eq!((stand.x, stand.y), (200, 80));
    assert_eq!((eye.x, eye.y), (105, 56));
    // CreateName does NOT inherit position, so grp/item remains at (15, 25)!
    let grp_item = scene.sprite_rect(b"grp/item").unwrap();
    assert_eq!((grp_item.x, grp_item.y), (15, 25));
    // Relative @$df fade: 400 -> 102, + @250 -> +63 = 165, missing var leaves opacity at 165!
    let fader = scene.rectangle(b"fader").unwrap();
    assert_eq!(fader.opacity, 165);
    Ok(())
}

#[test]
fn clip_texture_load_clip_load_color_set_image_set_chip_draw_and_disable() -> Result<()> {
    let tmp = tempdir()?;
    write_png(
        &tmp.path().join("cg/bg_atlas.png"),
        64,
        64,
        &make_gradient_rgba(64, 64, 0, 0, 0),
    )?;
    write_png(
        &tmp.path().join("cg/ev_alt.png"),
        32,
        32,
        &make_solid_rgba(32, 32, [10, 200, 50, 255]),
    )?;

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            LoadColor(\"solid_blue\", 24, 16, #2244CC);\r\n\
            CreateTexture(\"from_color\", 10, 0, 0, \"solid_blue\");\r\n\
            LoadClipImage(\"clipped_ev\", 4, 4, 16, 16, \"cg/ev_alt.png\");\r\n\
            CreateTexture(\"from_clip_img\", 11, 30, 0, \"clipped_ev\");\r\n\
            CreateClipTexture(\"clip_tex\", 12, 60, 0, 8, 12, 20, 16, \"cg/bg_atlas.png\");\r\n\
            // Out-of-bounds CreateClipTexture is safely ignored (no panic / no object)\r\n\
            CreateClipTexture(\"bad_clip\", 12, 0, 0, 50, 50, 32, 32, \"cg/bg_atlas.png\");\r\n\
            \r\n\
            // SetChip crops sampled subrect and resets pivot; out-of-bounds is ignored\r\n\
            CreateTexture(\"chipped\", 13, 100, 10, \"cg/bg_atlas.png\");\r\n\
            SetVertex(\"chipped\", 5, 5);\r\n\
            SetChip(\"chipped\", 16, 8, 24, 20);\r\n\
            SetChip(\"chipped\", 60, 60, 24, 20);\r\n\
            \r\n\
            // SetImage preserves transform and clears chip/filter\r\n\
            CreateTexture(\"swapped\", 14, 200, 20, \"cg/bg_atlas.png\");\r\n\
            SetChip(\"swapped\", 0, 0, 16, 16);\r\n\
            SetTone(\"swapped\", Monochrome);\r\n\
            SetImage(\"swapped\", \"clipped_ev\");\r\n\
            \r\n\
            // Draw() flushes cleanly\r\n\
            Draw();\r\n\
            \r\n\
            // Disable zeros opacity on non-masked drawables, preserves masked children\r\n\
            CreateColor(\"plain_vis\", 15, 0, 100, 20, 20, #FFFFFF);\r\n\
            CreateMask(\"msk\", 16, 0, 100, \"cg/bg_atlas.png\", false);\r\n\
            CreateColor(\"msk/child\", 17, 0, 100, 20, 20, #FFFFFF);\r\n\
            Disable(\"plain_vis\");\r\n\
            Disable(\"msk/child\");\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;

    // Gallery hooks fired for lowercase bg* / ev* on CreateClipTexture and LoadClipImage.
    assert_eq!(vm.variables.get(b"#bg_atlas"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"#ev_alt"), Some(&Value::Number(1.0)));

    let scene = vm.scene().unwrap();
    let from_color = scene.texture(b"from_color").unwrap();
    assert_eq!(
        (from_color.surface.width, from_color.surface.height),
        (24, 16)
    );
    assert_eq!(&from_color.surface.pixels[..4], &[0xCC, 0x44, 0x22, 0xFF]);

    let from_clip = scene.texture(b"from_clip_img").unwrap();
    assert_eq!(
        (from_clip.surface.width, from_clip.surface.height),
        (16, 16)
    );
    assert_eq!(&from_clip.surface.pixels[..4], &[50, 200, 10, 255]);

    let clip_tex = scene.texture(b"clip_tex").unwrap();
    assert_eq!((clip_tex.surface.width, clip_tex.surface.height), (20, 16));
    assert!(scene.texture(b"bad_clip").is_none());

    let chipped = scene.texture(b"chipped").unwrap();
    assert_eq!(chipped.pivot, None);
    assert_eq!(
        chipped.chip,
        Some(chaos_interpreter::render::Rect {
            x: 16,
            y: 8,
            width: 24,
            height: 20,
        })
    );
    assert!(scene.layers().iter().any(|l| matches!(
        l.surface,
        Surface::SubRect {
            src_x: 16,
            src_y: 8,
            src_width: 24,
            src_height: 20,
            ..
        }
    )));

    let swapped = scene.texture(b"swapped").unwrap();
    assert_eq!((swapped.x, swapped.y), (200, 20));
    assert_eq!((swapped.surface.width, swapped.surface.height), (16, 16));
    assert_eq!(swapped.chip, None);
    assert_eq!(swapped.tone(), None);

    assert_eq!(scene.rectangle(b"plain_vis").unwrap().opacity, 0);
    assert_eq!(scene.rectangle(b"msk/child").unwrap().opacity, 255);
    Ok(())
}

#[test]
fn tone_shade_composition_cow_blur_lens_wave_split_video_and_screen_transition() -> Result<()> {
    let tmp = tempdir()?;
    write_png(
        &tmp.path().join("cg/pat.png"),
        32,
        32,
        &make_gradient_rgba(32, 32, 30, 60, 90),
    )?;
    write_png(
        &tmp.path().join("cg/mask.png"),
        32,
        32,
        &make_solid_rgba(32, 32, [128, 128, 128, 255]),
    )?;

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #203040);\r\n\
            // Shared LoadImage copy-on-write for SetTone & SetShade composition\r\n\
            LoadImage(\"shared\", \"cg/pat.png\");\r\n\
            CreateTexture(\"tex_a\", 10, 0, 0, \"shared\");\r\n\
            CreateTexture(\"tex_b\", 10, 40, 0, \"shared\");\r\n\
            SetTone(\"tex_a\", Monochrome);\r\n\
            SetShade(\"tex_a\", LIGHT);\r\n\
            CreateColor(\"col_tone\", 10, 80, 0, 16, 16, #804020);\r\n\
            SetTone(\"col_tone\", NegaPosi);\r\n\
            \r\n\
            // Lens effect with custom variables (and non-square rejected)\r\n\
            $SYSTEM_effect_lens_curvature = 1200;\r\n\
            $SYSTEM_effect_lens_distance = 1;\r\n\
            CreateEffect(\"lens_ok\", 20, 100, 100, 120, 120, \"Lens\");\r\n\
            CreateEffect(\"lens_bad\", 20, 100, 100, 120, 80, \"Lens\");\r\n\
            \r\n\
            // Wave & Split DrawEffect\r\n\
            CreateTexture(\"waver\", 30, 200, 100, \"cg/pat.png\");\r\n\
            DrawEffect(\"waver\", 100, HighWave, 20, 0, null);\r\n\
            CreateTexture(\"splitter\", 31, 300, 100, \"cg/pat.png\");\r\n\
            DrawEffect(\"splitter\", 100, Split, 0, 1000, null);\r\n\
            \r\n\
            // SetBlur motion trail + draw order\r\n\
            CreateTexture(\"blur_obj\", 40, 10, 300, \"cg/pat.png\");\r\n\
            SetBlur(\"blur_obj\", true, 3, 500, 50);\r\n\
            Move(\"blur_obj\", 200, 210, 300, null, false);\r\n\
            \r\n\
            // VIDEO fallback to SCREEN when video_capture unset\r\n\
            CreateTexture(\"vid_fallback\", 50, 0, 0, \"VIDEO\");\r\n\
            \r\n\
            // Per-target DrawTransition(..., \"SCREEN\")\r\n\
            CreateColor(\"tr_1\", 60, 0, 400, 40, 40, #FF0000);\r\n\
            CreateColor(\"tr_2\", 61, 40, 400, 40, 40, #00FF00);\r\n\
            DrawTransition(\"tr_*\", 100, 0, 1000, 50, null, \"SCREEN\", false);\r\n\
            $mid_fx = 1;\r\n\
            \r\n\
            WaitAction(\"waver\", null);\r\n\
            // Clear tone on tex_a -> shade stays reapplied! Clear shade -> exact original!\r\n\
            SetTone(\"tex_a\", NULL);\r\n\
            $tone_cleared = 1;\r\n\
            SetShade(\"tex_a\", NONSHADE);\r\n\
            SetTone(\"col_tone\", NULL);\r\n\
            $done = 1;\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);

    run_until_var(&mut vm, b"$mid_fx", 1.0)?;
    vm.advance_to(60)?; // Mid-way through 100ms Wave/Split and 200ms Blur move!

    {
        let scene = vm.scene().unwrap();
        let tex_a = scene.texture(b"tex_a").unwrap();
        let tex_b = scene.texture(b"tex_b").unwrap();
        // Copy-on-write: tex_b was NOT mutated by SetTone/SetShade on tex_a!
        assert_ne!(tex_a.surface.pixels, tex_b.surface.pixels);
        assert_eq!(tex_a.tone(), Some(ToneKind::Monochrome));
        assert_eq!(tex_a.shade(), Some(ShadeLevel::Light));
        assert_eq!(tex_b.tone(), None);
        // ColorRect NegaPosi: #804020 -> RGB(0x7F, 0xBF, 0xDF) -> ARGB 0xFF7FBFDF.
        assert_eq!(
            scene.rectangle(b"col_tone").unwrap().surface.argb,
            0xFF7F_BFDF
        );
        // Lens square accepted, non-square rejected.
        let layers = scene.layers();
        assert_eq!(
            layers
                .iter()
                .filter(|l| matches!(l.surface, Surface::Lens { .. }))
                .count(),
            1
        );
        // Split emits multiple triangle shard Span layers while falling (t=60 < 100).
        let span_count = layers
            .iter()
            .filter(|l| matches!(l.surface, Surface::Spans { .. }))
            .count();
        assert!(span_count >= 4, "expected split shards, got {span_count}");
        // Blur draws MAIN sprite FIRST (full opacity 255) then trails with reduced opacity!
        let blur_layers: Vec<_> = layers
            .iter()
            .filter(|l| l.destination.y == 300 && l.destination.width == 32)
            .collect();
        assert!(
            blur_layers.len() >= 2,
            "expected main + blur trails, got {}",
            blur_layers.len()
        );
        assert_eq!(blur_layers[0].opacity, 255, "main sprite must draw FIRST");
        assert!(
            blur_layers[1].opacity < 255,
            "trail ghosts must draw AFTER main sprite"
        );
        // VIDEO fallback captured live scene: (790, 590) has uncovered bg (#203040 -> BGRA 40,30,20,FF).
        let vid = scene.texture(b"vid_fallback").unwrap();
        let bg_off = 590 * vid.surface.stride + 790 * 4;
        assert_eq!(
            &vid.surface.pixels[bg_off..bg_off + 4],
            &[0x40, 0x30, 0x20, 0xFF]
        );
    }

    run_until_var(&mut vm, b"$tone_cleared", 1.0)?;
    {
        let scene = vm.scene().unwrap();
        // After t=100, Split (to=1000 -> y=600) has fallen off-screen and erased itself!
        assert!(
            !scene
                .layers()
                .iter()
                .any(|l| matches!(l.surface, Surface::Spans { .. })),
            "completed Split and Wave(to=0) should no longer emit Span layers"
        );
        let tex_a = scene.texture(b"tex_a").unwrap();
        assert_eq!(tex_a.tone(), None);
        assert_eq!(tex_a.shade(), Some(ShadeLevel::Light));
        // Clearing Monochrome restored color and reapplied LIGHT shade (distinct from original).
        assert_ne!(
            tex_a.surface.pixels,
            scene.texture(b"tex_b").unwrap().surface.pixels
        );
    }

    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    let scene = vm.scene().unwrap();
    // Clearing both Tone and Shade restores exact byte-for-byte original pixels!
    assert_eq!(
        scene.texture(b"tex_a").unwrap().surface.pixels,
        scene.texture(b"tex_b").unwrap().surface.pixels
    );
    assert_eq!(
        scene.rectangle(b"col_tone").unwrap().surface.argb,
        0xFF80_4020
    );

    // Explicit `capture_video()` buffer takes precedence over live SCREEN!
    let vfs2 = Vfs::mount(tmp.path())?;
    std::fs::write(
        tmp.path().join("vid.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #AA5511);\r\n\
            $ready = 1;\r\n\
            CreateColor(\"bg2\", 5, 0, 0, 800, 600, #1155AA);\r\n\
            CreateTexture(\"snap\", 10, 0, 0, \"VIDEO\");\r\n\
        }\r\n",
    )?;
    let ctx2 = ScriptContext::load(&vfs2, b"vid.nss", b"main")?;
    let mut vm2 = Vm::with_vfs(&ctx2, vfs2);
    run_until_var(&mut vm2, b"$ready", 1.0)?;
    vm2.capture_video()?;
    run_to_end(&mut vm2)?;
    let snap = vm2.scene().unwrap().texture(b"snap").unwrap();
    // Must contain pre-menu #AA5511 (BGRA 11,55,AA,FF), NOT #1155AA!
    assert_eq!(&snap.surface.pixels[..4], &[0x11, 0x55, 0xAA, 0xFF]);
    Ok(())
}

#[test]
fn snapshot_v1_round_trips_all_phase4_state_and_restores_phase3_legacy_json() -> Result<()> {
    let tmp = tempdir()?;
    for name in ["f", "b", "r", "l", "t", "d"] {
        write_png(
            &tmp.path().join(format!("cg/{name}.png")),
            16,
            16,
            &make_solid_rgba(16, 16, [100, 120, 140, 255]),
        )?;
    }
    write_png(
        &tmp.path().join("cg/pic.png"),
        32,
        32,
        &make_gradient_rgba(32, 32, 20, 40, 60),
    )?;

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #102030);\r\n\
            CreateCube(\"cube\", 10, \"cg/f.png\", \"cg/b.png\", \"cg/r.png\", \"cg/l.png\", \"cg/t.png\", \"cg/d.png\");\r\n\
            SetFov(\"cube\", 72);\r\n\
            Rotate(\"cube\", 200, 20, 60, 10, AxlDxl, false);\r\n\
            MoveCube(\"cube\", 200, 50, -30, 80, null, false);\r\n\
            CreateCamera(\"cam\", 10, 20, 900);\r\n\
            CreateTexture(\"cam/pic\", 20, 100, 100, \"cg/pic.png\");\r\n\
            SetChip(\"cam/pic\", 4, 4, 20, 20);\r\n\
            SetTone(\"cam/pic\", Sepia);\r\n\
            SetShade(\"cam/pic\", MEDIUM);\r\n\
            Shake(\"cam/pic\", 200, 10, 5, -10, -5, 16, null, false);\r\n\
            BezierMove(\"cam/pic\", 200, (100,100){150,50}{200,150}(250,100), null, false);\r\n\
            SetBlur(\"cam/pic\", true, 2, 400, 40);\r\n\
            CreateEffect(\"lens\", 30, 200, 200, 100, 100, \"Lens\");\r\n\
            CreateTexture(\"wave_t\", 35, 300, 100, \"cg/pic.png\");\r\n\
            DrawEffect(\"wave_t\", 200, MiddleWave, 15, 0, null);\r\n\
            CreateTexture(\"split_t\", 36, 400, 100, \"cg/pic.png\");\r\n\
            DrawEffect(\"split_t\", 200, SoftSplit, 0, 1000, null);\r\n\
            $snap_now = 1;\r\n\
            WaitAction(\"cube\", null);\r\n\
            SetTone(\"cam/pic\", NULL);\r\n\
            SetShade(\"cam/pic\", NONSHADE);\r\n\
            $done = 1;\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_until_var(&mut vm, b"$snap_now", 1.0)?;
    vm.advance_to(80)?;
    vm.capture_video()?;

    let snap = vm.save_snapshot()?;
    assert_eq!(snap.schema_version, SCHEMA_VERSION);
    let json = snap.to_json_bytes()?;
    let decoded = Snapshot::from_json_bytes(&json)?;

    // Restore into a brand-new VM and compare live rendered frames + post-restore execution!
    let mut frame_before = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &vm.scene().unwrap().layers(), &mut frame_before)?;

    let vfs_restore = Vfs::mount(tmp.path())?;
    let mut vm_restored = Vm::with_vfs(&ctx, vfs_restore);
    vm_restored.restore_snapshot(&decoded)?;

    let mut frame_after = vec![0u8; FRAME_BYTES];
    compose_cpu(
        0xff000000,
        &vm_restored.scene().unwrap().layers(),
        &mut frame_after,
    )?;
    assert_eq!(
        frame_before, frame_after,
        "restored Phase 4 snapshot must render identically on the very first frame"
    );

    // Continuing execution after restore must finish actions AND restore original un-toned/un-shaded pixels!
    run_to_end(&mut vm_restored)?;
    assert_eq!(
        vm_restored.variables.get(b"$done"),
        Some(&Value::Number(1.0))
    );
    let pic = vm_restored.scene().unwrap().texture(b"cam/pic").unwrap();
    assert_eq!(pic.tone(), None);
    assert_eq!(pic.shade(), None);

    // Backward-compatibility: strip all Phase 4 optional JSON keys from a minimal Phase 3 snapshot
    // and verify `Snapshot::from_json_bytes` + `restore_snapshot` succeed cleanly!
    let mut legacy_val: serde_json::Value = serde_json::from_slice(&json)?;
    if let Some(scene) = legacy_val.get_mut("scene").and_then(|v| v.as_object_mut()) {
        scene.remove("video_capture");
        // Keep only the Phase 3 `bg` ColorRect object and strip Phase 4 node fields from it.
        if let Some(objs) = scene.get_mut("objects").and_then(|v| v.as_array_mut()) {
            objs.retain(|o| {
                o.get("payload")
                    .and_then(|p| p.get("kind"))
                    .and_then(|k| k.as_str())
                    == Some("rectangle")
            });
            for obj in objs {
                if let Some(payload) = obj.get_mut("payload").and_then(|p| p.as_object_mut()) {
                    payload.remove("original_argb");
                    payload.remove("tone");
                }
                if let Some(node) = obj.get_mut("node").and_then(|n| n.as_object_mut()) {
                    for key in [
                        "z",
                        "inherit_position",
                        "parent_origin",
                        "rotation",
                        "rot_int",
                        "movement_z",
                        "rotation_tween",
                        "bezier",
                        "shake",
                        "chip",
                        "blur",
                        "draw_effect",
                    ] {
                        node.remove(key);
                    }
                }
            }
        }
    }
    let legacy_bytes = serde_json::to_vec(&legacy_val)?;
    let legacy_snap = Snapshot::from_json_bytes(&legacy_bytes)?;
    let vfs_legacy = Vfs::mount(tmp.path())?;
    let mut vm_legacy = Vm::with_vfs(&ctx, vfs_legacy);
    vm_legacy.restore_snapshot(&legacy_snap)?;
    assert!(vm_legacy.scene().unwrap().rectangle(b"bg").is_some());
    Ok(())
}

#[test]
fn lens_negative_origin_zoom_and_weight_truncation_match_native_0x4322a0() -> Result<()> {
    let tmp = tempdir()?;
    write_png(
        &tmp.path().join("cg/pat128.png"),
        128,
        128,
        &make_gradient_rgba(128, 128, 10, 20, 30),
    )?;

    // 1. Shipped negative-origin fullscreen Lens: `(-200, -300, 1200, 1200)` (`function.nss:408`).
    std::fs::write(
        tmp.path().join("shipped_lens.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #306090);\r\n\
            CreateTexture(\"grid\", 10, 0, 0, \"cg/pat128.png\");\r\n\
            CreateEffect(\"lens\", 2100, -200, -300, 1200, 1200, \"Lens\");\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"shipped_lens.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    let layers = vm.scene().unwrap().layers();
    let mut frame = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &layers, &mut frame)?;
    // Native `0x4323E9..0x4323F9`: when `origin.y <= 0`, `y = 0` IS warped (from `y_screen = 1`)
    // and row `y = 599` reads unwritten black surface pixels (`0, 0, 0, 0`).
    assert_ne!(
        pixel(&frame, 40, 0),
        [0x90, 0x60, 0x30, 0xFF],
        "y=0 must be warped by negative-origin Lens"
    );
    assert_eq!(
        pixel(&frame, 400, 599),
        [0, 0, 0, 0],
        "y=599 must be black (unwritten ly=899) for (-200, -300, 1200, 1200) Lens"
    );

    // 2. Zoomed Lens (`Zoom(1500, 1500)`) with `$SYSTEM_effect_lens_curvature = 1200` + AddRender no-op.
    std::fs::write(
        tmp.path().join("zoom_lens.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #405060);\r\n\
            CreateTexture(\"t\", 10, 550, 50, \"cg/pat128.png\");\r\n\
            $SYSTEM_effect_lens_curvature = 1200;\r\n\
            $SYSTEM_effect_lens_distance = 1;\r\n\
            CreateEffect(\"l3\", 100, 550, 50, 128, 128, \"Lens\");\r\n\
            Request(\"l3\", AddRender);\r\n\
            Zoom(\"l3\", 0, 1500, 1500, null, true);\r\n\
        }\r\n",
    )?;
    let vfs2 = Vfs::mount(tmp.path())?;
    let ctx2 = ScriptContext::load(&vfs2, b"zoom_lens.nss", b"main")?;
    let mut vm2 = Vm::with_vfs(&ctx2, vfs2);
    run_to_end(&mut vm2)?;
    let layers2 = vm2.scene().unwrap().layers();
    let lens_layer = layers2
        .iter()
        .find(|l| matches!(l.surface, Surface::Lens { .. }))
        .expect("zoomed lens layer");
    // Exact `0x470EB0` zoomed bounds for 128x128 at (550, 50) * 1.5: x=518..710 (w=192), y=18..=208 (h=191).
    assert_eq!(
        (
            lens_layer.destination.x,
            lens_layer.destination.y,
            lens_layer.destination.width,
            lens_layer.destination.height
        ),
        (518, 18, 192, 191)
    );
    let mut frame2 = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &layers2, &mut frame2)?;
    // Top-left zoomed corner (518, 18) samples Pass 1 texel (0, 0) = background sprite pixel (550, 50).
    let expected_tl = [30u8, 20, 10, 255]; // pat128(0,0) RGBA(10,20,30,255) -> BGRA(30,20,10,255)
    assert_eq!(pixel(&frame2, 518, 18), expected_tl);
    // Just outside zoomed destination must remain untouched background #405060 (BGRA 60,50,40,FF).
    assert_eq!(pixel(&frame2, 517, 18), [0x60, 0x50, 0x40, 0xFF]);
    assert_eq!(pixel(&frame2, 518, 209), [0x60, 0x50, 0x40, 0xFF]);
    Ok(())
}

#[test]
fn camera_child_z_offset_priority_flat_quad_and_setimage_pivot_corners() -> Result<()> {
    let tmp = tempdir()?;
    write_png(
        &tmp.path().join("cg/a.png"),
        64,
        64,
        &make_solid_rgba(64, 64, [240, 40, 40, 255]),
    )?;
    write_png(
        &tmp.path().join("cg/b.png"),
        24,
        20,
        &make_solid_rgba(24, 20, [40, 240, 40, 255]),
    )?;

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #101820);\r\n\
            CreateCamera(\"cam\", 30, -20, 1200);\r\n\
            CreateTexture(\"cam/card\", 20, 300, 200, \"cg/a.png\");\r\n\
            MoveCamera(\"cam\", 0, 30, -20, 900, null, true);\r\n\
            // 2D Move on camera child must NOT clobber its fixed creation camera_z_offset (20).\r\n\
            Move(\"cam/card\", 0, 300, 200, null, true);\r\n\
            \r\n\
            // Edge-on Rotate(90, 0, 0) collapses to a single Y row and must draw 0 pixels (0x471AB4).\r\n\
            CreateTexture(\"flat\", 10, 50, 50, \"cg/a.png\");\r\n\
            Rotate(\"flat\", 0, 90, 0, 0, null, true);\r\n\
            \r\n\
            // SetImage after SetVertex keeps pivot (5, 5) while resetting local corners to default (0x442908).\r\n\
            CreateTexture(\"swap\", 15, 600, 100, \"cg/a.png\");\r\n\
            SetVertex(\"swap\", 5, 5);\r\n\
            Rotate(\"swap\", 0, 0, 0, 20, null, true);\r\n\
            SetImage(\"swap\", \"cg/b.png\");\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;

    let scene = vm.scene().unwrap();
    // Native `0x434356`: camera child priority = creation priority (20) + cam.orig_z (1200) = 1220.
    let card = scene.texture(b"cam/card").unwrap();
    assert_eq!(card.priority, 1220);

    // Edge-on flat quad (`Rotate(90, 0, 0)`) must emit zero pixels at y=82.
    let layers = scene.layers();
    let mut frame = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &layers, &mut frame)?;
    for x in 40..130 {
        assert_eq!(
            pixel(&frame, x, 82),
            [0x20, 0x18, 0x10, 0xFF],
            "edge-on Rotate(90,0,0) must not draw a 1-px line at x={x}"
        );
    }

    // SetImage preserved explicit pivot (5, 5), and snapshot round-trip renders byte-identically
    // (confirming both `camera_z_offset`, `Camera::orig_z`, and `corners_mode` survive snapshots).
    let swap = scene.texture(b"swap").unwrap();
    assert_eq!(swap.pivot, Some((5, 5)));
    let snap = vm.save_snapshot()?;
    let decoded = Snapshot::from_json_bytes(&snap.to_json_bytes()?)?;
    let vfs2 = Vfs::mount(tmp.path())?;
    let mut vm2 = Vm::with_vfs(&ctx, vfs2);
    vm2.restore_snapshot(&decoded)?;
    let mut frame2 = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &vm2.scene().unwrap().layers(), &mut frame2)?;
    assert_eq!(frame, frame2);
    Ok(())
}

#[test]
fn wave_indexes_by_texture_v_and_split_stays_frozen_when_end_y_below_600() -> Result<()> {
    let tmp = tempdir()?;
    write_png(
        &tmp.path().join("cg/pat128.png"),
        128,
        128,
        &make_solid_rgba(128, 128, [220, 120, 40, 255]),
    )?;

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #102030);\r\n\
            // Clipped & zoomed sprite with MiddleWave (freq=512 = 2 full cycles over 128 texels).\r\n\
            CreateTexture(\"w\", 10, 100, -40, \"cg/pat128.png\");\r\n\
            Zoom(\"w\", 0, 1500, 1500, null, true);\r\n\
            DrawEffect(\"w\", 200, MiddleWave, 400, 400, null);\r\n\
            \r\n\
            // SoftSplit with to=400 (end_y = 100 + 500*0.4 = 300 < 600) must freeze shattered!\r\n\
            CreateTexture(\"s\", 20, 450, 100, \"cg/pat128.png\");\r\n\
            DrawEffect(\"s\", 100, SoftSplit, 0, 400, null);\r\n\
            $started = 1;\r\n\
            WaitAction(\"s\", null);\r\n\
            $after_split = 1;\r\n\
            Wait(300);\r\n\
            $after_wait = 1;\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);

    run_until_var(&mut vm, b"$started", 1.0)?;
    vm.advance_to(50)?;
    {
        let layers = vm.scene().unwrap().layers();
        // Find the clipped zoomed Wave layer (only the visible portion y=0..119 is on screen).
        let wave_spans = layers
            .iter()
            .find_map(|l| match l.surface {
                Surface::Spans { spans, min_y, .. } if min_y == 0 && spans.len() > 100 => {
                    Some(spans)
                }
                _ => None,
            })
            .expect("clipped wave span table");
        // Verify two screen rows mapping to the SAME texture V row (`v0 >> 16`) have the SAME
        // horizontal shift (`x_left`), proving texture-V indexing (`0x425ADA`) rather than screen-Y!
        let mut found_same_v_pair = false;
        for pair in wave_spans.windows(2) {
            if !pair[0].is_empty()
                && !pair[1].is_empty()
                && (pair[0].v0 >> 16) == (pair[1].v0 >> 16)
            {
                assert_eq!(
                    pair[0].x_left,
                    pair[1].x_left,
                    "zoomed scanlines sharing texel row v={} must get identical wave shift",
                    pair[0].v0 >> 16
                );
                found_same_v_pair = true;
                break;
            }
        }
        assert!(
            found_same_v_pair,
            "expected 1.5x zoomed wave sprite to have adjacent scanlines sharing texel V"
        );
    }

    run_until_var(&mut vm, b"$after_split", 1.0)?;
    let mut frame_settled = vec![0u8; FRAME_BYTES];
    {
        let scene = vm.scene().unwrap();
        let split_layers = scene.layers();
        // SoftSplit (4x4x2 = 32 shards) with to=400 must remain shattered (multiple Span layers),
        // NOT snap back to an unshattered rectangle or erase!
        let split_spans = split_layers
            .iter()
            .filter(|l| matches!(l.surface, Surface::Spans { min_y, .. } if min_y > 150))
            .count();
        assert!(
            split_spans >= 8,
            "completed Split with end_y < 600 must keep shattered shards frozen (got {split_spans})"
        );
        compose_cpu(0xff000000, &split_layers, &mut frame_settled)?;
    }

    // Advancing 300ms after settling must NOT spin/move the frozen shards further (`0x426D0A`)!
    run_until_var(&mut vm, b"$after_wait", 1.0)?;
    let mut frame_later = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &vm.scene().unwrap().layers(), &mut frame_later)?;
    // Compare the right half (x >= 400, containing only `s`, not the still-waving `w`).
    for y in 0..600 {
        for x in 400..800 {
            assert_eq!(
                pixel(&frame_settled, x, y),
                pixel(&frame_later, x, y),
                "settled Split shards must remain frozen at ({x}, {y})"
            );
        }
    }
    Ok(())
}

#[test]
fn tone_shade_in_place_double_negaposi_cube_noop_and_text_live_reveal() -> Result<()> {
    let tmp = tempdir()?;
    let pat = make_gradient_rgba(32, 32, 40, 80, 120);
    write_png(&tmp.path().join("cg/pat.png"), 32, 32, &pat)?;
    for name in ["f", "b", "r", "l", "t", "d"] {
        write_png(
            &tmp.path().join(format!("cg/{name}.png")),
            16,
            16,
            &make_solid_rgba(16, 16, [220, 40, 40, 255]),
        )?;
    }

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateTexture(\"orig\", 10, 0, 0, \"cg/pat.png\");\r\n\
            CreateTexture(\"dbl\", 10, 40, 0, \"cg/pat.png\");\r\n\
            SetTone(\"dbl\", NegaPosi);\r\n\
            SetTone(\"dbl\", NegaPosi);\r\n\
            \r\n\
            CreateColor(\"col\", 10, 80, 0, 16, 16, #804020);\r\n\
            SetTone(\"col\", NegaPosi);\r\n\
            SetTone(\"col\", NegaPosi);\r\n\
            \r\n\
            CreateCube(\"room\", 5, \"cg/f.png\", \"cg/b.png\", \"cg/r.png\", \"cg/l.png\", \"cg/t.png\", \"cg/d.png\");\r\n\
            SetTone(\"room\", NegaPosi);\r\n\
            \r\n\
            SetFont(\"MS Gothic\", 20, #FF8040, #000000, 500, AROUND);\r\n\
            CreateText(\"txt\", 20, 20, 200, 300, 80, \"ABC\");\r\n\
            SetTone(\"txt\", NegaPosi);\r\n\
            Request(\"txt\", PushText);\r\n\
            Request(\"txt\", Enter);\r\n\
            WaitText(\"txt\", null);\r\n\
            SetTone(\"txt\", NULL);\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;

    let scene = vm.scene().unwrap();
    // Double NegaPosi without NULL applies in-place twice -> restores exact original pixels (`0x4533E0`).
    assert_eq!(
        scene.texture(b"dbl").unwrap().surface.pixels,
        scene.texture(b"orig").unwrap().surface.pixels
    );
    assert_eq!(scene.rectangle(b"col").unwrap().surface.argb, 0xFF80_4020);

    // Cube SetTone is a no-op (D3D9 re-renders from untouched face textures; center stays red).
    let mut frame = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &scene.layers(), &mut frame)?;
    let center = pixel(&frame, 400, 300);
    assert!(
        center[2] > 200 && center[1] < 60 && center[0] < 60,
        "SetTone on Cube must leave rendered face red, got {center:?}"
    );

    // Text revealed while SetTone was active must NOT be wiped when SetTone(NULL) runs afterward!
    let txt = scene.text(b"txt").unwrap();
    let non_zero = txt
        .surface
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[3] != 0)
        .count();
    assert!(
        non_zero > 20,
        "clearing SetTone(NULL) after live glyph reveal must preserve revealed text (got {non_zero} opaque px)"
    );
    Ok(())
}

#[test]
fn snapshot_odd_width_inline_clip_validates_chip_bounds_and_caps_clip_depth() -> Result<()> {
    let tmp = tempdir()?;
    write_png(
        &tmp.path().join("cg/p.png"),
        32,
        32,
        &make_gradient_rgba(32, 32, 10, 20, 30),
    )?;
    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #336699);\r\n\
            CreateTexture(\"pic\", 10, 0, 0, \"cg/p.png\");\r\n\
            SetChip(\"pic\", 4, 4, 16, 16);\r\n\
            // Odd-width (25px) cropped SCREEN capture has 4-pixel-aligned stride 28*4=112 != 25*4=100.\r\n\
            CreateClipTexture(\"odd_scr\", 20, 100, 100, 5, 5, 25, 20, \"SCREEN\");\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;

    // 1. Odd-width inline clipped SCREEN texture round-trips cleanly without length mismatch!
    let snap = vm.save_snapshot()?;
    let json = snap.to_json_bytes()?;
    let decoded = Snapshot::from_json_bytes(&json)?;
    let vfs_ok = Vfs::mount(tmp.path())?;
    let mut vm_ok = Vm::with_vfs(&ctx, vfs_ok);
    vm_ok.restore_snapshot(&decoded)?;
    let orig_odd = vm.scene().unwrap().texture(b"odd_scr").unwrap();
    let rest_odd = vm_ok.scene().unwrap().texture(b"odd_scr").unwrap();
    assert_eq!((rest_odd.surface.width, rest_odd.surface.height), (25, 20));
    for y in 0..20usize {
        let a = &orig_odd.surface.pixels
            [y * orig_odd.surface.stride..y * orig_odd.surface.stride + 100];
        let b = &rest_odd.surface.pixels
            [y * rest_odd.surface.stride..y * rest_odd.surface.stride + 100];
        assert_eq!(a, b, "row {y} of restored odd-width inline clip mismatch");
    }

    // 2. Out-of-bounds `chip` in crafted JSON is rejected cleanly on restore!
    let mut bad_chip: serde_json::Value = serde_json::from_slice(&json)?;
    for obj in bad_chip["scene"]["objects"].as_array_mut().unwrap() {
        if obj["node"]["chip"].is_object() {
            obj["node"]["chip"]["x"] = serde_json::json!(28);
            obj["node"]["chip"]["width"] = serde_json::json!(16); // 28 + 16 = 44 > 32
        }
    }
    let bad_chip_snap = Snapshot::from_json_bytes(&serde_json::to_vec(&bad_chip)?)?;
    let vfs_bad1 = Vfs::mount(tmp.path())?;
    let mut vm_bad1 = Vm::with_vfs(&ctx, vfs_bad1);
    assert!(
        vm_bad1.restore_snapshot(&bad_chip_snap).is_err(),
        "out-of-bounds chip rect must be rejected during snapshot restore"
    );

    // 3. Deeply nested (> 32) SavedImageSource::Clip chain is rejected cleanly!
    let mut bad_depth: serde_json::Value = serde_json::from_slice(&json)?;
    let mut nested = serde_json::json!({
        "kind": "color",
        "width": 16,
        "height": 16,
        "argb": 0xFFFF0000u32
    });
    for _ in 0..40 {
        nested = serde_json::json!({
            "kind": "clip",
            "origin": nested,
            "src_x": 0,
            "src_y": 0,
            "width": 16,
            "height": 16
        });
    }
    for obj in bad_depth["scene"]["objects"].as_array_mut().unwrap() {
        if obj["payload"]["kind"] == "texture" {
            obj["payload"]["source"] = nested;
            break;
        }
    }
    let bad_depth_snap = Snapshot::from_json_bytes(&serde_json::to_vec(&bad_depth)?)?;
    let vfs_bad2 = Vfs::mount(tmp.path())?;
    let mut vm_bad2 = Vm::with_vfs(&ctx, vfs_bad2);
    assert!(
        vm_bad2.restore_snapshot(&bad_depth_snap).is_err(),
        "excessive SavedImageSource::Clip nesting must be rejected during snapshot restore"
    );
    Ok(())
}

#[test]
fn movie_tone_shade_snapshot_round_trip_and_frame_advance_resets_filter() -> Result<()> {
    let tmp = tempdir()?;
    let movie_dir = tmp.path().join("dx");
    std::fs::create_dir_all(&movie_dir)?;
    std::fs::write(
        movie_dir.join("clip.nut"),
        include_bytes!("../fixtures/movie_timestamps.nut"),
    )?;

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #101820);\r\n\
            CreateMovie(\"mv\", 10, 0, 0, false, false, \"dx/clip.nut\");\r\n\
            Request(\"mv\", Pause);\r\n\
            $raw_frame0 = 1;\r\n\
            \r\n\
            SetTone(\"mv\", Sepia);\r\n\
            SetShade(\"mv\", LIGHT);\r\n\
            SetTone(\"mv\", NegaPosi);\r\n\
            $filtered_frame0 = 1;\r\n\
            \r\n\
            SetTone(\"mv\", NULL);\r\n\
            $tone_cleared = 1;\r\n\
            SetShade(\"mv\", NONSHADE);\r\n\
            $all_cleared = 1;\r\n\
            \r\n\
            // Apply SetTone on frame 0, then advance to frame 1 (PTS 40ms): must reset filter!\r\n\
            SetTone(\"mv\", NegaPosi);\r\n\
            Request(\"mv\", Resume);\r\n\
            Wait(80);\r\n\
            Request(\"mv\", Pause);\r\n\
            $at_frame1 = 1;\r\n\
            SetShade(\"mv\", LIGHT);\r\n\
            SetShade(\"mv\", NONSHADE);\r\n\
            $after_frame1_shade = 1;\r\n\
            \r\n\
            // Apply SetTone on frame 1, then SetStream seek to frame 2 (PTS 160ms): must reset filter!\r\n\
            SetTone(\"mv\", Sepia);\r\n\
            SetStream(\"mv\", 160);\r\n\
            $at_frame2 = 1;\r\n\
            SetShade(\"mv\", LIGHT);\r\n\
            SetShade(\"mv\", NONSHADE);\r\n\
            $after_frame2_shade = 1;\r\n\
            \r\n\
            // Apply SetTone on frame 2, then Stop (back to frame 0): must reset filter!\r\n\
            SetTone(\"mv\", NegaPosi);\r\n\
            Request(\"mv\", Stop);\r\n\
            $after_stop = 1;\r\n\
            SetShade(\"mv\", LIGHT);\r\n\
            SetShade(\"mv\", NONSHADE);\r\n\
            $after_stop_shade = 1;\r\n\
            \r\n\
            // Apply SetTone while stopped, then Play + Pause: must reset filter!\r\n\
            SetTone(\"mv\", Sepia);\r\n\
            Request(\"mv\", Play);\r\n\
            Request(\"mv\", Pause);\r\n\
            $after_play = 1;\r\n\
            SetShade(\"mv\", LIGHT);\r\n\
            SetShade(\"mv\", NONSHADE);\r\n\
            $done = 1;\r\n\
        }\r\n",
    )?;

    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);

    run_until_var(&mut vm, b"$raw_frame0", 1.0)?;
    let frame0_pixels = vm
        .scene()
        .unwrap()
        .movie(b"mv")
        .unwrap()
        .surface()
        .pixels
        .clone();
    assert_eq!(vm.scene().unwrap().movie(b"mv").unwrap().frame_pts_us(), 0);

    // Pause on frame 0 with stacked Sepia + LIGHT + NegaPosi.
    run_until_var(&mut vm, b"$filtered_frame0", 1.0)?;
    let filtered_pixels = {
        let mv = vm.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), Some(ToneKind::NegaPosi));
        assert_eq!(mv.shade(), Some(ShadeLevel::Light));
        assert_ne!(
            mv.surface().pixels,
            frame0_pixels,
            "SetTone/SetShade must modify paused movie pixels"
        );
        // Confirm Sepia + NegaPosi differs from single NegaPosi on frame 0 pixel 0 ([16, 32, 48, 255]).
        assert_ne!(
            &mv.surface().pixels[..4],
            &[255 - 16, 255 - 32, 255 - 48, 255],
            "stacked Sepia + NegaPosi must preserve both ops"
        );
        mv.surface().pixels.clone()
    };

    let mut frame_before = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &vm.scene().unwrap().layers(), &mut frame_before)?;

    // Snapshot save/restore must preserve exact filtered movie pixels and filter state.
    let snap = vm.save_snapshot()?;
    let json = snap.to_json_bytes()?;
    let decoded = Snapshot::from_json_bytes(&json)?;

    let vfs_restore = Vfs::mount(tmp.path())?;
    let mut vm_restored = Vm::with_vfs(&ctx, vfs_restore);
    vm_restored.restore_snapshot(&decoded)?;
    {
        let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), Some(ToneKind::NegaPosi));
        assert_eq!(mv.shade(), Some(ShadeLevel::Light));
        assert_eq!(
            mv.surface().pixels,
            filtered_pixels,
            "restored movie snapshot must preserve exact stacked filtered pixels"
        );
    }
    let mut frame_after = vec![0u8; FRAME_BYTES];
    compose_cpu(
        0xff000000,
        &vm_restored.scene().unwrap().layers(),
        &mut frame_after,
    )?;
    assert_eq!(frame_before, frame_after);

    // Backward compatibility: legacy v1 Movie JSON without `"filter"` restores unfiltered frame 0.
    let mut legacy_json: serde_json::Value = serde_json::from_slice(&json)?;
    for obj in legacy_json["scene"]["objects"].as_array_mut().unwrap() {
        if obj["payload"]["kind"] == "movie" {
            obj["payload"].as_object_mut().unwrap().remove("filter");
        }
    }
    let legacy_snap = Snapshot::from_json_bytes(&serde_json::to_vec(&legacy_json)?)?;
    let vfs_legacy = Vfs::mount(tmp.path())?;
    let mut vm_legacy = Vm::with_vfs(&ctx, vfs_legacy);
    vm_legacy.restore_snapshot(&legacy_snap)?;
    {
        let mv = vm_legacy.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_eq!(mv.surface().pixels, frame0_pixels);
    }

    // Continuing restored VM: SetTone(NULL) leaves shade active (and survives another snapshot),
    // SetShade(NONSHADE) restores exact frame 0.
    run_until_var(&mut vm_restored, b"$tone_cleared", 1.0)?;
    {
        let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), Some(ShadeLevel::Light));
        assert_eq!(mv.surface().pixels, frame0_pixels);

        let shade_only_snap = vm_restored.save_snapshot()?;
        let shade_only_decoded = Snapshot::from_json_bytes(&shade_only_snap.to_json_bytes()?)?;
        let vfs_shade = Vfs::mount(tmp.path())?;
        let mut vm_shade = Vm::with_vfs(&ctx, vfs_shade);
        vm_shade.restore_snapshot(&shade_only_decoded)?;
        let mv_shade = vm_shade.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv_shade.tone(), None);
        assert_eq!(mv_shade.shade(), Some(ShadeLevel::Light));
        assert_eq!(mv_shade.surface().pixels, frame0_pixels);
    }
    run_until_var(&mut vm_restored, b"$all_cleared", 1.0)?;
    {
        let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_eq!(mv.surface().pixels, frame0_pixels);
    }

    // Advancing to frame 1 must reset both `filtered_surface` and `filter`.
    let expected_frame1: Vec<u8> = frame0_pixels
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[b, g, r, a]| [b ^ 0x55, g ^ 0x55, r ^ 0x55, a])
        .collect();
    let expected_frame2: Vec<u8> = frame0_pixels
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[b, g, r, a]| [b ^ 0x88, g ^ 0x88, r ^ 0x88, a])
        .collect();

    run_until_var(&mut vm_restored, b"$at_frame1", 1.0)?;
    {
        let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.frame_pts_us(), 40_000);
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_eq!(mv.surface().pixels, expected_frame1);
    }
    // Subsequent SetShade + NONSHADE on frame 1 must keep frame 1 (NOT resurrect frame 0 or stale NegaPosi!).
    run_until_var(&mut vm_restored, b"$after_frame1_shade", 1.0)?;
    {
        let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_eq!(
            mv.surface().pixels,
            expected_frame1,
            "SetShade + NONSHADE after frame advance must keep frame 1, not resurrect frame 0"
        );
    }

    // Seeking to frame 2 via SetStream must reset `filter` too.
    run_until_var(&mut vm_restored, b"$at_frame2", 1.0)?;
    {
        let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.frame_pts_us(), 160_000);
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_eq!(mv.surface().pixels, expected_frame2);
    }
    run_until_var(&mut vm_restored, b"$after_frame2_shade", 1.0)?;
    {
        let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_eq!(
            mv.surface().pixels,
            expected_frame2,
            "SetShade + NONSHADE after SetStream seek must keep frame 2"
        );
    }

    // Request(Stop) resets to frame 0 and resets `filter`.
    run_until_var(&mut vm_restored, b"$after_stop", 1.0)?;
    {
        let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_eq!(mv.surface().pixels, frame0_pixels);
    }
    run_until_var(&mut vm_restored, b"$after_stop_shade", 1.0)?;
    {
        let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_eq!(mv.surface().pixels, frame0_pixels);
    }

    // Request(Play) resets `filter` too.
    run_until_var(&mut vm_restored, b"$after_play", 1.0)?;
    {
        let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_eq!(mv.surface().pixels, frame0_pixels);
    }
    run_to_end(&mut vm_restored)?;
    assert_eq!(
        vm_restored.variables.get(b"$done"),
        Some(&Value::Number(1.0))
    );
    let mv = vm_restored.scene().unwrap().movie(b"mv").unwrap();
    assert_eq!(mv.tone(), None);
    assert_eq!(mv.shade(), None);
    assert_eq!(mv.surface().pixels, frame0_pixels);
    Ok(())
}

#[test]
fn snapshot_preserves_stacked_in_place_filters_and_rejects_excessive_ops() -> Result<()> {
    let tmp = tempdir()?;
    write_png(
        &tmp.path().join("cg/grad.png"),
        32,
        32,
        &make_gradient_rgba(32, 32, 35, 75, 130),
    )?;

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #182028);\r\n\
            \r\n\
            CreateTexture(\"tex_ref\", 10, 0, 0, \"cg/grad.png\");\r\n\
            CreateTexture(\"tex_dbl_neg\", 10, 40, 0, \"cg/grad.png\");\r\n\
            SetTone(\"tex_dbl_neg\", NegaPosi);\r\n\
            SetTone(\"tex_dbl_neg\", NegaPosi);\r\n\
            \r\n\
            CreateTexture(\"tex_dbl_shade\", 10, 80, 0, \"cg/grad.png\");\r\n\
            SetShade(\"tex_dbl_shade\", LIGHT);\r\n\
            SetShade(\"tex_dbl_shade\", LIGHT);\r\n\
            \r\n\
            CreateTexture(\"tex_single_shade\", 10, 120, 0, \"cg/grad.png\");\r\n\
            SetShade(\"tex_single_shade\", LIGHT);\r\n\
            \r\n\
            CreateTexture(\"tex_stack\", 10, 160, 0, \"cg/grad.png\");\r\n\
            SetTone(\"tex_stack\", Sepia);\r\n\
            SetShade(\"tex_stack\", LIGHT);\r\n\
            SetTone(\"tex_stack\", NegaPosi);\r\n\
            \r\n\
            CreateTexture(\"tex_single_pair\", 10, 200, 0, \"cg/grad.png\");\r\n\
            SetTone(\"tex_single_pair\", NegaPosi);\r\n\
            SetShade(\"tex_single_pair\", LIGHT);\r\n\
            \r\n\
            CreateTexture(\"tex_shade_first\", 10, 240, 0, \"cg/grad.png\");\r\n\
            SetShade(\"tex_shade_first\", EXTRALIGHT);\r\n\
            SetTone(\"tex_shade_first\", Sepia);\r\n\
            SetShade(\"tex_shade_first\", LIGHT);\r\n\
            \r\n\
            CreateTexture(\"tex_legacy_sf\", 10, 280, 0, \"cg/grad.png\");\r\n\
            SetShade(\"tex_legacy_sf\", LIGHT);\r\n\
            SetTone(\"tex_legacy_sf\", Sepia);\r\n\
            \r\n\
            SetFont(\"MS Gothic\", 20, #E09040, #204080, 500, AROUND);\r\n\
            CreateText(\"txt_ref\", 20, 0, 100, 240, 64, \"HELLO\");\r\n\
            Request(\"txt_ref\", PushText);\r\n\
            Request(\"txt_ref\", Enter);\r\n\
            WaitText(\"txt_ref\", null);\r\n\
            \r\n\
            CreateText(\"txt_dbl_neg\", 20, 0, 180, 240, 64, \"HELLO\");\r\n\
            Request(\"txt_dbl_neg\", PushText);\r\n\
            Request(\"txt_dbl_neg\", Enter);\r\n\
            WaitText(\"txt_dbl_neg\", null);\r\n\
            SetTone(\"txt_dbl_neg\", NegaPosi);\r\n\
            SetTone(\"txt_dbl_neg\", NegaPosi);\r\n\
            \r\n\
            CreateText(\"txt_stack\", 20, 0, 260, 240, 64, \"HELLO\");\r\n\
            Request(\"txt_stack\", PushText);\r\n\
            Request(\"txt_stack\", Enter);\r\n\
            WaitText(\"txt_stack\", null);\r\n\
            SetTone(\"txt_stack\", Sepia);\r\n\
            SetShade(\"txt_stack\", LIGHT);\r\n\
            SetTone(\"txt_stack\", NegaPosi);\r\n\
            \r\n\
            CreateText(\"txt_single_pair\", 20, 0, 340, 240, 64, \"HELLO\");\r\n\
            Request(\"txt_single_pair\", PushText);\r\n\
            Request(\"txt_single_pair\", Enter);\r\n\
            WaitText(\"txt_single_pair\", null);\r\n\
            SetTone(\"txt_single_pair\", NegaPosi);\r\n\
            SetShade(\"txt_single_pair\", LIGHT);\r\n\
            \r\n\
            $snap_ready = 1;\r\n\
            \r\n\
            // Clear only tone on stacked Texture and Text -> must reset ops to surviving LIGHT shade!\r\n\
            SetTone(\"tex_stack\", NULL);\r\n\
            SetTone(\"txt_stack\", NULL);\r\n\
            $tone_cleared = 1;\r\n\
            \r\n\
            // Clear all remaining filters -> must recover exact unfiltered surfaces!\r\n\
            SetShade(\"tex_stack\", NONSHADE);\r\n\
            SetShade(\"txt_stack\", NONSHADE);\r\n\
            SetTone(\"tex_dbl_neg\", NULL);\r\n\
            SetShade(\"tex_dbl_shade\", NONSHADE);\r\n\
            SetTone(\"tex_shade_first\", NULL);\r\n\
            SetShade(\"tex_shade_first\", NONSHADE);\r\n\
            SetTone(\"txt_dbl_neg\", NULL);\r\n\
            $done = 1;\r\n\
        }\r\n",
    )?;

    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);

    run_until_var(&mut vm, b"$snap_ready", 1.0)?;

    // Capture ground-truth pre-snapshot surfaces and confirm stacking really differs from single-pass.
    let (
        tex_ref_px,
        tex_dbl_neg_px,
        tex_dbl_shade_px,
        tex_stack_px,
        tex_shade_first_px,
        tex_single_pair_px,
        tex_legacy_sf_px,
        txt_ref_px,
        txt_dbl_neg_px,
        txt_stack_px,
        txt_single_pair_px,
    ) = {
        let s = vm.scene().unwrap();
        let tex_ref = s.texture(b"tex_ref").unwrap();
        let tex_dbl_neg = s.texture(b"tex_dbl_neg").unwrap();
        let tex_dbl_shade = s.texture(b"tex_dbl_shade").unwrap();
        let tex_single_shade = s.texture(b"tex_single_shade").unwrap();
        let tex_stack = s.texture(b"tex_stack").unwrap();
        let tex_single_pair = s.texture(b"tex_single_pair").unwrap();
        let tex_shade_first = s.texture(b"tex_shade_first").unwrap();
        let tex_legacy_sf = s.texture(b"tex_legacy_sf").unwrap();
        let txt_ref = s.text(b"txt_ref").unwrap();
        let txt_dbl_neg = s.text(b"txt_dbl_neg").unwrap();
        let txt_stack = s.text(b"txt_stack").unwrap();
        let txt_single_pair = s.text(b"txt_single_pair").unwrap();

        assert_eq!(tex_dbl_neg.surface.pixels, tex_ref.surface.pixels);
        assert_eq!(tex_dbl_neg.tone(), Some(ToneKind::NegaPosi));
        assert_ne!(
            tex_dbl_shade.surface.pixels,
            tex_single_shade.surface.pixels
        );
        assert_ne!(tex_stack.surface.pixels, tex_single_pair.surface.pixels);
        assert_ne!(tex_stack.surface.pixels, tex_ref.surface.pixels);
        assert_ne!(tex_shade_first.surface.pixels, tex_legacy_sf.surface.pixels);

        assert_eq!(txt_dbl_neg.surface.pixels, txt_ref.surface.pixels);
        assert_eq!(txt_dbl_neg.tone(), Some(ToneKind::NegaPosi));
        assert_ne!(txt_stack.surface.pixels, txt_single_pair.surface.pixels);
        assert_ne!(txt_stack.surface.pixels, txt_ref.surface.pixels);

        (
            tex_ref.surface.pixels.clone(),
            tex_dbl_neg.surface.pixels.clone(),
            tex_dbl_shade.surface.pixels.clone(),
            tex_stack.surface.pixels.clone(),
            tex_shade_first.surface.pixels.clone(),
            tex_single_pair.surface.pixels.clone(),
            tex_legacy_sf.surface.pixels.clone(),
            txt_ref.surface.pixels.clone(),
            txt_dbl_neg.surface.pixels.clone(),
            txt_stack.surface.pixels.clone(),
            txt_single_pair.surface.pixels.clone(),
        )
    };

    let mut frame_before = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &vm.scene().unwrap().layers(), &mut frame_before)?;

    let snap = vm.save_snapshot()?;
    let json = snap.to_json_bytes()?;
    let decoded = Snapshot::from_json_bytes(&json)?;

    // Restore into a fresh VM and verify bit-for-bit equality for every stacked Texture and Text.
    let vfs_restored = Vfs::mount(tmp.path())?;
    let mut vm_restored = Vm::with_vfs(&ctx, vfs_restored);
    vm_restored.restore_snapshot(&decoded)?;
    {
        let s = vm_restored.scene().unwrap();
        assert_eq!(
            s.texture(b"tex_dbl_neg").unwrap().surface.pixels,
            tex_dbl_neg_px
        );
        assert_eq!(
            s.texture(b"tex_dbl_neg").unwrap().tone(),
            Some(ToneKind::NegaPosi)
        );
        assert_eq!(
            s.texture(b"tex_dbl_shade").unwrap().surface.pixels,
            tex_dbl_shade_px
        );
        assert_eq!(
            s.texture(b"tex_stack").unwrap().surface.pixels,
            tex_stack_px
        );
        assert_eq!(
            s.texture(b"tex_shade_first").unwrap().surface.pixels,
            tex_shade_first_px
        );
        assert_eq!(
            s.text(b"txt_dbl_neg").unwrap().surface.pixels,
            txt_dbl_neg_px
        );
        assert_eq!(
            s.text(b"txt_dbl_neg").unwrap().tone(),
            Some(ToneKind::NegaPosi)
        );
        assert_eq!(s.text(b"txt_stack").unwrap().surface.pixels, txt_stack_px);
    }
    let mut frame_after = vec![0u8; FRAME_BYTES];
    compose_cpu(
        0xff000000,
        &vm_restored.scene().unwrap().layers(),
        &mut frame_after,
    )?;
    assert_eq!(frame_before, frame_after);

    // Clearing tone on stacked Texture & Text after restore resets ops to surviving LIGHT shade,
    // which itself round-trips cleanly across a second Snapshot!
    run_until_var(&mut vm_restored, b"$tone_cleared", 1.0)?;
    {
        let s = vm_restored.scene().unwrap();
        let tex_stack = s.texture(b"tex_stack").unwrap();
        let tex_single_shade = s.texture(b"tex_single_shade").unwrap();
        assert_eq!(tex_stack.tone(), None);
        assert_eq!(tex_stack.shade(), Some(ShadeLevel::Light));
        assert_eq!(
            tex_stack.surface.pixels, tex_single_shade.surface.pixels,
            "SetTone(NULL) on stacked Texture must restore original and reapply surviving LIGHT shade"
        );
        let txt_stack = s.text(b"txt_stack").unwrap();
        assert_eq!(txt_stack.tone(), None);
        assert_eq!(txt_stack.shade(), Some(ShadeLevel::Light));
        assert_ne!(txt_stack.surface.pixels, txt_ref_px);

        let snap2 = vm_restored.save_snapshot()?;
        let decoded2 = Snapshot::from_json_bytes(&snap2.to_json_bytes()?)?;
        let vfs_check = Vfs::mount(tmp.path())?;
        let mut vm_check = Vm::with_vfs(&ctx, vfs_check);
        vm_check.restore_snapshot(&decoded2)?;
        assert_eq!(
            vm_check
                .scene()
                .unwrap()
                .texture(b"tex_stack")
                .unwrap()
                .surface
                .pixels,
            tex_single_shade.surface.pixels
        );
        assert_eq!(
            vm_check
                .scene()
                .unwrap()
                .text(b"txt_stack")
                .unwrap()
                .surface
                .pixels,
            txt_stack.surface.pixels
        );
    }

    // Clearing remaining filters recovers exact original unfiltered surfaces!
    run_to_end(&mut vm_restored)?;
    assert_eq!(
        vm_restored.variables.get(b"$done"),
        Some(&Value::Number(1.0))
    );
    {
        let s = vm_restored.scene().unwrap();
        for name in [
            b"tex_dbl_neg".as_slice(),
            b"tex_dbl_shade",
            b"tex_stack",
            b"tex_shade_first",
        ] {
            let tex = s.texture(name).unwrap();
            assert_eq!(tex.tone(), None);
            assert_eq!(tex.shade(), None);
            assert_eq!(
                tex.surface.pixels,
                tex_ref_px,
                "clearing filters on {} after restore must recover exact original pixels",
                String::from_utf8_lossy(name)
            );
        }
        for name in [b"txt_dbl_neg".as_slice(), b"txt_stack"] {
            let txt = s.text(name).unwrap();
            assert_eq!(txt.tone(), None);
            assert_eq!(txt.shade(), None);
            assert_eq!(
                txt.surface.pixels,
                txt_ref_px,
                "clearing filters on {} after restore must recover exact original pixels",
                String::from_utf8_lossy(name)
            );
        }
    }

    // Legacy fallback: stripping `"ops"` from single-pair filters falls back to (tone, shade, shade_first).
    let mut legacy_val: serde_json::Value = serde_json::from_slice(&json)?;
    for obj in legacy_val["scene"]["objects"].as_array_mut().unwrap() {
        if let Some(filter) = obj["payload"]
            .get_mut("filter")
            .and_then(|v| v.as_object_mut())
        {
            filter.remove("ops");
        }
    }
    let legacy_snap = Snapshot::from_json_bytes(&serde_json::to_vec(&legacy_val)?)?;
    let vfs_legacy = Vfs::mount(tmp.path())?;
    let mut vm_legacy = Vm::with_vfs(&ctx, vfs_legacy);
    vm_legacy.restore_snapshot(&legacy_snap)?;
    {
        let s = vm_legacy.scene().unwrap();
        assert_eq!(
            s.texture(b"tex_single_pair").unwrap().surface.pixels,
            tex_single_pair_px
        );
        assert_eq!(
            s.texture(b"tex_legacy_sf").unwrap().surface.pixels,
            tex_legacy_sf_px
        );
        assert_eq!(
            s.text(b"txt_single_pair").unwrap().surface.pixels,
            txt_single_pair_px
        );
    }

    // Untrusted JSON validation: excessive `ops` length (> 64) must be rejected cleanly.
    let mut too_many_ops: serde_json::Value = serde_json::from_slice(&json)?;
    let spam: Vec<serde_json::Value> = (0..65)
        .map(|_| serde_json::json!({ "kind": "tone", "value": "nega_posi" }))
        .collect();
    for obj in too_many_ops["scene"]["objects"].as_array_mut().unwrap() {
        if obj["node"]["name"] == "tex_dbl_neg" {
            obj["payload"]["filter"]["ops"] = serde_json::Value::Array(spam);
            break;
        }
    }
    let bad_len_snap = Snapshot::from_json_bytes(&serde_json::to_vec(&too_many_ops)?)?;
    let vfs_bad1 = Vfs::mount(tmp.path())?;
    let mut vm_bad1 = Vm::with_vfs(&ctx, vfs_bad1);
    assert!(
        vm_bad1.restore_snapshot(&bad_len_snap).is_err(),
        "excessive SavedSurfaceFilter::ops length must be rejected during snapshot restore"
    );

    // Untrusted JSON validation: contradictory `tone` vs `ops` must be rejected cleanly.
    let mut mismatched: serde_json::Value = serde_json::from_slice(&json)?;
    for obj in mismatched["scene"]["objects"].as_array_mut().unwrap() {
        if obj["node"]["name"] == "tex_dbl_neg" {
            obj["payload"]["filter"]["tone"] = serde_json::json!("monochrome");
            break;
        }
    }
    let bad_meta_snap = Snapshot::from_json_bytes(&serde_json::to_vec(&mismatched)?)?;
    let vfs_bad2 = Vfs::mount(tmp.path())?;
    let mut vm_bad2 = Vm::with_vfs(&ctx, vfs_bad2);
    assert!(
        vm_bad2.restore_snapshot(&bad_meta_snap).is_err(),
        "contradictory SavedSurfaceFilter tone/ops metadata must be rejected during snapshot restore"
    );

    // Untrusted JSON validation: excessive cumulative shade passes (> 256) must be rejected cleanly.
    let mut too_much_blur: serde_json::Value = serde_json::from_slice(&json)?;
    let blur_spam: Vec<serde_json::Value> = (0..9)
        .map(|_| serde_json::json!({ "kind": "shade", "value": "no_more" }))
        .collect();
    for obj in too_much_blur["scene"]["objects"].as_array_mut().unwrap() {
        if obj["node"]["name"] == "tex_dbl_shade" {
            obj["payload"]["filter"]["shade"] = serde_json::json!("no_more");
            obj["payload"]["filter"]["ops"] = serde_json::Value::Array(blur_spam);
            break;
        }
    }
    let bad_blur_snap = Snapshot::from_json_bytes(&serde_json::to_vec(&too_much_blur)?)?;
    let vfs_bad3 = Vfs::mount(tmp.path())?;
    let mut vm_bad3 = Vm::with_vfs(&ctx, vfs_bad3);
    assert!(
        vm_bad3.restore_snapshot(&bad_blur_snap).is_err(),
        "excessive cumulative shade blur passes must be rejected during snapshot restore"
    );
    Ok(())
}

/// Write a minimal valid uncompressed 24-bit BGR (`BI_RGB`) RIFF AVI container so tests can
/// exercise `SetShade` pixel-level 3×3 box blur on a `>= 3×3` multi-frame `Object::Movie`.
fn write_raw_bgr24_avi(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    frames_rgba: &[Vec<u8>],
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let row_stride = ((width * 3) + 3) & !3;
    let frame_bytes = row_stride * height;
    let frame_count = frames_rgba.len() as u32;

    let mut avih = Vec::with_capacity(56);
    avih.extend_from_slice(&(1_000_000u32 / fps).to_le_bytes()); // dwMicroSecPerFrame
    avih.extend_from_slice(&(frame_bytes * fps).to_le_bytes()); // dwMaxBytesPerSec
    avih.extend_from_slice(&0u32.to_le_bytes()); // dwPaddingGranularity
    avih.extend_from_slice(&0u32.to_le_bytes()); // dwFlags
    avih.extend_from_slice(&frame_count.to_le_bytes()); // dwTotalFrames
    avih.extend_from_slice(&0u32.to_le_bytes()); // dwInitialFrames
    avih.extend_from_slice(&1u32.to_le_bytes()); // dwStreams
    avih.extend_from_slice(&frame_bytes.to_le_bytes()); // dwSuggestedBufferSize
    avih.extend_from_slice(&width.to_le_bytes()); // dwWidth
    avih.extend_from_slice(&height.to_le_bytes()); // dwHeight
    avih.extend_from_slice(&[0u8; 16]); // dwReserved[4]

    let mut strh = Vec::with_capacity(56);
    strh.extend_from_slice(b"vids"); // fccType
    strh.extend_from_slice(b"DIB "); // fccHandler
    strh.extend_from_slice(&0u32.to_le_bytes()); // dwFlags
    strh.extend_from_slice(&0u16.to_le_bytes()); // wPriority
    strh.extend_from_slice(&0u16.to_le_bytes()); // wLanguage
    strh.extend_from_slice(&0u32.to_le_bytes()); // dwInitialFrames
    strh.extend_from_slice(&1u32.to_le_bytes()); // dwScale
    strh.extend_from_slice(&fps.to_le_bytes()); // dwRate
    strh.extend_from_slice(&0u32.to_le_bytes()); // dwStart
    strh.extend_from_slice(&frame_count.to_le_bytes()); // dwLength
    strh.extend_from_slice(&frame_bytes.to_le_bytes()); // dwSuggestedBufferSize
    strh.extend_from_slice(&0u32.to_le_bytes()); // dwQuality
    strh.extend_from_slice(&frame_bytes.to_le_bytes()); // dwSampleSize
    strh.extend_from_slice(&0i16.to_le_bytes());
    strh.extend_from_slice(&0i16.to_le_bytes());
    strh.extend_from_slice(&(width as i16).to_le_bytes());
    strh.extend_from_slice(&(height as i16).to_le_bytes());

    let mut strf = Vec::with_capacity(40);
    strf.extend_from_slice(&40u32.to_le_bytes()); // biSize
    strf.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    strf.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (bottom-up)
    strf.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    strf.extend_from_slice(&24u16.to_le_bytes()); // biBitCount
    strf.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    strf.extend_from_slice(&frame_bytes.to_le_bytes()); // biSizeImage
    strf.extend_from_slice(&[0u8; 16]); // pels/clr

    let chunk = |fourcc: &[u8; 4], body: &[u8]| -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + body.len() + (body.len() & 1));
        out.extend_from_slice(fourcc);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        if body.len() & 1 == 1 {
            out.push(0);
        }
        out
    };
    let list = |kind: &[u8; 4], body: &[u8]| -> Vec<u8> {
        let mut inner = Vec::with_capacity(4 + body.len());
        inner.extend_from_slice(kind);
        inner.extend_from_slice(body);
        chunk(b"LIST", &inner)
    };

    let mut strl_body = Vec::new();
    strl_body.extend_from_slice(&chunk(b"strh", &strh));
    strl_body.extend_from_slice(&chunk(b"strf", &strf));
    let mut hdrl_body = Vec::new();
    hdrl_body.extend_from_slice(&chunk(b"avih", &avih));
    hdrl_body.extend_from_slice(&list(b"strl", &strl_body));

    let mut movi_body = Vec::new();
    for rgba in frames_rgba {
        let mut bgr = vec![0u8; frame_bytes as usize];
        for y in 0..height {
            let src_y = height - 1 - y; // bottom-up DIB
            let dst_row = (y * row_stride) as usize;
            for x in 0..width {
                let s = ((src_y * width + x) * 4) as usize;
                let d = dst_row + (x * 3) as usize;
                bgr[d] = rgba[s + 2];
                bgr[d + 1] = rgba[s + 1];
                bgr[d + 2] = rgba[s];
            }
        }
        movi_body.extend_from_slice(&chunk(b"00db", &bgr));
    }

    let mut avi_body = Vec::new();
    avi_body.extend_from_slice(b"AVI ");
    avi_body.extend_from_slice(&list(b"hdrl", &hdrl_body));
    avi_body.extend_from_slice(&list(b"movi", &movi_body));
    let file_bytes = chunk(b"RIFF", &avi_body);
    std::fs::write(path, file_bytes)?;
    Ok(())
}

#[test]
fn movie_set_shade_pixel_blur_snapshot_and_frame_reset_on_8x8_avi() -> Result<()> {
    let tmp = tempdir()?;
    // 3 distinct 8x8 frames at 25 fps (PTS 0ms, 40ms, 80ms; duration 120ms) with high contrast so
    // `SetShade` visibly blurs interior and border pixels.
    let mut f0 = vec![0u8; 8 * 8 * 4];
    let mut f1 = vec![0u8; 8 * 8 * 4];
    let mut f2 = vec![0u8; 8 * 8 * 4];
    for y in 0..8usize {
        for x in 0..8usize {
            let off = (y * 8 + x) * 4;
            let checker = (x + y) % 2 == 0;
            f0[off..off + 4].copy_from_slice(&if checker {
                [240, 20, 40, 255]
            } else {
                [20, 220, 240, 255]
            });
            f1[off..off + 4].copy_from_slice(&if x < 4 {
                [30, 240, 60, 255]
            } else {
                [220, 50, 200, 255]
            });
            f2[off..off + 4].copy_from_slice(&if y < 4 {
                [250, 210, 10, 255]
            } else {
                [10, 40, 230, 255]
            });
        }
    }
    write_raw_bgr24_avi(
        &tmp.path().join("dx/blur.avi"),
        8,
        8,
        25,
        &[f0.clone(), f1, f2],
    )?;
    // Reference PNG identical to frame 0 so we verify exact pixel parity between `Movie` and `Texture`.
    write_png(&tmp.path().join("cg/f0.png"), 8, 8, &f0)?;

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #081018);\r\n\
            CreateTexture(\"ref_shade\", 10, 40, 0, \"cg/f0.png\");\r\n\
            SetShade(\"ref_shade\", LIGHT);\r\n\
            CreateTexture(\"ref_stack\", 10, 80, 0, \"cg/f0.png\");\r\n\
            SetTone(\"ref_stack\", Sepia);\r\n\
            SetShade(\"ref_stack\", LIGHT);\r\n\
            SetTone(\"ref_stack\", NegaPosi);\r\n\
            CreateTexture(\"ref_unblurred\", 10, 120, 0, \"cg/f0.png\");\r\n\
            SetTone(\"ref_unblurred\", Sepia);\r\n\
            SetTone(\"ref_unblurred\", NegaPosi);\r\n\
            \r\n\
            CreateMovie(\"mv\", 10, 0, 0, false, false, \"dx/blur.avi\");\r\n\
            Request(\"mv\", Pause);\r\n\
            $raw_f0 = 1;\r\n\
            \r\n\
            SetShade(\"mv\", LIGHT);\r\n\
            $shade_only_f0 = 1;\r\n\
            SetShade(\"mv\", NONSHADE);\r\n\
            \r\n\
            SetTone(\"mv\", Sepia);\r\n\
            SetShade(\"mv\", LIGHT);\r\n\
            SetTone(\"mv\", NegaPosi);\r\n\
            $stacked_f0 = 1;\r\n\
            \r\n\
            SetTone(\"mv\", NULL);\r\n\
            $after_tone_null = 1;\r\n\
            SetShade(\"mv\", NONSHADE);\r\n\
            $after_all_null = 1;\r\n\
            \r\n\
            // Tone on frame 0, advance to frame 1 (PTS 40ms): filter resets; SetShade blurs frame 1,\r\n\
            // then NONSHADE restores exact frame 1 (never resurrecting frame 0 or stale NegaPosi).\r\n\
            SetTone(\"mv\", NegaPosi);\r\n\
            Request(\"mv\", Resume);\r\n\
            Wait(48);\r\n\
            Request(\"mv\", Pause);\r\n\
            $at_f1 = 1;\r\n\
            SetShade(\"mv\", LIGHT);\r\n\
            $f1_blurred = 1;\r\n\
            SetShade(\"mv\", NONSHADE);\r\n\
            $f1_restored = 1;\r\n\
            \r\n\
            // Tone on frame 1, SetStream seek to frame 2 (80ms): filter resets; SetShade blurs frame 2.\r\n\
            SetTone(\"mv\", Sepia);\r\n\
            SetStream(\"mv\", 80);\r\n\
            $at_f2 = 1;\r\n\
            SetShade(\"mv\", LIGHT);\r\n\
            $f2_blurred = 1;\r\n\
            SetShade(\"mv\", NONSHADE);\r\n\
            $done = 1;\r\n\
        }\r\n",
    )?;

    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);

    run_until_var(&mut vm, b"$raw_f0", 1.0)?;
    let (frame0_px, ref_shade_px, ref_stack_px, ref_unblurred_px) = {
        let s = vm.scene().unwrap();
        let mv = s.movie(b"mv").unwrap();
        assert_eq!((mv.surface().width, mv.surface().height), (8, 8));
        (
            mv.surface().pixels.clone(),
            s.texture(b"ref_shade").unwrap().surface.pixels.clone(),
            s.texture(b"ref_stack").unwrap().surface.pixels.clone(),
            s.texture(b"ref_unblurred").unwrap().surface.pixels.clone(),
        )
    };
    assert_ne!(
        ref_shade_px, frame0_px,
        "8x8 checkerboard must visibly change under SetShade(LIGHT)"
    );
    assert_ne!(ref_stack_px, ref_unblurred_px);

    // 1. Standalone SetShade(LIGHT) visibly blurs paused Movie frame 0 and matches Texture bit-for-bit.
    run_until_var(&mut vm, b"$shade_only_f0", 1.0)?;
    {
        let mv = vm.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.shade(), Some(ShadeLevel::Light));
        assert_ne!(
            mv.surface().pixels,
            frame0_px,
            "SetShade(LIGHT) must visibly blur 8x8 Movie pixels"
        );
        assert_eq!(mv.surface().pixels, ref_shade_px);
    }

    // 2. Stacked Sepia + LIGHT + NegaPosi on Movie round-trips bit-for-bit across Snapshot.
    run_until_var(&mut vm, b"$stacked_f0", 1.0)?;
    {
        let mv = vm.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.surface().pixels, ref_stack_px);
        assert_ne!(mv.surface().pixels, ref_unblurred_px);
    }
    let mut frame_before = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &vm.scene().unwrap().layers(), &mut frame_before)?;
    let snap = vm.save_snapshot()?;
    let decoded = Snapshot::from_json_bytes(&snap.to_json_bytes()?)?;

    let vfs_r = Vfs::mount(tmp.path())?;
    let mut vm_r = Vm::with_vfs(&ctx, vfs_r);
    vm_r.restore_snapshot(&decoded)?;
    {
        let mv = vm_r.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), Some(ToneKind::NegaPosi));
        assert_eq!(mv.shade(), Some(ShadeLevel::Light));
        assert_eq!(mv.surface().pixels, ref_stack_px);
    }
    let mut frame_after = vec![0u8; FRAME_BYTES];
    compose_cpu(
        0xff000000,
        &vm_r.scene().unwrap().layers(),
        &mut frame_after,
    )?;
    assert_eq!(frame_before, frame_after);

    // 3. SetTone(NULL) after restore leaves visibly blurred Movie pixels (matching ref_shade_px)
    //    and survives a second Snapshot!
    run_until_var(&mut vm_r, b"$after_tone_null", 1.0)?;
    {
        let mv = vm_r.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), Some(ShadeLevel::Light));
        assert_ne!(mv.surface().pixels, frame0_px);
        assert_eq!(mv.surface().pixels, ref_shade_px);

        let snap_blur = vm_r.save_snapshot()?;
        let dec_blur = Snapshot::from_json_bytes(&snap_blur.to_json_bytes()?)?;
        let vfs_b = Vfs::mount(tmp.path())?;
        let mut vm_b = Vm::with_vfs(&ctx, vfs_b);
        vm_b.restore_snapshot(&dec_blur)?;
        assert_eq!(
            vm_b.scene().unwrap().movie(b"mv").unwrap().surface().pixels,
            ref_shade_px
        );
    }

    // 4. SetShade(NONSHADE) restores exact unfiltered frame 0.
    run_until_var(&mut vm_r, b"$after_all_null", 1.0)?;
    assert_eq!(
        vm_r.scene().unwrap().movie(b"mv").unwrap().surface().pixels,
        frame0_px
    );

    // 5. Frame advance resets filter; SetShade visibly blurs frame 1; NONSHADE keeps frame 1.
    run_until_var(&mut vm_r, b"$at_f1", 1.0)?;
    let frame1_px = {
        let mv = vm_r.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.frame_pts_us(), 40_000);
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_ne!(mv.surface().pixels, frame0_px);
        mv.surface().pixels.clone()
    };
    run_until_var(&mut vm_r, b"$f1_blurred", 1.0)?;
    {
        let mv = vm_r.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), Some(ShadeLevel::Light));
        assert_ne!(
            mv.surface().pixels,
            frame1_px,
            "SetShade(LIGHT) on frame 1 must visibly blur frame 1"
        );
        assert_ne!(mv.surface().pixels, frame0_px);
    }
    run_until_var(&mut vm_r, b"$f1_restored", 1.0)?;
    assert_eq!(
        vm_r.scene().unwrap().movie(b"mv").unwrap().surface().pixels,
        frame1_px
    );

    // 6. SetStream seek resets filter; SetShade visibly blurs frame 2; NONSHADE keeps frame 2.
    run_until_var(&mut vm_r, b"$at_f2", 1.0)?;
    let frame2_px = {
        let mv = vm_r.scene().unwrap().movie(b"mv").unwrap();
        assert_eq!(mv.frame_pts_us(), 80_000);
        assert_eq!(mv.tone(), None);
        assert_eq!(mv.shade(), None);
        assert_ne!(mv.surface().pixels, frame1_px);
        assert_ne!(mv.surface().pixels, frame0_px);
        mv.surface().pixels.clone()
    };
    run_until_var(&mut vm_r, b"$f2_blurred", 1.0)?;
    assert_ne!(
        vm_r.scene().unwrap().movie(b"mv").unwrap().surface().pixels,
        frame2_px
    );
    run_to_end(&mut vm_r)?;
    assert_eq!(vm_r.variables.get(b"$done"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm_r.scene().unwrap().movie(b"mv").unwrap().surface().pixels,
        frame2_px
    );
    Ok(())
}

#[test]
fn snapshot_preserves_filtered_image_mask_derived_textures_and_mid_reveal_text_filters(
) -> Result<()> {
    let tmp = tempdir()?;
    write_png(
        &tmp.path().join("cg/grad.png"),
        32,
        32,
        &make_gradient_rgba(32, 32, 40, 80, 140),
    )?;
    write_png(
        &tmp.path().join("cg/other.png"),
        32,
        32,
        &make_gradient_rgba(32, 32, 180, 60, 20),
    )?;

    std::fs::write(
        tmp.path().join("boot.nss"),
        b"\r\nchapter main {\r\n\
            CreateColor(\"bg\", 0, 0, 0, 800, 600, #101820);\r\n\
            CreateTexture(\"raw_grad\", 10, 400, 0, \"cg/grad.png\");\r\n\
            \r\n\
            // Filtered LoadImage / LoadColor / LoadClipImage + derived Texture / ClipTexture / SetImage / Mask\r\n\
            LoadImage(\"img\", \"cg/grad.png\");\r\n\
            SetTone(\"img\", Sepia);\r\n\
            SetShade(\"img\", LIGHT);\r\n\
            \r\n\
            LoadColor(\"col_img\", 16, 16, #3070C0);\r\n\
            SetTone(\"col_img\", NegaPosi);\r\n\
            \r\n\
            LoadClipImage(\"clip_img\", 4, 4, 16, 16, \"cg/grad.png\");\r\n\
            SetTone(\"clip_img\", Sepia);\r\n\
            SetTone(\"clip_img\", NegaPosi);\r\n\
            \r\n\
            CreateTexture(\"derived_tex\", 10, 0, 0, \"img\");\r\n\
            CreateTexture(\"derived_tex_extra\", 10, 40, 0, \"img\");\r\n\
            SetTone(\"derived_tex_extra\", NegaPosi);\r\n\
            CreateClipTexture(\"derived_clip\", 10, 80, 0, 4, 4, 16, 16, \"img\");\r\n\
            CreateTexture(\"swapped_tex\", 10, 120, 0, \"cg/other.png\");\r\n\
            SetImage(\"swapped_tex\", \"img\");\r\n\
            CreateTexture(\"from_col\", 10, 160, 0, \"col_img\");\r\n\
            CreateTexture(\"from_clip_img\", 10, 200, 0, \"clip_img\");\r\n\
            \r\n\
            CreateMask(\"msk_filtered\", 10, 240, 0, \"cg/grad.png\", true);\r\n\
            SetTone(\"msk_filtered\", Sepia);\r\n\
            SetShade(\"msk_filtered\", LIGHT);\r\n\
            CreateTexture(\"msk_filtered/child\", 11, 0, 0, \"cg/other.png\");\r\n\
            \r\n\
            CreateMask(\"msk_derived\", 10, 280, 0, \"img\", true);\r\n\
            CreateTexture(\"msk_derived/child\", 11, 0, 0, \"cg/other.png\");\r\n\
            \r\n\
            // Text mid-reveal, interleaved, triple-NegaPosi across glyphs, and page_clear filters\r\n\
            SetFont(\"MS Gothic\", 20, #E09040, #204080, 500, AROUND);\r\n\
            SetBaseTextInterval(100);\r\n\
            \r\n\
            // Reference unfiltered ABCDE and post-reveal NegaPosi ABCDE\r\n\
            CreateText(\"txt_plain\", 20, 0, 80, 240, 64, \"ABCDE\");\r\n\
            Request(\"txt_plain\", PushText);\r\n\
            Request(\"txt_plain\", Enter);\r\n\
            WaitText(\"txt_plain\", null);\r\n\
            \r\n\
            CreateText(\"txt_post_neg\", 20, 0, 150, 240, 64, \"ABCDE\");\r\n\
            Request(\"txt_post_neg\", PushText);\r\n\
            Request(\"txt_post_neg\", Enter);\r\n\
            WaitText(\"txt_post_neg\", null);\r\n\
            SetTone(\"txt_post_neg\", NegaPosi);\r\n\
            \r\n\
            // Pre-reveal SetTone(NegaPosi): background turns [255,255,255,0], glyphs blit unfiltered!\r\n\
            CreateText(\"txt_pre\", 20, 0, 220, 240, 64, \"ABCDE\");\r\n\
            SetTone(\"txt_pre\", NegaPosi);\r\n\
            Request(\"txt_pre\", PushText);\r\n\
            Request(\"txt_pre\", Enter);\r\n\
            WaitText(\"txt_pre\", null);\r\n\
            \r\n\
            // Interleaved: reveal AB -> Sepia -> reveal CD -> LIGHT -> reveal E\r\n\
            CreateText(\"txt_inter\", 20, 0, 290, 240, 64, \"ABCDE\");\r\n\
            Request(\"txt_inter\", Enter);\r\n\
            Wait(250);\r\n\
            SetTone(\"txt_inter\", Sepia);\r\n\
            Wait(200);\r\n\
            SetShade(\"txt_inter\", LIGHT);\r\n\
            WaitText(\"txt_inter\", null);\r\n\
            \r\n\
            // Triple NegaPosi split across a glyph blit: NegaPosi(slot 0) -> reveal A -> NegaPosi x2(slot 1)\r\n\
            CreateText(\"txt_split_neg\", 20, 0, 360, 240, 64, \"ABC\");\r\n\
            SetTone(\"txt_split_neg\", NegaPosi);\r\n\
            Request(\"txt_split_neg\", Enter);\r\n\
            Wait(150);\r\n\
            SetTone(\"txt_split_neg\", NegaPosi);\r\n\
            SetTone(\"txt_split_neg\", NegaPosi);\r\n\
            WaitText(\"txt_split_neg\", null);\r\n\
            \r\n\
            // Multi-page LoadText: Sepia on page 1 -> blank line page_clear -> page 2 unfiltered\r\n\
            CreateWindow(\"box\", 30, 300, 100, 300, 120, false);\r\n\
<PRE box>\r\n\
[text001]\r\n\
AAA{ SetTone(\"@text001\", Sepia); }X\r\n\
\r\n\
BBB\r\n\
</PRE>\r\n\
            LoadText(\"main\", \"box\", \"text001\", 300, 120, 0, 28);\r\n\
            Request(\"@text001\", PushText);\r\n\
            Request(\"@text001\", Enter);\r\n\
            WaitText(\"@text001\", null);\r\n\
            $snap_ready = 1;\r\n\
            \r\n\
            // COW check: NULL/NONSHADE on derived_tex keeps img's Sepia+LIGHT; on derived_tex_extra\r\n\
            // undoes only its own NegaPosi; clearing img lets a new texture see unfiltered grad.png.\r\n\
            SetTone(\"derived_tex\", NULL);\r\n\
            SetShade(\"derived_tex\", NONSHADE);\r\n\
            SetTone(\"derived_tex_extra\", NULL);\r\n\
            SetTone(\"msk_derived\", NULL);\r\n\
            SetShade(\"msk_derived\", NONSHADE);\r\n\
            SetTone(\"img\", NULL);\r\n\
            SetShade(\"img\", NONSHADE);\r\n\
            CreateTexture(\"after_img_clear\", 10, 320, 0, \"img\");\r\n\
            \r\n\
            // Clear Text filters after restore -> recovers unfiltered glyphs!\r\n\
            SetTone(\"txt_pre\", NULL);\r\n\
            SetTone(\"txt_inter\", NULL);\r\n\
            SetShade(\"txt_inter\", NONSHADE);\r\n\
            SetShade(\"@text001\", NONSHADE);\r\n\
            $after_page2_nonshade = 1;\r\n\
            SetTone(\"@text001\", NULL);\r\n\
            $done = 1;\r\n\
        }\r\n",
    )?;

    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);

    // Run until `$snap_ready == 1`, confirming the blank-line page break in `[text001]`.
    for _ in 0..50_000 {
        if vm.variables.get(b"$snap_ready") == Some(&Value::Number(1.0)) {
            break;
        }
        match vm.step()? {
            Some(_) => {}
            None => {
                if vm.waiting_for_text_input() {
                    vm.confirm();
                } else if let Some(deadline) = vm.next_deadline() {
                    vm.advance_to(deadline)?;
                } else {
                    break;
                }
            }
        }
    }
    assert_eq!(vm.variables.get(b"$snap_ready"), Some(&Value::Number(1.0)));

    let (
        raw_grad_px,
        derived_tex_px,
        derived_tex_extra_px,
        derived_clip_px,
        swapped_tex_px,
        from_col_px,
        from_clip_img_px,
        txt_plain_px,
        txt_pre_px,
        txt_inter_px,
        txt_split_neg_px,
        page2_px,
    ) = {
        let s = vm.scene().unwrap();
        let raw_grad = s.texture(b"raw_grad").unwrap().surface.pixels.clone();
        let derived_tex = s.texture(b"derived_tex").unwrap().surface.pixels.clone();
        let derived_tex_extra = s
            .texture(b"derived_tex_extra")
            .unwrap()
            .surface
            .pixels
            .clone();
        let derived_clip = s.texture(b"derived_clip").unwrap().surface.pixels.clone();
        let swapped_tex = s.texture(b"swapped_tex").unwrap().surface.pixels.clone();
        let from_col = s.texture(b"from_col").unwrap().surface.pixels.clone();
        let from_clip_img = s.texture(b"from_clip_img").unwrap().surface.pixels.clone();
        let txt_plain = s.text(b"txt_plain").unwrap().surface.pixels.clone();
        let txt_post_neg = s.text(b"txt_post_neg").unwrap().surface.pixels.clone();
        let txt_pre = s.text(b"txt_pre").unwrap().surface.pixels.clone();
        let txt_inter = s.text(b"txt_inter").unwrap().surface.pixels.clone();
        let txt_split_neg = s.text(b"txt_split_neg").unwrap().surface.pixels.clone();
        let page2 = s.text(b"@text001").unwrap().surface.pixels.clone();

        assert_ne!(derived_tex, raw_grad);
        assert_eq!(swapped_tex, derived_tex);
        assert_ne!(derived_tex_extra, derived_tex);
        assert_ne!(
            txt_pre, txt_post_neg,
            "pre-reveal SetTone must differ from post-reveal SetTone"
        );
        assert_ne!(txt_inter, txt_plain);
        // Page 2 background pixel (0, 0) must be transparent [0, 0, 0, 0] (NOT Sepia [0, 30, 30, 0]).
        assert_eq!(&page2[..4], &[0, 0, 0, 0]);
        assert_eq!(s.text(b"@text001").unwrap().tone(), Some(ToneKind::Sepia));

        (
            raw_grad,
            derived_tex,
            derived_tex_extra,
            derived_clip,
            swapped_tex,
            from_col,
            from_clip_img,
            txt_plain,
            txt_pre,
            txt_inter,
            txt_split_neg,
            page2,
        )
    };

    let mut frame_before = vec![0u8; FRAME_BYTES];
    compose_cpu(0xff000000, &vm.scene().unwrap().layers(), &mut frame_before)?;

    let snap = vm.save_snapshot()?;
    let json = snap.to_json_bytes()?;
    let decoded = Snapshot::from_json_bytes(&json)?;

    // Restore into a fresh VM and verify bit-for-bit equality across ALL derived textures, masks, and mid-reveal texts!
    let vfs_r = Vfs::mount(tmp.path())?;
    let mut vm_r = Vm::with_vfs(&ctx, vfs_r);
    vm_r.restore_snapshot(&decoded)?;
    {
        let s = vm_r.scene().unwrap();
        assert_eq!(
            s.texture(b"derived_tex").unwrap().surface.pixels,
            derived_tex_px
        );
        assert_eq!(
            s.texture(b"derived_tex_extra").unwrap().surface.pixels,
            derived_tex_extra_px
        );
        assert_eq!(
            s.texture(b"derived_clip").unwrap().surface.pixels,
            derived_clip_px
        );
        assert_eq!(
            s.texture(b"swapped_tex").unwrap().surface.pixels,
            swapped_tex_px
        );
        assert_eq!(s.texture(b"from_col").unwrap().surface.pixels, from_col_px);
        assert_eq!(
            s.texture(b"from_clip_img").unwrap().surface.pixels,
            from_clip_img_px
        );
        assert_eq!(s.text(b"txt_pre").unwrap().surface.pixels, txt_pre_px);
        assert_eq!(s.text(b"txt_inter").unwrap().surface.pixels, txt_inter_px);
        assert_eq!(
            s.text(b"txt_split_neg").unwrap().surface.pixels,
            txt_split_neg_px
        );
        assert_eq!(s.text(b"@text001").unwrap().surface.pixels, page2_px);
    }
    let mut frame_after = vec![0u8; FRAME_BYTES];
    compose_cpu(
        0xff000000,
        &vm_r.scene().unwrap().layers(),
        &mut frame_after,
    )?;
    assert_eq!(
        frame_before, frame_after,
        "full frame including filtered masks, derived textures, and mid-reveal texts must match bit-for-bit"
    );

    // Run both live and restored VMs forward through COW clears & page2 NONSHADE to verify parity!
    run_until_var(&mut vm, b"$after_page2_nonshade", 1.0)?;
    run_until_var(&mut vm_r, b"$after_page2_nonshade", 1.0)?;
    {
        let live_s = vm.scene().unwrap();
        let rest_s = vm_r.scene().unwrap();
        assert_eq!(
            rest_s.texture(b"derived_tex").unwrap().surface.pixels,
            derived_tex_px,
            "SetTone(NULL)/SetShade(NONSHADE) on derived texture must not undo source LoadImage filters"
        );
        assert_eq!(
            rest_s.texture(b"derived_tex_extra").unwrap().surface.pixels,
            derived_tex_px,
            "SetTone(NULL) on derived_tex_extra must recover LoadImage's filtered base pixels"
        );
        assert_eq!(
            rest_s.texture(b"after_img_clear").unwrap().surface.pixels,
            raw_grad_px,
            "clearing filters on LoadImage must let subsequent textures use unfiltered pixels"
        );
        assert_eq!(
            rest_s.text(b"txt_pre").unwrap().surface.pixels,
            txt_plain_px
        );
        assert_eq!(
            rest_s.text(b"txt_inter").unwrap().surface.pixels,
            txt_plain_px
        );
        // SetShade(NONSHADE) on @text001 reapplies surviving Sepia to page 2, matching live!
        assert_eq!(
            rest_s.text(b"@text001").unwrap().surface.pixels,
            live_s.text(b"@text001").unwrap().surface.pixels
        );
        assert_eq!(
            &rest_s.text(b"@text001").unwrap().surface.pixels[..4],
            &[0, 30, 30, 0]
        );
    }

    run_to_end(&mut vm_r)?;
    assert_eq!(vm_r.variables.get(b"$done"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm_r.scene()
            .unwrap()
            .text(b"@text001")
            .unwrap()
            .surface
            .pixels,
        page2_px
    );

    // Untrusted JSON validation for `filter_op_slots`: length mismatch, non-monotonic, out-of-range.
    for (label, bad_slots) in [
        ("length mismatch", serde_json::json!([0, 1, 2])),
        ("non-monotonic", serde_json::json!([4, 2])),
        ("out-of-range", serde_json::json!([0, 999])),
    ] {
        let mut tampered: serde_json::Value = serde_json::from_slice(&json)?;
        for obj in tampered["scene"]["objects"].as_array_mut().unwrap() {
            if obj["node"]["name"] == "txt_inter" {
                obj["payload"]["filter_op_slots"] = bad_slots;
                break;
            }
        }
        let bad_snap = Snapshot::from_json_bytes(&serde_json::to_vec(&tampered)?)?;
        let vfs_bad = Vfs::mount(tmp.path())?;
        let mut vm_bad = Vm::with_vfs(&ctx, vfs_bad);
        assert!(
            vm_bad.restore_snapshot(&bad_snap).is_err(),
            "malformed text filter_op_slots ({label}) must be rejected during snapshot restore"
        );
    }
    Ok(())
}
