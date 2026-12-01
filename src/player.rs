use anyhow::Result;
use nss_emulator::script::vm::{Action, Step, Vm};
use nss_emulator::script::ScriptContext;
use nss_emulator::vfs::{display_bytes, Vfs};

/// Execute complete guest statements until the scheduler suspends or the caller's budget expires.
fn execute_ready(
    context: &ScriptContext,
    vm: &mut Vm<'_>,
    budget: usize,
    trace: bool,
) -> Result<usize> {
    for completed in 0..budget {
        let Some(step) = vm.step()? else {
            return Ok(completed);
        };
        if trace {
            trace_step(context, vm, step);
        }
    }
    Ok(budget)
}

fn print_position(context: &ScriptContext, vm: &Vm<'_>, reason: &str) {
    if let Some((frame, pc)) = vm.position() {
        println!(
            "{reason} in {} / {} at byte {pc}.",
            display_bytes(&context.files[frame.slot].path),
            display_bytes(&context.frame(frame).name)
        );
    } else {
        println!("NSS execution complete.");
    }
}

pub fn run(context: &ScriptContext, vfs: &Vfs, limit: usize, trace: bool) -> Result<()> {
    let mut vm = Vm::with_vfs(context, vfs);
    let mut remaining = limit;
    while remaining > 0 {
        remaining -= execute_ready(context, &mut vm, remaining, trace)?;
        if remaining == 0 {
            break;
        }
        if vm.waiting_for_choice() {
            print_position(context, &vm, "Waiting for selection");
            return Ok(());
        }
        let Some(deadline) = vm.next_deadline() else {
            print_position(context, &vm, "Waiting for input");
            return Ok(());
        };
        vm.advance_to(deadline)?;
    }
    print_position(context, &vm, &format!("Paused after {limit} steps"));
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn play(context: &ScriptContext, vfs: &Vfs, trace: bool) -> Result<()> {
    use nss_emulator::render::{Vulkan, FRAME_CLEAR};
    use nss_emulator::window::{GameWindow, InputEvent, WindowKey};
    use std::time::{Duration, Instant};

    let mut gpu = Vulkan::new()?;
    let mut window = GameWindow::new("NSS emulator")?;
    println!(
        "Vulkan compositor on {}, presenting on {}.",
        gpu.device_name(),
        window.device_name()
    );
    let mut vm = Vm::with_vfs(context, vfs);
    loop {
        let frame_start = Instant::now();
        let input = window.poll_input()?;
        vm.advance_to(input.elapsed.as_millis() as u64)?;
        for event in input.events {
            match event {
                InputEvent::Quit => return Ok(()),
                InputEvent::PointerMoved(point) => vm.pointer(point),
                InputEvent::PointerPressed(point) => vm.click(point),
                InputEvent::KeyPressed(key) => match key {
                    WindowKey::Up | WindowKey::Down | WindowKey::Left | WindowKey::Right => {
                        let direction: &[u8] = match key {
                            WindowKey::Up => b"UP",
                            WindowKey::Down => b"DOWN",
                            WindowKey::Left => b"LEFT",
                            _ => b"RIGHT",
                        };
                        if let Some(point) = vm.navigate(direction) {
                            window.warp_pointer(point)?;
                        }
                    }
                    WindowKey::Confirm => vm.confirm(),
                    WindowKey::Other => vm.key_pressed(),
                },
            }
        }
        // Keep pumping the window even when the guest enters a loop with no waits.
        execute_ready(context, &mut vm, 512, trace)?;
        if vm.position().is_none() {
            println!("NSS execution complete.");
            return Ok(());
        }
        let layers = vm.scene().expect("game VM owns its scene").layers();
        window.present(gpu.compose(FRAME_CLEAR, &layers)?)?;
        std::thread::sleep(Duration::from_micros(16_667).saturating_sub(frame_start.elapsed()));
    }
}

fn trace_step(context: &ScriptContext, vm: &Vm<'_>, step: Step) {
    let name = display_bytes(&context.frame(step.frame).name);
    let path = display_bytes(&context.files[step.frame.slot].path);
    let effect = match step.action {
        Action::Command { name, args } => {
            let args = args
                .iter()
                .map(|arg| display_bytes(arg))
                .collect::<Vec<_>>();
            format!("{}({})", display_bytes(&name), args.join(", "))
        }
        Action::Select => "select".into(),
        Action::SelectedCase(name) => format!("case {}", display_bytes(&name)),
        Action::Assign(key, value) => format!("{} = {value}", display_bytes(&key)),
        Action::Call(callee) => {
            format!("call {}", display_bytes(&context.frame(callee).name))
        }
        Action::Branch(taken) => format!("branch {taken}"),
        Action::Return => "return".into(),
        Action::Skip => "skip".into(),
        Action::Request { target, verb } => {
            format!(
                "Request({:?}, {:?})",
                display_bytes(&target),
                display_bytes(&verb)
            )
        }
        Action::CreateColor(args) => {
            let [name, priority, x, y, width, height, color] = args.operands().map(display_bytes);
            format!("CreateColor({name:?}, {priority}, {x}, {y}, {width}, {height}, {color})")
        }
        Action::CreateTexture(args) => {
            let [name, priority, x, y, image] = args.operands().map(display_bytes);
            format!("CreateTexture({name:?}, {priority}, {x}, {y}, {image:?})")
        }
        Action::LoadFont(args) => {
            let [name, face, size, fill, outline, weight, direction, roster] =
                args.operands().map(display_bytes);
            format!("LoadFont({name:?}, {face:?}, {size}, {fill}, {outline}, {weight}, {direction}, {roster:?})")
        }
        Action::Fade(args) => {
            let mut operands = vec![format!("{:?}", display_bytes(&args.target))];
            for value in args.parameters().into_iter().flatten() {
                operands.push(display_bytes(value).into_owned());
            }
            format!("Fade({})", operands.join(", "))
        }
        Action::CreateSound {
            name,
            category,
            path,
        } => {
            let source = match vm.sounds().and_then(|sounds| sounds.get(&name)) {
                Some(sound) => sound
                    .asset
                    .as_ref()
                    .map_or_else(|| "silent".into(), ToString::to_string),
                None => "no object".into(),
            };
            format!(
                "CreateSound({:?}, {}, {:?})  object source: {source}",
                display_bytes(&name),
                display_bytes(&category),
                display_bytes(&path)
            )
        }
        Action::SetVolume {
            target,
            duration_ms,
            volume,
            ease,
        } => {
            let ease = ease
                .as_deref()
                .map(|value| format!(", {}", display_bytes(value)))
                .unwrap_or_default();
            format!(
                "SetVolume({:?}, {duration_ms}, {volume}{ease})",
                display_bytes(&target)
            )
        }
        Action::SetAlias { target, alias } => {
            format!(
                "SetAlias({:?}, {:?})",
                display_bytes(&target),
                display_bytes(&alias)
            )
        }
        Action::SetLoopPoint {
            target,
            start_ms,
            end_ms,
        } => {
            format!(
                "SetLoopPoint({:?}, {start_ms}, {end_ms})",
                display_bytes(&target)
            )
        }
    };
    println!("{path} / {name} @{}  {effect}", step.pc);
}
