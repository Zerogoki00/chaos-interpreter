mod pixels;

use anyhow::Result;
use clap::{Parser, Subcommand};
use nss_emulator::render::Vulkan;
use nss_emulator::script::vm::{Action, Vm};
use nss_emulator::script::{verify, ScriptContext};
use nss_emulator::vfs::{display_bytes, guest_bytes, Vfs};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Directory containing system/system.ini, scripts and assets.
    #[arg(long, global = true, default_value = ".")]
    game_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Load the configured NSS entry and list its file slots and frames.
    Boot,
    /// Execute NSS until an unsupported operation, the step limit, or the end of the script.
    Run {
        /// Maximum number of semantic steps.
        #[arg(long, default_value_t = 10000)]
        steps: usize,
        /// Print the file, frame, raw byte PC, and effect of each step.
        #[arg(long)]
        trace: bool,
    },
    /// Compare installed script bytes and index digests with the native reference.
    VerifyIndex,
    /// Replay the native sprite scanlines and compare offscreen readback.
    VerifyPixels {
        /// Run only the scalar Rust compositor.
        #[arg(long)]
        cpu_only: bool,
    },
    /// Resolve a guest filename and identify the bytes visible to the engine.
    Asset { path: String },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Run { steps, trace } => {
            let vfs = Vfs::mount(&cli.game_dir)?;
            let context = ScriptContext::boot(&vfs)?;
            run(&context, &vfs, steps, trace)?;
        }
        Command::VerifyPixels { cpu_only } => {
            let capture = pixels::NativePixels::load()?;
            println!("CPU: {} native pixels matched.", capture.check_cpu()?);
            if !cpu_only {
                let mut gpu = Vulkan::new()?;
                let count = capture.check_vulkan(&mut gpu)?;
                println!(
                    "Vulkan 1.1 on {}: {count} native pixels matched.",
                    gpu.device_name()
                );
            }
        }
        Command::Boot => {
            let vfs = Vfs::mount(&cli.game_dir)?;
            for archive in vfs.archives() {
                println!(
                    "Mounted {} ({} records)",
                    archive.path.display(),
                    archive.members().len()
                );
            }
            let context = ScriptContext::boot(&vfs)?;
            for (slot, file) in context.files.iter().enumerate() {
                let [chapters, scenes, cuts, functions, inline, labels, _] =
                    verify::counts(&file.frames);
                println!("slot {slot}  {}  chapters={chapters} scenes={scenes} cuts={cuts} functions={functions} inline={inline} labels={labels}", display_bytes(&file.path));
            }
            let frame = context.frame(context.entry);
            println!(
                "Entry {} at slot {}, body={} begin={} end={}",
                display_bytes(&frame.name),
                context.entry.slot,
                frame.body,
                frame.begin,
                frame.end
            );
        }
        Command::VerifyIndex => {
            let count = verify::verify_installation(&Vfs::mount(&cli.game_dir)?)?;
            println!("{count} script sources and index digests match the native reference.");
        }
        Command::Asset { path } => {
            let vfs = Vfs::mount(&cli.game_dir)?;
            let asset = vfs.resolve(&guest_bytes(&path)?)?;
            let bytes = asset.read_all()?;
            println!(
                "{asset}\n{} bytes  SHA-256 {:x}",
                bytes.len(),
                Sha256::digest(&bytes)
            );
        }
    }
    Ok(())
}

fn run(context: &ScriptContext, vfs: &Vfs, limit: usize, trace: bool) -> Result<()> {
    let mut vm = Vm::with_vfs(context, vfs);
    for _ in 0..limit {
        let Some(step) = vm.step()? else { break };
        if trace {
            let name = display_bytes(&context.frame(step.frame).name);
            let path = display_bytes(&context.files[step.frame.slot].path);
            let effect = match step.action {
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
                    let [name, priority, x, y, width, height, color] =
                        args.operands().map(display_bytes);
                    format!(
                        "CreateColor({name:?}, {priority}, {x}, {y}, {width}, {height}, {color})"
                    )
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
    }
    if let Some((id, pc)) = vm.position() {
        println!(
            "Paused after {limit} steps in {} / {} at byte {pc}.",
            display_bytes(&context.files[id.slot].path),
            display_bytes(&context.frame(id).name)
        );
    } else {
        println!("NSS execution complete.");
    }
    Ok(())
}
