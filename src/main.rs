use anyhow::Result;
use clap::{Parser, Subcommand};
use nss_emulator::vfs::{guest_bytes, Vfs};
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
    /// Resolve a guest filename and identify the bytes visible to the engine.
    Asset { path: String },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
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
