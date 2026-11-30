use anyhow::{bail, Context, Result};
use nss_emulator::render::{Vulkan, FRAME_WIDTH};
use nss_emulator::script::vm::{Action, Value, Vm};
use nss_emulator::script::ScriptContext;
use nss_emulator::vfs::{guest_bytes, Vfs};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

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
                    let frame = gpu.compose(0xff000000, &vm.scene().unwrap().layers())?;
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

/// The original Start case and its first script call identify the branch independently of focus.
fn check_start_branch(vm: &mut Vm<'_>, context: &ScriptContext) -> Result<()> {
    let mut selected = false;
    for _ in 0..256 {
        let step = vm.step()?.context("missing selected case body")?;
        if context.frame(step.frame).name != b"TitleSelect" {
            continue;
        }
        match step.action {
            Action::SelectedCase(name) => {
                assert_eq!(step.pc, 56174);
                assert_eq!(name, guest_bytes("タイトル開始")?);
                selected = true;
            }
            Action::Call(frame) if selected => {
                assert_eq!(step.pc, 56204);
                assert_eq!(context.frame(frame).name, b"CreateSE");
                return Ok(());
            }
            _ => {}
        }
    }
    bail!("Start body did not call CreateSE")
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
    let frame = gpu.compose(0xff000000, &vm.scene().unwrap().layers())?;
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
    let frame = gpu.compose(0xff000000, &scene.layers())?;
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
    vm.click(Some((110, 88)));
    check_start_branch(&mut vm, &ctx)
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn native_keyboard_navigation_and_start_case_without_mouse_input() -> Result<()> {
    let vfs = Vfs::mount(&game_dir())?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_vfs(&ctx, &vfs);
    reach_menu(&mut vm, &ctx, None)?;
    assert_eq!(vm.scene().unwrap().focused_choice(), None);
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
    check_start_branch(&mut vm, &ctx)
}
