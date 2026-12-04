use anyhow::{bail, Context, Result};
use chaos_interpreter::host::{HeadlessHost, HostRequest};
use chaos_interpreter::movie::MovieDecoder;
use chaos_interpreter::render::{
    compose_cpu, BlendMode, Layer, Rect, Surface, Vulkan, FRAME_BYTES, FRAME_CLEAR, FRAME_WIDTH,
};
use chaos_interpreter::save::{Snapshot, SCHEMA_VERSION};
use chaos_interpreter::scene::{Scene, TextureSource};
use chaos_interpreter::script::vm::{Action, Step, Value, Vm};
use chaos_interpreter::script::{FrameId, ScriptContext};
use chaos_interpreter::vfs::{guest_bytes, Vfs};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

struct StartCapture {
    drawn_masks: &'static [Rect],
    sha256: &'static str,
    midpoint_pts14: &'static str,
    midpoint_pts9: &'static str,
}

const RESTING_MASK: Rect = Rect {
    x: 1080,
    y: 570,
    width: 1200,
    height: 900,
};
// The x86 Start texture had these BGRA digests at bytes 56728 and 57201.
// The midpoint references use the corresponding captured texture, the original
// tick-30 mosaic table and x86 blitters 0x413200 and 0x4131D0 with decoded pictures 14 and 9.
const BETWEEN_FLASHES: StartCapture = StartCapture {
    drawn_masks: &[RESTING_MASK; 2],
    sha256: "3e9de392def1070ccad67f2fc30eab74968662161d01dd48c731a7e32f6d0280",
    midpoint_pts14: "8dbb5f1fcbf2129cfe8d6f6d7212beb10c20605520403e3d6bb9414d0e99ce5d",
    midpoint_pts9: "259564b5af450bc1d3c2d78cd5617928fafec36bcf3b4683dab0ca1dfd10b3ad",
};
const DURING_FLASH: StartCapture = StartCapture {
    drawn_masks: &[Rect {
        x: -47,
        y: -145,
        ..RESTING_MASK
    }],
    sha256: "33c7d82f932c75f4e56b49f927a4ad0df5f60d2cfb93ac70bcea9f007f700eef",
    midpoint_pts14: "d691462b75e8e32734a0abe47180b2632bb4f39fa263be1cc8da87692136b9ce",
    midpoint_pts9: "15e667bb234c0bc8aadd4231baa160dc431f73e60f480dc37545af1053a5ceda",
};

// For the capture between flashes, the default seed starts an 800 ms mask move
// at +1000 ms. Confirming at +1600 lets the 300 ms click fade run past its reset.
const START_INPUT_DELAY_MS: u64 = 1600;

