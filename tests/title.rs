use anyhow::{bail, Context, Result};
use nss_emulator::render::{Rect, Surface, Vulkan, FRAME_CLEAR, FRAME_WIDTH};
use nss_emulator::scene::TextureSource;
use nss_emulator::script::vm::{Action, Step, Value, Vm};
use nss_emulator::script::{FrameId, ScriptContext};
use nss_emulator::vfs::{guest_bytes, Vfs};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

struct StartCapture {
    drawn_masks: &'static [Rect],
    sha256: &'static str,
}

const RESTING_MASK: Rect = Rect {
    x: 1080,
    y: 570,
    width: 1200,
    height: 900,
};
// The x86 Start texture had these BGRA digests at bytes 56728 and 57201.
const BETWEEN_FLASHES: StartCapture = StartCapture {
    drawn_masks: &[RESTING_MASK; 2],
    sha256: "3e9de392def1070ccad67f2fc30eab74968662161d01dd48c731a7e32f6d0280",
};
const DURING_FLASH: StartCapture = StartCapture {
    drawn_masks: &[Rect {
        x: -47,
        y: -145,
        ..RESTING_MASK
    }],
    sha256: "33c7d82f932c75f4e56b49f927a4ad0df5f60d2cfb93ac70bcea9f007f700eef",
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
fn reach_menu(
    vm: &mut Vm<'_>,
    context: &ScriptContext,
    mut gpu: Option<&mut Vulkan>,
) -> Result<u64> {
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

fn run_ready(vm: &mut Vm<'_>) -> Result<()> {
    for _ in 0..2048 {
        if vm.step()?.is_none() {
            return Ok(());
        }
    }
    bail!("menu did not yield")
}

fn advance_menu_to(vm: &mut Vm<'_>, target: u64) -> Result<()> {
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

fn next_title_step(vm: &mut Vm<'_>, context: &ScriptContext) -> Result<Step> {
    for _ in 0..2048 {
        if let Some(step) = vm.step()? {
            if context.frame(step.frame).name == b"TitleSelect" {
                return Ok(step);
            }
        } else {
            vm.advance_to(
                vm.next_deadline()
                    .context("Start case is waiting indefinitely")?,
            )?;
        }
    }
    bail!("TitleSelect did not resume within 2048 dispatches")
}

fn reach_start_capture(vm: &mut Vm<'_>, context: &ScriptContext) -> Result<(FrameId, Vec<u8>)> {
    let selected = next_title_step(vm, context)?;
    assert_eq!(selected.pc, 56174);
    assert_eq!(
        selected.action,
        Action::SelectedCase(guest_bytes("タイトル開始")?.into_owned())
    );
    let se = next_title_step(vm, context)?;
    assert_eq!(se.pc, 56204);
    assert!(matches!(se.action, Action::Call(frame) if context.frame(frame).name == b"CreateSE"));
    for _ in 0..32 {
        let step = next_title_step(vm, context)?;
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
    vm: &mut Vm<'_>,
    context: &ScriptContext,
    reference: &StartCapture,
    mut gpu: Option<&mut Vulkan>,
) -> Result<()> {
    let (frame, name) = reach_start_capture(vm, context)?;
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

    let fade = next_title_step(vm, context)?;
    assert_eq!((fade.frame, fade.pc), (frame, 56678));
    assert!(matches!(fade.action, Action::Fade(args) if args.target == color));
    let scene = vm.scene().unwrap();
    assert_eq!(scene.rectangle(&color).unwrap().opacity, 255);
    assert!(
        scene.texture(&name).unwrap().surface.pixels == captured,
        "Start capture changed during Fade"
    );
    if let Some(gpu) = gpu {
        let visible = gpu.compose(FRAME_CLEAR, &scene.layers())?;
        assert!(
            visible == captured,
            "Vulkan did not draw the captured Start frame"
        );
    }
    for _ in 0..2 {
        let message = format!("{:#}", next_title_step(vm, context).unwrap_err());
        assert!(message.contains("native handler CreateMovie"), "{message}");
        assert_eq!(vm.position(), Some((frame, 56728)));
    }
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    check_start_capture(&mut vm, &ctx, &BETWEEN_FLASHES, Some(&mut gpu))
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn native_keyboard_navigation_and_start_case_without_mouse_input() -> Result<()> {
    let vfs = Vfs::mount(&game_dir())?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    check_start_capture(&mut vm, &ctx, &BETWEEN_FLASHES, None)
}

#[test]
#[ignore = "requires the analyzed game installation and a Vulkan 1.1 device"]
fn native_start_capture_during_a_title_flash() -> Result<()> {
    let vfs = Vfs::mount(&game_dir())?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_vfs(&ctx, &vfs);
    let now = reach_menu(&mut vm, &ctx, None)?;
    // Seed 3 takes the two 500 ms sweeps of the first mask. The 300 ms click fade
    // ends 271 ms into the second sweep at the x86 mask position (153, 5).
    vm.variables.set_random_seed(3);
    advance_menu_to(&mut vm, now + 1471)?;
    vm.click(Some((110, 88)));
    let mut gpu = Vulkan::new()?;
    check_start_capture(&mut vm, &ctx, &DURING_FLASH, Some(&mut gpu))
}
