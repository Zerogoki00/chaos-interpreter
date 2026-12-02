mod pixels;
mod player;

use anyhow::Result;
use clap::{Parser, Subcommand};
use nss_emulator::host::DiskSaveStore;
use nss_emulator::render::Vulkan;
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
    /// Open an interactive Vulkan window and run the configured game.
    #[cfg(target_os = "linux")]
    Play {
        /// Print guest instructions and selected cases at their source byte offsets.
        #[arg(long)]
        trace: bool,
        /// Override the user-writable directory for portable save slots and common progress.
        #[arg(long)]
        save_dir: Option<PathBuf>,
    },
    /// Execute NSS with a virtual clock until input, the step limit, or script end.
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
            player::run(&context, vfs, steps, trace)?;
        }
        #[cfg(target_os = "linux")]
        Command::Play { trace, save_dir } => {
            let vfs = Vfs::mount(&cli.game_dir)?;
            let context = ScriptContext::boot(&vfs)?;
            let save_dir =
                save_dir.unwrap_or_else(|| DiskSaveStore::default_for_game_dir(&cli.game_dir));
            player::play(&context, vfs, save_dir, trace)?;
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
            let vfs = Vfs::mount(&cli.game_dir)?;
            let count = verify::verify_installation(&vfs)?;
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