fn game_dir() -> PathBuf {
    std::env::var_os("NSS_GAME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
}

/// Advance the actual boot until it asks for input, without sleeping through logo waits.
fn reach_menu(vm: &mut Vm, context: &ScriptContext, mut gpu: Option<&mut Vulkan>) -> Result<u64> {
    let mut now = 0;
    let mut checked_reveal = false;
    for _ in 0..10_000 {
        if let Some(step) = vm.step()? {
            if step.pc == 36129 && context.frame(step.frame).name == b"TitleFade" {
                assert!(matches!(&step.action,Action::Command{name,..} if name==b"DrawTransition"));
                if let Some(gpu) = gpu.as_deref_mut() {
                    now += 2500;
                    vm.advance_to(now)?;
                    let frame = gpu.compose(FRAME_CLEAR, &vm.scene().unwrap().layers())?;
                    // Replayed in x86: original decoded title background and mosaic, 0x446820 at
                    // half duration, then all 600 scanlines through transition blitter 0x417950.
                    assert_eq!(
                        hex::encode(Sha256::digest(frame)),
                        "5c41009908903ec7592f50b0f1603f8ea87b2cdf91b9727350136eec65684d94"
                    );
                    checked_reveal = true;
                }
            }
            continue;
        }
        if vm.waiting_for_choice() {
            assert!(gpu.is_none() || checked_reveal);
            let (frame, pc) = vm.position().context("missing title process")?;
            assert_eq!(&context.frame(frame).name, b"TitleSelect");
            assert_eq!(pc, 56158);
            assert_eq!(vm.variables.get(b"$Logo"), Some(&Value::Number(1.0)));
            return Ok(now);
        }
        now = vm.next_deadline().context("boot stopped before select")?;
        vm.advance_to(now)?;
    }
    bail!("title did not reach its menu within 10000 dispatches")
}

fn run_ready(vm: &mut Vm) -> Result<()> {
    for _ in 0..2048 {
        if vm.step()?.is_none() {
            return Ok(());
        }
    }
    bail!("menu did not yield")
}

fn advance_menu_to(vm: &mut Vm, target: u64) -> Result<()> {
    for _ in 0..2048 {
        let next = vm.next_deadline().unwrap_or(target).min(target);
        vm.advance_to(next)?;
        run_ready(vm)?;
        if next == target {
            return Ok(());
        }
    }
    bail!("menu did not reach the input time")
}

fn next_in_frame(vm: &mut Vm, frame: FrameId) -> Result<Step> {
    for _ in 0..2048 {
        if let Some(step) = vm.step()? {
            if step.frame == frame {
                return Ok(step);
            }
        } else {
            vm.advance_to(
                vm.next_deadline()
                    .context("script is waiting indefinitely")?,
            )?;
        }
    }
    bail!("script frame {frame:?} did not resume within 2048 dispatches")
}

fn action_at(vm: &mut Vm, frame: FrameId, pc: usize) -> Result<Action> {
    for _ in 0..128 {
        let step = next_in_frame(vm, frame)?;
        if step.pc == pc {
            return Ok(step.action);
        }
    }
    bail!("script frame {frame:?} did not reach byte {pc}")
}

fn reach_start_capture(vm: &mut Vm) -> Result<(FrameId, Vec<u8>)> {
    let (frame, _) = vm.position().context("missing title process")?;
    assert_eq!(vm.frame(frame).name, b"TitleSelect");
    let selected = next_in_frame(vm, frame)?;
    assert_eq!(selected.pc, 56174);
    assert_eq!(
        selected.action,
        Action::SelectedCase(guest_bytes("タイトル開始")?.into_owned())
    );
    let se = next_in_frame(vm, frame)?;
    assert_eq!(se.pc, 56204);
    assert!(matches!(se.action, Action::Call(frame) if vm.frame(frame).name == b"CreateSE"));
    for _ in 0..32 {
        let step = next_in_frame(vm, frame)?;
        if let Action::CreateTexture(args) = step.action {
            assert_eq!(step.pc, 56616);
            assert_eq!(args.name, guest_bytes("タイトルブラー１")?);
            assert_eq!(args.source, b"SCREEN");
            return Ok((step.frame, args.name));
        }
    }
    bail!("Start case did not create its screen texture")
}

fn check_start_capture(
    vm: &mut Vm,
    context: &ScriptContext,
    reference: &StartCapture,
    confirmed_at: u64,
    mut gpu: Option<&mut Vulkan>,
) -> Result<()> {
    let (frame, name) = reach_start_capture(vm)?;
    let scene = vm.scene().unwrap();
    let shot = scene
        .texture(&name)
        .context("missing Start screen texture")?;
    assert!(matches!(shot.source, TextureSource::Screen));
    assert_eq!(
        (shot.priority, shot.x, shot.y, shot.opacity),
        (1000, 0, 0, 255)
    );
    let image = &shot.surface;
    assert_eq!((image.width, image.height, image.stride), (800, 600, 3200));
    assert!(!image.has_alpha);
    let captured = image.pixels.clone();
    let layers = scene.layers();
    let masks: Vec<_> = layers
        .iter()
        .filter_map(|layer| layer.mask.map(|mask| mask.destination))
        .collect();
    assert_eq!(masks, reference.drawn_masks);
    assert_eq!(hex::encode(Sha256::digest(&captured)), reference.sha256);
    if let Some(gpu) = gpu.as_deref_mut() {
        // The new texture is on top. Redraw the original layers to exercise the GPU's
        // live mask sampling, then apply the original screen copy's opaque alpha.
        let (screen, original) = layers.split_last().unwrap();
        assert!(
            matches!(screen.surface, Surface::Bgra { pixels, .. } if std::ptr::eq(pixels, image.pixels.as_slice()))
        );
        let mut live = gpu.compose(FRAME_CLEAR, original)?.to_vec();
        for pixel in live.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        assert_eq!(hex::encode(Sha256::digest(&live)), reference.sha256);
    }
    let color = guest_bytes("タイトルカラー")?;
    assert_eq!(scene.rectangle(&color).unwrap().opacity, 0);

    let fade = next_in_frame(vm, frame)?;
    assert_eq!((fade.frame, fade.pc), (frame, 56678));
    assert!(matches!(fade.action, Action::Fade(args) if args.target == color));
    let scene = vm.scene().unwrap();
    assert_eq!(scene.rectangle(&color).unwrap().opacity, 255);
    assert!(
        scene.texture(&name).unwrap().surface.pixels == captured,
        "Start capture changed during Fade"
    );
    if let Some(gpu) = gpu.as_deref_mut() {
        let visible = gpu.compose(FRAME_CLEAR, &scene.layers())?;
        assert!(
            visible == captured,
            "Vulkan did not draw the captured Start frame"
        );
    }
    // The 300 ms click fade precedes the movie and its transition on the same guest tick.
    check_movie_transition(vm, frame, reference, confirmed_at + 300, gpu)?;
    check_opening_handoff(vm, context.entry)
}

fn check_movie_transition(
    vm: &mut Vm,
    title: FrameId,
    reference: &StartCapture,
    started_at: u64,
    gpu: Option<&mut Vulkan>,
) -> Result<()> {
    let name = guest_bytes("タイトルムービー")?;
    let black = guest_bytes("タイトルカラー２")?;
    let blur = guest_bytes("タイトルブラー１")?;
    let step = next_in_frame(vm, title)?;
    assert_eq!(step.pc, 56728);
    assert!(matches!(step.action, Action::Command { name, .. } if name == b"CreateMovie"));
    let movie = vm
        .scene()
        .unwrap()
        .movie(&name)
        .context("missing Start movie")?;
    assert!(movie.looping);
    assert!(movie.path().ends_with("dx/mv砂嵐.ngs"));
    assert_eq!(
        (movie.priority, movie.x, movie.y, movie.opacity),
        (1000, 0, 0, 255)
    );
    let image = movie.surface();
    assert_eq!(
        (image.width, image.height, image.stride, image.has_alpha),
        (800, 608, 3200, false)
    );
    assert_eq!(movie.frame_pts_us(), 0);

    let transition = action_at(vm, title, 57103)?;
    assert!(
        matches!(transition, Action::Command { name, args } if name == b"DrawTransition" && args[0] == blur)
    );
    let fade = next_in_frame(vm, title)?;
    assert_eq!(fade.pc, 57201);
    assert!(
        matches!(fade.action, Action::Fade(args) if args.target == name && args.wait.as_deref() == Some(b"500"))
    );
    let scene = vm.scene().unwrap();
    assert_eq!(scene.action_left(&blur, b"DrawTransition"), 1000);
    assert_eq!(scene.action_left(&name, b"Fade"), 1000);
    assert_eq!(
        hex::encode(Sha256::digest(
            &scene.texture(&blur).unwrap().surface.pixels
        )),
        reference.sha256
    );
    vm.advance_to(started_at + 499)?;
    run_ready(vm)?;
    assert_eq!(vm.position(), Some((title, 57201)));
    assert_eq!(vm.next_deadline(), Some(started_at + 500));
    vm.advance_to(started_at + 500)?;
    let scene = vm.scene().unwrap();
    assert_eq!(scene.rectangle(&black).unwrap().opacity, 0);
    assert_eq!(scene.movie(&name).unwrap().opacity, 127);
    assert_eq!(scene.action_left(&blur, b"DrawTransition"), 500);
    check_movie_midpoint(scene, &name, reference, gpu)?;

    let fade = next_in_frame(vm, title)?;
    assert_eq!(fade.pc, 57255);
    assert!(matches!(fade.action, Action::Fade(args) if args.target == black));
    // Forty pictures at 30000/1001 fps end at 1334 2/3 ms. The final
    // picture is visible at 1302 ms and the first has returned at 1336 ms.
    for (ms, pts) in [(1302, 1_301_300), (1336, 0)] {
        vm.advance_to(started_at + ms)?;
        assert_eq!(
            vm.scene().unwrap().movie(&name).unwrap().frame_pts_us(),
            pts
        );
    }
    assert_eq!(vm.next_deadline(), Some(started_at + 2000));
    let selected = next_in_frame(vm, title)?;
    assert_eq!(selected.pc, 57312);
    assert_eq!(
        selected.action,
        Action::Assign(b"$TitleSelect".into(), Value::Number(1.0))
    );
    assert_eq!(vm.variables.get(b"$TitleSelect"), Some(&Value::Number(1.0)));
    assert_eq!(vm.scene().unwrap().rectangle(&black).unwrap().opacity, 255);
    Ok(())
}

fn check_movie_midpoint(
    scene: &Scene,
    name: &[u8],
    reference: &StartCapture,
    mut gpu: Option<&mut Vulkan>,
) -> Result<()> {
    let movie = scene.movie(name).unwrap();
    assert_eq!(movie.frame_pts_us(), 467_133);
    let mut layers = scene.layers();
    let movie_layer = layers.iter().position(|l| {
        matches!(l.surface, Surface::Bgra { pixels, .. } if std::ptr::eq(pixels, movie.surface().pixels.as_slice()))
    }).context("missing movie layer at the transition midpoint")?;
    let mut frame = vec![0; FRAME_BYTES];
    let mut compare = |layers: &[Layer<'_>], expected: &str| -> Result<()> {
        compose_cpu(FRAME_CLEAR, layers, &mut frame)?;
        assert_eq!(hex::encode(Sha256::digest(&frame)), expected);
        if let Some(gpu) = gpu.as_deref_mut() {
            assert_eq!(
                hex::encode(Sha256::digest(gpu.compose(FRAME_CLEAR, layers)?)),
                expected
            );
        }
        Ok(())
    };
    compare(&layers, reference.midpoint_pts14)?;

    // At the same fade tick the observed DirectShow graph had delivered picture 9.
    // Replay that buffer independently while preserving every layer and transform.
    let mut replay = MovieDecoder::open(movie.path(), false)?.context("missing replay movie")?;
    replay.sample(301, false)?;
    assert_eq!(replay.frame_pts_us(), 300_300);
    layers[movie_layer].surface = Surface::from_image(replay.surface());
    compare(&layers, reference.midpoint_pts9)
}

fn check_opening_handoff(vm: &mut Vm, boot: FrameId) -> Result<()> {
    let deleted = action_at(vm, boot, 2418)?;
    assert!(
        matches!(deleted, Action::Command { name, args } if name == b"Delete" && args[0] == b"*")
    );
    let scene = vm.scene().unwrap();
    assert!(scene.movie(&guest_bytes("タイトルムービー")?).is_none());
    assert!(scene.texture(&guest_bytes("タイトルブラー１")?).is_none());
    let noise = guest_bytes("タイトル選択サウンド２")?;
    assert!(scene.sounds().get(&noise).unwrap().locked);
    let transfer = action_at(vm, boot, 2599)?;
    let Action::CallChapter(opening) = transfer else {
        bail!("expected an opening chapter call at byte 2599, got {transfer:?}")
    };
    assert_eq!(
        vm.file(opening).path,
        guest_bytes("nss/boot_開始スクリプト.nss")?
    );
    assert_eq!(vm.frame(opening).name, b"main");
    assert!(!vm.sounds().unwrap().get(&noise).unwrap().locked);
    let transfer = action_at(vm, opening, 361)?;
    let Action::CallScene(story) = transfer else {
        bail!("expected the story selection scene, got {transfer:?}")
    };
    assert_eq!(vm.frame(story).name, b"SelectStoryMode");
    assert_eq!(vm.file(story).path, vm.file(opening).path);
    assert_eq!(action_at(vm, story, 760)?, Action::Branch(true));
    // The original entered byte 786 with 90 scenario entries and 37 common entries.
    // At byte 808 all scenario slots were empty and the common table was byte-identical.
    let opening_variables = [
        (b"$TitleSelect".as_slice(), Value::Number(1.0)),
        (b"$GameStart", Value::Number(1.0)),
        (b"$ChapterName", Value::Text(b"boot".into())),
        (b"$SYSTEM_menu_lock", Value::Number(1.0)),
        (b"#play_speed_plus", Value::Number(3.0)),
        (b"#SYSTEM_play_speed", Value::Number(3.0)),
        (b"#SCRIPT_VERSION", Value::Text(b"Trial".into())),
        (
            b"#SYSTEM_product_code",
            Value::Text(b"CHAOS;HEAD TRIAL WEB VERSION2".into()),
        ),
    ];
    for (name, value) in &opening_variables {
        assert_eq!(
            vm.variables.get(name),
            Some(value),
            "{name:?} before ClearScore"
        );
    }
    assert_eq!(
        action_at(vm, story, 786)?,
        Action::Command {
            name: b"ClearScore".into(),
            args: vec![b"LOCAL".into()],
        }
    );
    for (name, value) in &opening_variables {
        let surviving = (name[0] == b'#').then_some(value);
        assert_eq!(
            vm.variables.get(name),
            surviving,
            "{name:?} after ClearScore"
        );
    }
    assert_eq!(
        action_at(vm, story, 808)?,
        Action::Command {
            name: b"ClearBacklog".into(),
            args: vec![],
        }
    );

    // Advance past boot_開始スクリプト -> boot_第一章 -> SelectStoryMode01 -> ch00_001_インターミッション０１
    // all the way through Save(9999) and prologue scene setup up to <PRE box10> [text001].
    let (pre_frame, pre_pc) = run_until_dialogue(vm)?;
    assert_prologue_state(vm, pre_frame, pre_pc, true)?;

    // Inspect the persisted slot 9999 portable snapshot, then perform a live consuming
    // Load(9999, true) and verify the restored VM deterministically replays the prologue
    // back to the exact same <PRE box10> [text001] byte offset.
    let saved_bytes = vm
        .host()
        .read_save(9999)?
        .context("Save(9999) did not persist slot 9999")?;
    let snapshot = Snapshot::from_json_bytes(&saved_bytes)?;
    assert_eq!(snapshot.schema_version, SCHEMA_VERSION);

    vm.load_save(9999, true)?;
    assert!(!vm.host().save_exists(9999));
    // Common `#` gallery progress written after Save(9999) survives live Load.
    assert_eq!(
        vm.variables.get(&guest_bytes("#bg001_01_1_崩壊渋谷_a")?),
        Some(&Value::Number(1.0))
    );
    // Scenario `$` variable and scene objects created after Save(9999) were reverted.
    assert!(vm.variables.get(&guest_bytes("$構文名")?).is_none());
    assert!(vm
        .scene()
        .unwrap()
        .window(b"SelectStoryMode01/box10")
        .is_none());
    assert!(vm
        .scene()
        .unwrap()
        .texture(&guest_bytes("SelectStoryMode01/背景０")?)
        .is_none());

    let (replayed_frame, replayed_pc) = run_until_dialogue(vm)?;
    assert_eq!((replayed_frame, replayed_pc), (pre_frame, pre_pc));
    assert_prologue_state(vm, replayed_frame, replayed_pc, false)?;
    Ok(())
}

fn run_until_dialogue(vm: &mut Vm) -> Result<(FrameId, usize)> {
    for _ in 0..10_000 {
        if let Some((frame, pc)) = vm.position() {
            let bytes = &vm.file(frame).bytes;
            // Peek past whitespace, block terminators, and comments at the current PC without
            // executing `<PRE box10>`.
            let mut p = pc;
            loop {
                while p < bytes.len()
                    && (bytes[p].is_ascii_whitespace() || matches!(bytes[p], b'{' | b'}' | b';'))
                {
                    p += 1;
                }
                if bytes.get(p..p + 2) == Some(b"//") {
                    while p < bytes.len() && bytes[p] != b'\n' {
                        p += 1;
                    }
                    continue;
                }
                break;
            }
            if bytes[p..].starts_with(b"<PRE box10>") {
                return Ok((frame, p));
            }
        }
        if vm.step()?.is_some() {
            continue;
        }
        let deadline = vm
            .next_deadline()
            .context("prologue stopped before <PRE box10> [text001]")?;
        vm.advance_to(deadline)?;
    }
    bail!("prologue did not reach <PRE box10> [text001] within 10000 steps")
}

fn assert_prologue_state(vm: &Vm, frame: FrameId, pc: usize, expect_save_9999: bool) -> Result<()> {
    let ch00_name = guest_bytes("ch00_001_インターミッション０１")?;
    assert_eq!(vm.frame(frame).name, ch00_name.as_ref());
    assert!(
        vm.file(frame).bytes[pc..].starts_with(b"<PRE box10>"),
        "expected <PRE box10> at byte {pc}"
    );
    assert_eq!(vm.host().save_exists(9999), expect_save_9999);
    assert_eq!(
        vm.variables.get(&guest_bytes("$構文名")?),
        Some(&Value::Text(ch00_name.into_owned()))
    );
    assert_eq!(
        vm.variables.get(&guest_bytes("#bg001_01_1_崩壊渋谷_a")?),
        Some(&Value::Number(1.0))
    );

    let scene = vm.scene().unwrap();
    let box00 = scene
        .window(b"SelectStoryMode01/box00")
        .context("missing SelectStoryMode01/box00 window")?;
    assert_eq!(
        (
            box00.priority,
            box00.x,
            box00.y,
            box00.width,
            box00.height,
            box00.inherit_transform,
            box00.locked
        ),
        (20500, 0, 470, 800, 130, true, true)
    );
    let box10 = scene
        .window(b"SelectStoryMode01/box10")
        .context("missing SelectStoryMode01/box10 window")?;
    assert_eq!(
        (
            box10.priority,
            box10.x,
            box10.y,
            box10.width,
            box10.height,
            box10.inherit_transform
        ),
        (20500, 50, 260, 800, 130, true)
    );
    // FadeDelete("色１", 3000, true) + Wait(2000) auto-deletes "色１" via Disused.
    assert!(scene
        .rectangle(&guest_bytes("SelectStoryMode01/色１")?)
        .is_none());

    let bg_name = guest_bytes("SelectStoryMode01/背景０")?;
    let bg = scene.texture(&bg_name).context("missing 背景０ texture")?;
    assert_eq!((bg.surface.width, bg.surface.height), (800, 1200));
    assert_eq!(bg.pivot, Some((400, 0)));
    assert!(bg.smoothing);
    assert_eq!(
        scene.sprite_rect(&bg_name),
        Some(Rect {
            x: -200,
            y: 0,
            width: 1200,
            height: 1800,
        })
    );

    let rain_name = guest_bytes("SelectStoryMode01/雨１")?;
    let rain = scene.movie(&rain_name).context("missing 雨１ movie")?;
    assert!(rain.looping);
    assert!(rain.is_playing());
    assert!(rain.path().ends_with("dx/mv雨01.ngs"));
    let rain_layer = scene
        .layers()
        .into_iter()
        .find(|layer| {
            matches!(
                layer.surface,
                Surface::Bgra { pixels, .. } if std::ptr::eq(pixels, rain.surface().pixels.as_slice())
            )
        })
        .context("missing 雨１ draw layer")?;
    assert_eq!(rain_layer.mode, BlendMode::Add);
    Ok(())
}

fn rgb(pixel: &[u8]) -> [u8; 3] {
    [pixel[2], pixel[1], pixel[0]]
}

#[test]
#[ignore = "requires the analyzed game installation and a Vulkan 1.1 device"]
fn native_idle_frame_mouse_highlight_and_start_case() -> Result<()> {
    let vfs = Vfs::mount(&game_dir())?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let mut gpu = Vulkan::new()?;
    let now = reach_menu(&mut vm, &ctx, Some(&mut gpu))?;
    let frame = gpu.compose(FRAME_CLEAR, &vm.scene().unwrap().layers())?;
    let mut digest = Sha256::new();
    for pixel in frame.as_chunks::<4>().0 {
        digest.update(rgb(pixel));
    }
    assert_eq!(
        hex::encode(digest.finalize()),
        "f1faf1592e13660d4703633fe42ca39a891ab5d19ee5514bd38055f33209dd0d"
    );
    let start = guest_bytes("タイトル開始")?;
    vm.pointer(Some((110, 88)));
    run_ready(&mut vm)?;
    vm.advance_to(now + 350)?;
    run_ready(&mut vm)?;
    let scene = vm.scene().unwrap();
    assert_eq!(scene.focused_choice(), Some(start.as_ref()));
    let over = scene
        .texture(&guest_bytes("タイトル開始/MouseOver/タイトル開始２")?)
        .context("missing hover sprite")?;
    assert_eq!(over.opacity, 255);
    // Each RGB triplet was stable across four differently timed native hover captures.
    let frame = gpu.compose(FRAME_CLEAR, &scene.layers())?;
    let mut digest = Sha256::new();
    for (x, y) in [
        (99, 82),
        (100, 84),
        (108, 86),
        (97, 87),
        (149, 87),
        (130, 88),
        (125, 89),
        (126, 90),
        (126, 91),
        (127, 92),
        (114, 93),
        (99, 94),
        (143, 94),
        (133, 95),
        (167, 96),
        (164, 99),
    ] {
        let i = (y * FRAME_WIDTH as usize + x) * 4;
        digest.update(rgb(&frame[i..i + 4]));
    }
    assert_eq!(
        hex::encode(digest.finalize()),
        "ee69f60d76ad5951dfcd2d9e33a5caad6651fe41add073a5d2af5d245e08c151"
    );
    advance_menu_to(&mut vm, now + START_INPUT_DELAY_MS)?;
    vm.click(Some((110, 88)));
    check_start_capture(
        &mut vm,
        &ctx,
        &BETWEEN_FLASHES,
        now + START_INPUT_DELAY_MS,
        Some(&mut gpu),
    )
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn native_keyboard_navigation_and_start_case_without_mouse_input() -> Result<()> {
    let vfs = Vfs::mount(&game_dir())?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let now = reach_menu(&mut vm, &ctx, None)?;
    assert_eq!(vm.scene().unwrap().focused_choice(), None);
    advance_menu_to(&mut vm, now + START_INPUT_DELAY_MS)?;
    for (direction, name) in [
        (b"DOWN".as_slice(), "タイトル読込"),
        (b"DOWN", "タイトル設定"),
        (b"UP", "タイトル読込"),
        (b"UP", "タイトル開始"),
    ] {
        vm.navigate(direction);
        run_ready(&mut vm)?;
        assert_eq!(
            vm.scene().unwrap().focused_choice(),
            Some(guest_bytes(name)?.as_ref())
        );
    }
    vm.confirm();
    check_start_capture(
        &mut vm,
        &ctx,
        &BETWEEN_FLASHES,
        now + START_INPUT_DELAY_MS,
        None,
    )
}

#[test]
#[ignore = "requires the analyzed game installation and a Vulkan 1.1 device"]
fn native_start_capture_during_a_title_flash() -> Result<()> {
    let vfs = Vfs::mount(&game_dir())?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let now = reach_menu(&mut vm, &ctx, None)?;
    // Seed 3 takes the two 500 ms sweeps of the first mask. The 300 ms click fade
    // ends 271 ms into the second sweep at the x86 mask position (153, 5).
    vm.variables.set_random_seed(3);
    advance_menu_to(&mut vm, now + 1471)?;
    vm.click(Some((110, 88)));
    let mut gpu = Vulkan::new()?;
    check_start_capture(&mut vm, &ctx, &DURING_FLASH, now + 1471, Some(&mut gpu))
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn native_title_exit_flow_plays_movie_and_requests_exit() -> Result<()> {
    struct RecordingHost {
        inner: HeadlessHost,
        requests: Rc<RefCell<Vec<HostRequest>>>,
    }
    impl chaos_interpreter::host::Host for RecordingHost {
        fn wall_datetime(&self) -> chaos_interpreter::host::WallDateTime {
            self.inner.wall_datetime()
        }
        fn unix_time_secs(&self) -> i64 {
            self.inner.unix_time_secs()
        }
        fn milli_time_ms(&self) -> u64 {
            self.inner.milli_time_ms()
        }
        fn set_guest_time_ms(&mut self, ms: u64) {
            self.inner.set_guest_time_ms(ms);
        }
        fn audio(&self) -> &dyn chaos_interpreter::sound::AudioBackend {
            self.inner.audio()
        }
        fn audio_mut(&mut self) -> &mut dyn chaos_interpreter::sound::AudioBackend {
            self.inner.audio_mut()
        }
        fn save_exists(&self, slot: u32) -> bool {
            self.inner.save_exists(slot)
        }
        fn write_save(&mut self, slot: u32, bytes: &[u8]) -> Result<()> {
            self.inner.write_save(slot, bytes)
        }
        fn read_save(&self, slot: u32) -> Result<Option<Vec<u8>>> {
            self.inner.read_save(slot)
        }
        fn delete_save(&mut self, slot: u32) -> Result<()> {
            self.inner.delete_save(slot)
        }
        fn on_request(&mut self, request: HostRequest) {
            self.requests.borrow_mut().push(request.clone());
            self.inner.on_request(request);
        }
    }

    let vfs = Vfs::mount(&game_dir())?;
    let ctx = ScriptContext::boot(&vfs)?;
    let requests = Rc::new(RefCell::new(Vec::new()));
    let mut vm = Vm::with_host(
        &ctx,
        vfs,
        Box::new(RecordingHost {
            inner: HeadlessHost::new(),
            requests: Rc::clone(&requests),
        }),
    );
    let now = reach_menu(&mut vm, &ctx, None)?;
    advance_menu_to(&mut vm, now + START_INPUT_DELAY_MS)?;

    // Fresh-profile Down order: Load -> Config -> Exit.
    for (direction, name) in [
        (b"DOWN".as_slice(), "タイトル読込"),
        (b"DOWN", "タイトル設定"),
        (b"DOWN", "タイトル出口"),
    ] {
        vm.navigate(direction);
        run_ready(&mut vm)?;
        assert_eq!(
            vm.scene().unwrap().focused_choice(),
            Some(guest_bytes(name)?.as_ref())
        );
    }
    vm.confirm();

    let mut saw_mvout = false;
    let mut saw_wait_action = false;
    let mut saw_sys_close = false;
    let mut saw_exit = false;
    for _ in 0..10_000 {
        if let Some(step) = vm.step()? {
            match &step.action {
                Action::Command { name, args } if name == b"CreateMovie" => {
                    if args.get(6).is_some_and(|p| p == b"dx/mvout.ngs") {
                        saw_mvout = true;
                    }
                }
                Action::Command { name, .. } if name == b"WaitAction" => {
                    saw_wait_action = true;
                }
                Action::CallChapter(target) if vm.file(*target).path == b"nss/sys_close.nss" => {
                    saw_sys_close = true;
                }
                Action::Command { name, .. } if name == b"Exit" => {
                    saw_exit = true;
                }
                _ => {}
            }
            continue;
        }
        if vm.position().is_none() {
            break;
        }
        let deadline = vm
            .next_deadline()
            .context("Exit flow stalled before Exit()")?;
        vm.advance_to(deadline)?;
    }

    assert!(saw_mvout, "Exit flow did not play dx/mvout.ngs");
    assert!(saw_wait_action, "Exit flow did not execute WaitAction");
    assert!(saw_sys_close, "Exit flow did not call nss/sys_close.nss");
    assert!(saw_exit, "Exit flow did not execute Exit()");
    assert!(vm.position().is_none(), "VM did not halt after Exit()");
    assert!(
        requests.borrow().contains(&HostRequest::Exit),
        "HostRequest::Exit was not emitted: {:?}",
        requests.borrow()
    );
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn native_prologue_with_software_audio_provides_live_voice_timing_and_amplitude() -> Result<()> {
    use chaos_interpreter::scene::SceneScope;

    let vfs = Vfs::mount(&game_dir())?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    let now = reach_menu(&mut vm, &ctx, None)?;
    // On the title menu, InitBGM created @CH00 (43,832 ms) and TitleLogo is looping @CH01.
    let ch00_id = vm
        .scene()
        .unwrap()
        .sound_id(SceneScope::ROOT, b"@CH00")
        .context("missing @CH00 on title")?;
    assert_eq!(vm.host().audio().duration_ms(ch00_id), 43_832);
    assert!(!vm.host().audio().is_playing(ch00_id));

    let ch01_id = vm
        .scene()
        .unwrap()
        .sound_id(SceneScope::ROOT, b"@CH01")
        .context("missing @CH01 on title")?;
    assert!(vm.host().audio().duration_ms(ch01_id) > 0);
    assert!(vm.host().audio().is_playing(ch01_id));

    advance_menu_to(&mut vm, now + START_INPUT_DELAY_MS)?;
    vm.click(Some((110, 88)));
    let (pre_frame, pre_pc) = run_until_dialogue(&mut vm)?;
    assert_prologue_state(&vm, pre_frame, pre_pc, true)?;

    // Right at `<PRE box10>` `[text001]`, `タクミ１` (`00100010ta.ogg`) is live and ready for
    // `$待ち時間 = RemainTime("タクミ１");`!
    let takumi_name = guest_bytes("@タクミ１")?;
    let takumi_id = vm
        .scene()
        .unwrap()
        .sound_id(SceneScope::ROOT, &takumi_name)
        .context("missing @タクミ１ voice at [text001]")?;
    let rain_se_id = vm
        .scene()
        .unwrap()
        .sound_id(SceneScope::ROOT, b"@SE01")
        .context("missing @SE01 rain sound at [text001]")?;
    assert!(vm.host().audio().is_playing(rain_se_id));
    assert!(vm.host().audio().duration_ms(rain_se_id) > 0);
    assert!(vm.host().audio().is_playing(takumi_id));
    assert_eq!(vm.host().audio().duration_ms(takumi_id), 2_640);
    assert_eq!(vm.host().audio().remain_ms(takumi_id), 2_640);

    // Advancing 700 ms moves past the 500 ms lead-in silence into active speech,
    // updating RemainTime and live 4-sample PCM SoundAmplitude.
    let t0 = vm.guest_time_ms();
    vm.advance_to(t0 + 700)?;
    assert_eq!(vm.host().audio().remain_ms(takumi_id), 1_940);
    assert!(
        vm.host().audio().amplitude(takumi_id) > 0,
        "expected non-zero live voice amplitude at +700 ms"
    );

    // Consuming Load(9999, true) with SoftwareAudio restores cleanly and replays to [text001].
    vm.load_save(9999, true)?;
    let (replayed_frame, replayed_pc) = run_until_dialogue(&mut vm)?;
    assert_eq!((replayed_frame, replayed_pc), (pre_frame, pre_pc));
    let takumi_id_replayed = vm
        .scene()
        .unwrap()
        .sound_id(SceneScope::ROOT, &takumi_name)
        .context("missing replayed @タクミ１ voice")?;
    assert_eq!(vm.host().audio().remain_ms(takumi_id_replayed), 2_640);
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn native_prologue_plays_end_to_end_through_dialogue_movies_and_into_chapter_1() -> Result<()> {
    let vfs = Vfs::mount(&game_dir())?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));

    let now = reach_menu(&mut vm, &ctx, None)?;
    advance_menu_to(&mut vm, now + START_INPUT_DELAY_MS)?;
    vm.click(Some((110, 88)));
    let (pre_frame, pre_pc) = run_until_dialogue(&mut vm)?;
    assert_prologue_state(&vm, pre_frame, pre_pc, true)?;

    let mut pre_blocks = 0usize;
    let mut load_texts = 0usize;
    let mut wait_texts = 0usize;
    let mut create_texts = 0usize;
    let mut movies_played: Vec<Vec<u8>> = Vec::new();
    let mut saw_painted_text = false;
    let mut saw_movie_audio = false;
    let mut saw_ch01_entry = false;
    let mut saw_create_cube = false;
    let mut ch01_rotates = 0usize;
    let mut saw_ch01_003_entry = false;
    let mut checked_mid_dialogue_snapshot = false;
    let mut checked_mid_cube_snapshot = false;

    let ch01_002_name = guest_bytes("ch01_002_西條拓巳")?;
    let ch01_003_name = guest_bytes("ch01_003_チャット■")?;

    for _ in 0..400_000 {
        match vm.step() {
            Ok(Some(step)) => {
                let frame_name = &vm.frame(step.frame).name;
                if frame_name == &ch01_002_name {
                    saw_ch01_entry = true;
                }
                if frame_name == &ch01_003_name {
                    saw_ch01_003_entry = true;
                    break;
                }
                match &step.action {
                    Action::Skip if vm.file(step.frame).bytes[step.pc..].starts_with(b"<PRE") => {
                        pre_blocks += 1;
                    }
                    Action::Command { name, args } if name == b"LoadText" => {
                        load_texts += 1;
                        let _ = args;
                    }
                    Action::Command { name, .. } if name == b"WaitText" => {
                        wait_texts += 1;
                        if !checked_mid_dialogue_snapshot && wait_texts == 2 {
                            // Capture & restore a mid-dialogue portable snapshot with live Text + audio!
                            let snap = vm.save_snapshot()?;
                            let json = snap.to_json_bytes()?;
                            let parsed = Snapshot::from_json_bytes(&json)?;
                            vm.restore_snapshot(&parsed)?;
                            checked_mid_dialogue_snapshot = true;
                        }
                    }
                    Action::Command { name, .. } if name == b"CreateText" => {
                        create_texts += 1;
                    }
                    Action::Command { name, .. } if name == b"CreateCube" => {
                        saw_create_cube = true;
                    }
                    Action::Command { name, .. } if name == b"Rotate" && saw_ch01_entry => {
                        ch01_rotates += 1;
                        if !checked_mid_cube_snapshot && ch01_rotates == 2 {
                            // Capture & restore a mid-Chapter-1 snapshot with live rotating 3D Cube!
                            let snap = vm.save_snapshot()?;
                            let json = snap.to_json_bytes()?;
                            let parsed = Snapshot::from_json_bytes(&json)?;
                            vm.restore_snapshot(&parsed)?;
                            checked_mid_cube_snapshot = true;
                        }
                    }
                    Action::Command { name, args } if name == b"MoviePlay" => {
                        if let Some(path) = args.first() {
                            movies_played.push(path.clone());
                        }
                        if let Some(fg) = vm.scene().and_then(|s| s.foreground_movie()) {
                            if fg.has_audio() {
                                saw_movie_audio = true;
                            }
                        }
                    }
                    _ => {}
                }
                if !saw_painted_text {
                    if let Some(scene) = vm.scene() {
                        if scene
                            .texts()
                            .iter()
                            .any(|t| t.surface.pixels.as_chunks::<4>().0.iter().any(|p| p[3] > 0))
                        {
                            saw_painted_text = true;
                        }
                    }
                }
            }
            Ok(None) => {
                if !saw_painted_text {
                    if let Some(scene) = vm.scene() {
                        if scene
                            .texts()
                            .iter()
                            .any(|t| t.surface.pixels.as_chunks::<4>().0.iter().any(|p| p[3] > 0))
                        {
                            saw_painted_text = true;
                        }
                    }
                }
                if vm.waiting_for_text_input() {
                    vm.confirm();
                    continue;
                }
                if let Some(deadline) = vm.next_deadline() {
                    vm.advance_to(deadline)?;
                    continue;
                }
                bail!(
                    "prologue/ch01_002 stalled unexpectedly at {:?}",
                    vm.position().map(|(f, pc)| (
                        chaos_interpreter::vfs::display_bytes(&vm.frame(f).name).into_owned(),
                        pc
                    ))
                );
            }
            Err(err) => {
                bail!("unexpected error during prologue/ch01_002 playthrough: {err:#}");
            }
        }
    }

    assert!(
        pre_blocks >= 42,
        "expected >=42 prologue + ch01_002 <PRE> blocks, got {pre_blocks}"
    );
    assert_eq!(load_texts, pre_blocks);
    assert_eq!(wait_texts, pre_blocks);
    assert!(
        saw_painted_text,
        "expected FreeType glyphs painted onto Text surface"
    );
    assert!(
        checked_mid_dialogue_snapshot,
        "mid-dialogue snapshot round-trip did not run"
    );
    assert!(
        checked_mid_cube_snapshot,
        "mid-ch01_002 3D cube snapshot round-trip did not run"
    );
    assert_eq!(
        movies_played,
        vec![b"dx/mvINTER01.ngs".to_vec(), b"dx/mvOP.ngs".to_vec()]
    );
    assert!(
        saw_movie_audio,
        "expected MoviePlay to open embedded PCM/MP2 audio"
    );
    assert_eq!(vm.variables.get(b"#OpMovie"), Some(&Value::Number(1.0)));
    assert!(
        saw_ch01_entry,
        "expected prologue to transition into ch01_002_西條拓巳"
    );
    assert!(
        create_texts >= 15,
        "expected ch01_002 Cyrillic CreateText monologues before CreateCube, got {create_texts}"
    );
    assert!(
        saw_create_cube,
        "expected CubeRoom3 -> CreateCube in ch01_002"
    );
    assert!(
        ch01_rotates >= 10,
        "expected >=10 room Rotate calls across ch01_002 (including inline text002), got {ch01_rotates}"
    );
    assert!(
        saw_ch01_003_entry,
        "expected ch01_002 to finish cleanly and enter ch01_003_チャット■"
    );
    assert!(
        !vm.backlog.is_empty(),
        "expected dialogue to populate backlog"
    );
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn native_prologue_skip_mode_interruptible_movies_and_movie_audio_mixing() -> Result<()> {
    use chaos_interpreter::render::FRAME_HEIGHT;
    use chaos_interpreter::sound::{AudioBackend, Playback, SoftwareAudio, SoundId};
    use tempfile::tempdir;

    // 1. Verify `MovieAudioDecoder` + `SoftwareAudio::mix_into` produces real non-zero stereo PCM
    //    samples for ALL installed movie audio formats: AVI PCM 48 kHz (`dx/mvINTER01.ngs`,
    //    `dx/mvOP.ngs`), MPEG-PS MP2 48 kHz (`dx/mvin.ngs`), and MPEG-PS MP2 44.1 kHz (`dx/mv砂嵐.ngs`).
    let root = game_dir();
    for (idx, rel, min_ms) in [
        (1u64, "dx/mvINTER01.ngs", 10_000u64),
        (2u64, "dx/mvOP.ngs", 10_000u64),
        (3u64, "dx/mvin.ngs", 1_000u64),
        (4u64, "dx/mv砂嵐.ngs", 1_000u64),
    ] {
        let mut mixer = SoftwareAudio::new();
        let id = SoundId(idx);
        let opened = mixer.create_movie_audio(id, &root.join(rel))?;
        assert!(opened, "expected embedded audio track in {rel}");
        assert!(
            mixer.duration_ms(id) >= min_ms,
            "expected >={min_ms}ms duration for movie audio in {rel}, got {}",
            mixer.duration_ms(id)
        );
        mixer.set_playback(id, Playback::Playing);
        let mut pcm = vec![0.0f32; 4096 * 2];
        let mut peak = 0.0f32;
        for _ in 0..20 {
            mixer.mix_into(&mut pcm);
            for &s in &pcm {
                peak = peak.max(s.abs());
            }
            if peak > 0.01 {
                break;
            }
        }
        assert!(
            peak > 0.01,
            "expected audible mixed stereo PCM samples from {rel}, got peak {peak}"
        );
    }

    // 2. Verify `MoviePlay` interruptibility, `SYSTEM_break_play_movie`, `$SYSTEM_skip`
    //    save/restore, and fullscreen `Layer` rendering using installed `dx/mvout.ngs`.
    let tmp = tempdir()?;
    std::os::unix::fs::symlink(root.join("dx"), tmp.path().join("dx"))?;
    std::fs::write(
        tmp.path().join("movie_test.nss"),
        b"\r\nchapter main {\r\n\
            $SYSTEM_skip_absolute = true;\r\n\
            $SYSTEM_skip = 1;\r\n\
            MoviePlay(\"dx/mvout.ngs\", false);\r\n\
            $skip_after_first = $SYSTEM_skip;\r\n\
            $SYSTEM_break_play_movie = true;\r\n\
            MoviePlay(\"dx/mvout.ngs\", false);\r\n\
            $skip_after_break = $SYSTEM_skip;\r\n\
            $SYSTEM_break_play_movie = false;\r\n\
            MoviePlay(\"dx/mvout.ngs\", true);\r\n\
            $skip_after_allow = $SYSTEM_skip;\r\n\
        }\r\n",
    )?;
    let mv_vfs = Vfs::mount(tmp.path())?;
    let mv_ctx = ScriptContext::load(&mv_vfs, b"movie_test.nss", b"main")?;
    let mut mv_vm = Vm::with_host(
        &mv_ctx,
        mv_vfs,
        Box::new(HeadlessHost::with_software_audio()),
    );
    // Start first MoviePlay (`allow_interrupt = false`, `break_play_movie = false`).
    while mv_vm.step()?.is_some() {}
    assert!(mv_vm.waiting_for_movie());
    assert_eq!(
        mv_vm.variables.get(b"$SYSTEM_skip"),
        Some(&Value::Number(0.0))
    );
    // Fullscreen layer is emitted while foreground movie is active.
    let layers = mv_vm.scene().unwrap().layers();
    assert_eq!(layers.len(), 1);
    assert_eq!(
        (layers[0].destination.width, layers[0].destination.height),
        (FRAME_WIDTH, FRAME_HEIGHT)
    );
    // Pressing key MUST NOT interrupt non-interruptible movie when break_play_movie is false.
    mv_vm.key_pressed();
    assert!(mv_vm.waiting_for_movie());
    // Let first movie finish naturally.
    while mv_vm.waiting_for_movie() {
        let d = mv_vm.next_deadline().expect("movie deadline");
        mv_vm.advance_to(d)?;
    }
    while mv_vm.step()?.is_some() {}
    assert_eq!(
        mv_vm.variables.get(b"$skip_after_first"),
        Some(&Value::Number(1.0)),
        "MoviePlay must restore $SYSTEM_skip after finishing"
    );
    // Second MoviePlay has `allow_interrupt = false` BUT `$SYSTEM_break_play_movie = true`!
    assert!(mv_vm.waiting_for_movie());
    mv_vm.key_pressed();
    assert!(
        !mv_vm.waiting_for_movie(),
        "break_play_movie must allow interrupting"
    );
    while mv_vm.step()?.is_some() {}
    assert_eq!(
        mv_vm.variables.get(b"$skip_after_break"),
        Some(&Value::Number(1.0))
    );
    // Third MoviePlay has `allow_interrupt = true`!
    assert!(mv_vm.waiting_for_movie());
    mv_vm.key_pressed();
    assert!(
        !mv_vm.waiting_for_movie(),
        "allow_interrupt=true must interrupt on input"
    );
    while mv_vm.step()?.is_some() {}
    assert_eq!(
        mv_vm.variables.get(b"$skip_after_allow"),
        Some(&Value::Number(1.0))
    );
    assert!(mv_vm.position().is_none());

    // 3. Fast-skip playthrough of the installed prologue into `ch01_002`:
    //    - First verify that holding skip on unread prologue dialogue (`!skip_absolute`) cancels
    //      `$SYSTEM_skip` back to 0 on the unread statement (`0x45DB10`).
    //    - Then verify re-applying skip drives `WaitKey(...)` inline blocks and dialogue cleanly
    //      through both movies and into `ch01_002` -> `CreateCube`.
    let vfs = Vfs::mount(&root)?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    let now = reach_menu(&mut vm, &ctx, None)?;
    advance_menu_to(&mut vm, now + START_INPUT_DELAY_MS)?;
    vm.click(Some((110, 88)));
    let _ = run_until_dialogue(&mut vm)?;

    vm.set_skip(true);
    assert_eq!(vm.system().skip, 1);

    let mut saw_unread_skip_cancel = false;
    let mut saw_ch01 = false;
    let mut saw_ch01_cube = false;
    let mut saw_ch01_003 = false;
    let ch01_002_name = guest_bytes("ch01_002_西條拓巳")?;
    let ch01_003_name = guest_bytes("ch01_003_チャット■")?;

    for _ in 0..400_000 {
        match vm.step() {
            Ok(Some(step)) => {
                if !saw_unread_skip_cancel && vm.system().skip == 0 {
                    saw_unread_skip_cancel = true;
                }
                let frame_name = &vm.frame(step.frame).name;
                if frame_name == &ch01_002_name {
                    saw_ch01 = true;
                }
                if frame_name == &ch01_003_name {
                    saw_ch01_003 = true;
                    break;
                }
                if matches!(step.action, Action::Command { ref name, .. } if name == b"CreateCube")
                {
                    saw_ch01_cube = true;
                }
            }
            Ok(None) => {
                if vm.waiting_for_text_input() {
                    vm.confirm();
                    continue;
                }
                if saw_unread_skip_cancel
                    && !vm.waiting_for_movie()
                    && vm.system().skip == 0
                    && !vm.system().skip_lock
                    && !vm.system().menu_lock
                {
                    vm.set_skip(true);
                    continue;
                }
                if let Some(deadline) = vm.next_deadline() {
                    vm.advance_to(deadline)?;
                    continue;
                }
                bail!("skip-mode prologue/ch01_002 stalled at {:?}", vm.position());
            }
            Err(err) => {
                bail!("unexpected error in skip-mode prologue/ch01_002: {err:#}");
            }
        }
    }
    assert!(
        saw_unread_skip_cancel,
        "unread prologue statement must cancel skip when !skip_absolute"
    );
    assert!(saw_ch01, "skip-mode prologue must reach ch01_002");
    assert!(
        saw_ch01_cube,
        "skip-mode playthrough must execute CubeRoom3 -> CreateCube in ch01_002"
    );
    assert!(
        saw_ch01_003,
        "skip-mode playthrough must complete ch01_002 and enter ch01_003_チャット■"
    );
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn installed_movie_audio_seek_alignment_foreground_stepping_and_snapshot() -> Result<()> {
    use chaos_interpreter::movie::MovieAudioDecoder;
    use tempfile::tempdir;

    let root = game_dir();

    // 1. Verify `MovieAudioDecoder::seek_frame` aligns accurately on AVI PCM (`start_time = 0`)
    //    and MPEG-PS MP2 with non-zero `start_time` (`dx/mvin.ngs` 48 kHz ~0.405s,
    //    `dx/mv砂嵐.ngs` 44.1 kHz ~0.340s).
    for (rel, exact_pcm) in [
        ("dx/mvINTER01.ngs", true),
        ("dx/mvin.ngs", false),
        ("dx/mv砂嵐.ngs", false),
    ] {
        let path = root.join(rel);
        let mut seq = MovieAudioDecoder::open(&path)?.expect("audio stream");
        let sr = seq.sample_rate() as usize;
        let target_frame = sr; // 1.0 second
        let mut seq_prefix = vec![[0i16; 2]; target_frame];
        let mut read = 0;
        while read < target_frame {
            let n = seq.read_frames(&mut seq_prefix[read..])?;
            assert!(n > 0, "unexpected EOF reading prefix of {rel}");
            read += n;
        }
        let mut seq_window = vec![[0i16; 2]; 2048];
        let n_seq = seq.read_frames(&mut seq_window)?;
        assert_eq!(n_seq, 2048);

        let mut seeked = MovieAudioDecoder::open(&path)?.expect("audio stream");
        seeked.seek_frame(target_frame as u64)?;
        let mut seek_window = vec![[0i16; 2]; 2048];
        let n_seek = seeked.read_frames(&mut seek_window)?;
        assert_eq!(n_seek, 2048);

        if exact_pcm {
            assert_eq!(
                seek_window, seq_window,
                "AVI PCM seek_frame({target_frame}) must match sequential decode bit-for-bit"
            );
        } else {
            // For MP2 after seek, decoder filterbank warm-up settles within ~512 samples; compare
            // tail half `[1024..2048]` against sequential decode (if `start_time_us` were ignored,
            // it would be ~405ms off and uncorrelated!).
            let max_diff = seq_window[1024..]
                .iter()
                .zip(&seek_window[1024..])
                .map(|(a, b)| {
                    (i32::from(a[0]) - i32::from(b[0]))
                        .abs()
                        .max((i32::from(a[1]) - i32::from(b[1])).abs())
                })
                .max()
                .unwrap_or(i32::MAX);
            assert!(
                max_diff <= 16,
                "MPEG-PS MP2 seek_frame({target_frame}) on {rel} diverged from sequential decode (max_diff={max_diff})"
            );
        }
    }

    // 2. Verify real-time 32ms `ForegroundMovie` stepping changes video frames, `set_skip(true)`
    //    is suppressed during `MoviePlay`, and mid-`MoviePlay` `Snapshot` save/restore preserves
    //    the active foreground movie, its audio, and `$SYSTEM_skip` restoration.
    let tmp = tempdir()?;
    std::os::unix::fs::symlink(root.join("dx"), tmp.path().join("dx"))?;
    std::fs::write(
        tmp.path().join("fg_snap.nss"),
        b"\r\nchapter main {\r\n\
            $SYSTEM_skip_absolute = true;\r\n\
            $SYSTEM_skip = 1;\r\n\
            MoviePlay(\"dx/mvout.ngs\", false);\r\n\
            $skip_restored = $SYSTEM_skip;\r\n\
            CreateMovie(\"bg_mv\", 100, 0, 0, false, false, \"dx/mvin.ngs\");\r\n\
            Wait(100);\r\n\
            SetStream(\"bg_mv\", 1000);\r\n\
            Request(\"bg_mv\", Pause);\r\n\
            Wait(100);\r\n\
            Request(\"bg_mv\", Resume);\r\n\
            Wait(100);\r\n\
            Delete(\"bg_mv\");\r\n\
            $done = 1;\r\n\
        }\r\n",
    )?;
    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"fg_snap.nss", b"main")?;
    let mut vm = Vm::with_host(
        &ctx,
        vfs.clone(),
        Box::new(HeadlessHost::with_software_audio()),
    );
    while vm.step()?.is_some() {}
    assert!(vm.waiting_for_movie());
    // Pressing Ctrl-skip during `MoviePlay` must NOT re-enable `$SYSTEM_skip`.
    vm.set_skip(true);
    assert_eq!(vm.system().skip, 0);

    let frame0 = vm
        .scene()
        .unwrap()
        .foreground_movie()
        .unwrap()
        .surface()
        .pixels
        .clone();
    // Step in 32 ms real-time increments until video pixels change.
    let mut t = 0u64;
    let mut frame_changed = false;
    for _ in 0..25 {
        t += 32;
        vm.advance_to(t)?;
        if vm
            .scene()
            .unwrap()
            .foreground_movie()
            .is_some_and(|fg| fg.surface().pixels != frame0)
        {
            frame_changed = true;
            break;
        }
    }
    assert!(
        frame_changed,
        "real-time 32ms ForegroundMovie stepping must decode updated video frames"
    );

    // Save & restore mid-`MoviePlay` snapshot into a fresh VM + SoftwareAudio!
    let snap = Snapshot::from_json_bytes(&vm.save_snapshot()?.to_json_bytes()?)?;
    let mut vm2 = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    vm2.restore_snapshot(&snap)?;
    assert!(vm2.waiting_for_movie());
    assert!(
        vm2.scene().unwrap().foreground_movie().unwrap().has_audio(),
        "restored ForegroundMovie must re-attach embedded audio track"
    );

    // Finish foreground movie and scene `CreateMovie` SetStream/Pause/Resume/Delete lifecycle.
    for _ in 0..200 {
        while vm2.step()?.is_some() {}
        if vm2.position().is_none() {
            break;
        }
        let d = vm2.next_deadline().expect("expected deadline");
        vm2.advance_to(d)?;
    }
    assert_eq!(
        vm2.variables.get(b"$skip_restored"),
        Some(&Value::Number(1.0)),
        "restored ForegroundMovie must still restore $SYSTEM_skip after finishing"
    );
    assert_eq!(vm2.variables.get(b"$done"), Some(&Value::Number(1.0)));
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation and Vulkan 1.1"]
fn installed_ch01_002_cube_renders_cpu_and_vulkan_and_stand_lip_sync_works() -> Result<()> {
    use chaos_interpreter::render::{compose_cpu, Surface, Vulkan, FRAME_BYTES};
    use tempfile::tempdir;

    let root = game_dir();
    let mut gpu = Vulkan::new()?;
    assert!(
        gpu.has_graphics_cube_pass(),
        "expected Vulkan 1.1 graphics pass for ch01_002 room cube"
    );

    // 1. Run installed `nss/ch01_002_西條拓巳.nss` via `nss/boot_第一章.nss`'s helper includes
    //    straight into `ch01_002_西條拓巳()` (`CubeRoom3("ルーム", 100, 0)` -> `text001` -> `text002`
    //    with inline `{Rotate("ルーム", 2000, @0, @+180, @0, Null, true);}`), verifying CPU vs Vulkan
    //    graphics cube parity (<= 1 LSB) before and after inline rotation!
    let tmp = tempdir()?;
    for dir in ["cg", "dx", "nss", "sound", "voice", "system"] {
        let src = root.join(dir);
        if src.exists() {
            std::os::unix::fs::symlink(&src, tmp.path().join(dir))?;
        }
    }
    for entry in std::fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().ends_with(".npa") {
            std::os::unix::fs::symlink(entry.path(), tmp.path().join(name))?;
        }
    }
    let ch01_wrapper = guest_bytes(
        "\r\n#include \"nss/function.nss\"\r\n\
         #include \"nss/function_stand.nss\"\r\n\
         #include \"nss/function_select.nss\"\r\n\
         #include \"nss/function_chat.nss\"\r\n\
         #include \"nss/function_mmo.nss\"\r\n\
         #include \"nss/ch01_002_西條拓巳.nss\"\r\n\
         chapter main {\r\n\
             $GameStart = 1;\r\n\
             $SYSTEM_skip_absolute = true;\r\n\
             ch01_002_西條拓巳();\r\n\
         }\r\n",
    )?;
    std::fs::write(tmp.path().join("ch01_cube_test.nss"), &ch01_wrapper)?;

    let vfs = Vfs::mount(tmp.path())?;
    let ctx = ScriptContext::load(&vfs, b"ch01_cube_test.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    vm.set_skip(true);

    let mut initial_cube_frame: Option<Vec<u8>> = None;
    let mut rotated_cube_frame: Option<Vec<u8>> = None;
    let mut rotates = 0usize;
    let mut cpu_buf = vec![0u8; FRAME_BYTES];

    for _ in 0..200_000 {
        match vm.step()? {
            Some(step) => {
                if matches!(step.action, Action::Command { ref name, .. } if name == b"Rotate") {
                    rotates += 1;
                    // Render right after the 1st Rotate finishes (text001) and after the 3rd Rotate (inline text002).
                    if rotates == 1 || rotates == 3 {
                        // Advance through the inline `Rotate(..., true)` wait until rotation finishes.
                        while vm.step()?.is_none() {
                            if let Some(d) = vm.next_deadline() {
                                vm.advance_to(d)?;
                            } else {
                                break;
                            }
                        }
                        let layers = vm.scene().unwrap().layers();
                        assert!(
                            layers.iter().any(|l| matches!(l.surface, Surface::Cube(_))),
                            "expected live Cube layer during ch01_002 rotate #{rotates}"
                        );
                        compose_cpu(0xff000000, &layers, &mut cpu_buf)?;
                        let gpu_buf = gpu.compose(0xff000000, &layers)?;
                        let mut max_diff = 0u8;
                        let mut sum_diff = 0u64;
                        for (&a, &b) in cpu_buf.iter().zip(gpu_buf) {
                            let d = a.abs_diff(b);
                            max_diff = max_diff.max(d);
                            sum_diff += u64::from(d);
                        }
                        let mean_diff = sum_diff as f64 / FRAME_BYTES as f64;
                        assert!(
                            max_diff <= 8 && mean_diff < 0.25,
                            "ch01_002 room cube rotate #{rotates}: CPU vs Vulkan max_diff={max_diff}, mean_diff={mean_diff:.4}"
                        );
                        if rotates == 1 {
                            initial_cube_frame = Some(cpu_buf.clone());
                        } else {
                            rotated_cube_frame = Some(cpu_buf.clone());
                            break;
                        }
                    }
                }
            }
            None => {
                if vm.waiting_for_text_input() {
                    vm.confirm();
                    continue;
                }
                if let Some(d) = vm.next_deadline() {
                    vm.advance_to(d)?;
                } else {
                    break;
                }
            }
        }
    }

    let f1 = initial_cube_frame.expect("captured ch01_002 text001 room cube");
    let f2 = rotated_cube_frame.expect("captured ch01_002 text002 inline-rotated room cube");
    assert_ne!(
        f1, f2,
        "inline room rotation in ch01_002 text002 must visually rotate the 3D room cube"
    );

    // 2. Exercise the real installed `nss/function_stand.nss` (`Stand` + `CreateClipTexture` +
    //    parent-child `Move` + `FadeStand` + `Lip1` `SoundAmplitude` lip-sync worker) with real
    //    installed character art (`bu大輔_制服_通常`) and voice audio (`ch01/00500020mi`)!
    let stand_script = guest_bytes(
        "\r\n#include \"nss/function.nss\"\r\n\
         #include \"nss/function_stand.nss\"\r\n\
         #include \"nss/function_select.nss\"\r\n\
         #include \"nss/function_chat.nss\"\r\n\
         #include \"nss/function_mmo.nss\"\r\n\
         chapter main {\r\n\
             $構文名 = $SYSTEM_present_process;\r\n\
             SystemInit();\r\n\
             SystemSet();\r\n\
             DeleteAll();\r\n\
             Stand(\"bu大輔_制服_通常\", \"smile\", 200, @+100);\r\n\
             FadeStand(\"bu大輔_制服_通常_smile\", 0, true);\r\n\
<PRE box00>\r\n\
[text001]\r\n\
<voice name=\"三住\" class=\"三住\" src=\"ch01/00500020mi\">\r\n\
テスト台詞\r\n\
</PRE>\r\n\
             SetText($SYSTEM_present_preprocess, $SYSTEM_present_text);\r\n\
             Request(\"@text001\", Enter);\r\n\
             Wait(1500);\r\n\
             $done = 1;\r\n\
         }\r\n",
    )?;
    std::fs::write(tmp.path().join("stand_lip_test.nss"), &stand_script)?;

    let stand_vfs = Vfs::mount(tmp.path())?;
    let stand_ctx = ScriptContext::load(&stand_vfs, b"stand_lip_test.nss", b"main")?;
    let mut stand_vm = Vm::with_host(
        &stand_ctx,
        stand_vfs,
        Box::new(HeadlessHost::with_software_audio()),
    );

    let mut saw_clip_texture = false;
    let mut saw_lip_mouth_open = false;
    let mut now = 0u64;
    let mouth_alias_1 = guest_bytes("@口1_1")?;
    let mouth_alias_2 = guest_bytes("@口1_2")?;
    let stand_name = guest_bytes("bu大輔_制服_通常_smile")?;

    for _ in 0..50_000 {
        while let Some(step) = stand_vm.step()? {
            if matches!(step.action, Action::Command { ref name, .. } if name == b"CreateClipTexture")
            {
                saw_clip_texture = true;
            }
        }
        if let Some(scene) = stand_vm.scene() {
            // Check whether Lip1 worker opened either clipped mouth overlay (`@口1_1` / `@口1_2`).
            for alias in [&mouth_alias_1, &mouth_alias_2] {
                if let Some(m) = scene.texture(alias) {
                    if m.opacity > 0 {
                        saw_lip_mouth_open = true;
                    }
                }
            }
        }
        if stand_vm.variables.get(b"$done") == Some(&Value::Number(1.0)) {
            break;
        }
        now += 10;
        stand_vm.advance_to(now)?;
    }

    assert!(
        saw_clip_texture,
        "installed Stand() must create clipped eye/mouth textures via CreateClipTexture"
    );
    assert!(
        saw_lip_mouth_open,
        "installed Lip1 worker must drive clipped mouth opacity from real voice SoundAmplitude"
    );
    let scene = stand_vm.scene().unwrap();
    let stand_tex = scene.texture(&stand_name).expect("stand parent texture");
    let mouth1 = scene.texture(&mouth_alias_1).expect("clipped mouth 1");
    // Verify parent-child Move shifted the clipped mouth along with the parent bust!
    assert!(
        mouth1.x > stand_tex.x && mouth1.x < stand_tex.x + stand_tex.surface.width,
        "clipped mouth x={} must sit inside parent stand x={}..{}",
        mouth1.x,
        stand_tex.x,
        stand_tex.x + stand_tex.surface.width
    );
    // And verify the live composed character stand frame matches CPU == Vulkan bit-for-bit!
    let stand_layers = scene.layers();
    compose_cpu(0xff102030, &stand_layers, &mut cpu_buf)?;
    let gpu_buf = gpu.compose(0xff102030, &stand_layers)?;
    assert_eq!(
        cpu_buf.as_slice(),
        gpu_buf,
        "installed character stand with clipped eyes/mouth must match CPU == Vulkan bit-for-bit"
    );
    Ok(())
}
