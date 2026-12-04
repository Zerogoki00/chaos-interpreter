mod pixels;
mod player;

use anyhow::{bail, ensure, Context, Result};
use chaos_interpreter::host::DiskSaveStore;
use chaos_interpreter::render::Vulkan;
use chaos_interpreter::script::{verify, ScriptContext};
use chaos_interpreter::vfs::{display_bytes, guest_bytes, Vfs};
use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Native Linux Vulkan/SDL3 player for NitroplusSystem2 (NSS) visual novels"
)]
struct Cli {
    /// Directory containing system/system.ini, scripts, and assets
    /// [env: NSS_GAME_DIR] [default: auto-detect from current or executable directory]
    #[arg(long, global = true, value_name = "DIR")]
    game_dir: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    #[command(subcommand)]
    command: Option<Command>,
    #[cfg(not(target_os = "linux"))]
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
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
        #[arg(long, value_name = "DIR")]
        save_dir: Option<PathBuf>,
        /// Optional game directory path (alternative to --game-dir, useful for desktop launchers).
        #[arg(value_name = "GAME_DIR", conflicts_with = "game_dir")]
        dir: Option<PathBuf>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GameDirSource {
    CliFlag,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    CliArg,
    EnvVar,
    CurrentDir,
    ExecutableDir,
}

impl GameDirSource {
    fn describe(self) -> &'static str {
        match self {
            Self::CliFlag => "--game-dir",
            Self::CliArg => "GAME_DIR argument",
            Self::EnvVar => "NSS_GAME_DIR",
            Self::CurrentDir => "current working directory",
            Self::ExecutableDir => "executable directory",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedGameDir {
    path: PathBuf,
    source: GameDirSource,
}

fn has_loose_system_ini(dir: &Path) -> bool {
    if dir.join("system").join("system.ini").is_file()
        || dir.join("system").join("System.ini").is_file()
    {
        return true;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("system"))
        {
            let sys_dir = entry.path();
            if !sys_dir.is_dir() {
                continue;
            }
            if let Ok(sub_entries) = fs::read_dir(&sys_dir) {
                for sub in sub_entries.flatten() {
                    if sub
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.eq_ignore_ascii_case("system.ini"))
                        && sub.path().is_file()
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn looks_like_game_dir(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    if has_loose_system_ini(dir) {
        return true;
    }
    // Only probe NPA archives when the directory actually contains an `.npa` file,
    // avoiding scanning unrelated directories like `/usr/bin`.
    let has_npa = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            entry
                .path()
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| ext.eq_ignore_ascii_case("npa"))
                && entry
                    .file_type()
                    .is_ok_and(|ft| ft.is_file() || (ft.is_symlink() && entry.path().is_file()))
        });
    if !has_npa {
        return false;
    }
    Vfs::mount(dir)
        .ok()
        .and_then(|vfs| vfs.has_asset(b"system/System.ini").ok())
        .unwrap_or(false)
}

fn validate_explicit_game_dir(path: &Path, source: GameDirSource) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty(),
        "empty game directory path from {}\n\
         Hint: pass --game-dir <DIR> or set NSS_GAME_DIR=<DIR> to the folder containing system/system.ini.",
        source.describe()
    );
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => bail!(
            "game directory '{}' (from {}) is not a directory\n\
             Hint: pass the game's root installation directory containing system/system.ini.",
            path.display(),
            source.describe()
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => bail!(
            "game directory '{}' (from {}) does not exist\n\
             Hint: pass --game-dir <DIR> or set NSS_GAME_DIR=<DIR> pointing to an existing game installation containing system/system.ini.",
            path.display(),
            source.describe()
        ),
        Err(err) => Err(err).with_context(|| {
            format!(
                "accessing game directory '{}' (from {})",
                path.display(),
                source.describe()
            )
        }),
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn validate_save_dir(path: &Path) -> Result<()> {
    ensure!(!path.as_os_str().is_empty(), "--save-dir must not be empty");
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(meta) if meta.file_type().is_symlink() => match fs::metadata(path) {
            Ok(target) if target.is_dir() => Ok(()),
            Ok(_) => bail!(
                "--save-dir '{}' is a symlink to a non-directory\n\
                 Hint: pass a writable directory path for --save-dir.",
                path.display()
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => bail!(
                "--save-dir '{}' is a broken symlink\n\
                 Hint: pass a writable directory path for --save-dir.",
                path.display()
            ),
            Err(err) => {
                Err(err).with_context(|| format!("accessing --save-dir '{}'", path.display()))
            }
        },
        Ok(_) => bail!(
            "--save-dir '{}' is not a directory\n\
             Hint: pass a writable directory path (not an existing file) for --save-dir.",
            path.display()
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("accessing --save-dir '{}'", path.display())),
    }
}

fn invoked_exe_dir(argv0: Option<&OsStr>, cwd: Option<&Path>) -> Option<PathBuf> {
    let parent = Path::new(argv0?)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())?;
    if parent.is_absolute() {
        Some(parent.to_path_buf())
    } else if parent == Path::new(".") {
        cwd.map(Path::to_path_buf)
    } else {
        Some(match cwd {
            Some(c) => c.join(parent),
            None => parent.to_path_buf(),
        })
    }
}

fn resolve_game_dir_with(
    explicit_flag: Option<&Path>,
    explicit_arg: Option<&Path>,
    env_game_dir: Option<&OsStr>,
    cwd: Option<&Path>,
    invoked_exe_dir: Option<&Path>,
    exe_dir: Option<&Path>,
) -> Result<ResolvedGameDir> {
    ensure!(
        !(explicit_flag.is_some() && explicit_arg.is_some()),
        "cannot specify both --game-dir and a positional GAME_DIR argument"
    );
    if let Some(path) = explicit_flag {
        validate_explicit_game_dir(path, GameDirSource::CliFlag)?;
        return Ok(ResolvedGameDir {
            path: path.to_path_buf(),
            source: GameDirSource::CliFlag,
        });
    }
    if let Some(path) = explicit_arg {
        validate_explicit_game_dir(path, GameDirSource::CliArg)?;
        return Ok(ResolvedGameDir {
            path: path.to_path_buf(),
            source: GameDirSource::CliArg,
        });
    }
    if let Some(env_val) = env_game_dir.filter(|v| !v.is_empty()) {
        let path = Path::new(env_val);
        validate_explicit_game_dir(path, GameDirSource::EnvVar)?;
        return Ok(ResolvedGameDir {
            path: path.to_path_buf(),
            source: GameDirSource::EnvVar,
        });
    }
    if let Some(dir) = cwd.filter(|d| looks_like_game_dir(d)) {
        return Ok(ResolvedGameDir {
            path: dir.to_path_buf(),
            source: GameDirSource::CurrentDir,
        });
    }
    if let Some(dir) = invoked_exe_dir
        .filter(|d| Some(*d) != cwd)
        .filter(|d| looks_like_game_dir(d))
    {
        return Ok(ResolvedGameDir {
            path: dir.to_path_buf(),
            source: GameDirSource::ExecutableDir,
        });
    }
    if let Some(dir) = exe_dir
        .filter(|d| Some(*d) != cwd && Some(*d) != invoked_exe_dir)
        .filter(|d| looks_like_game_dir(d))
    {
        return Ok(ResolvedGameDir {
            path: dir.to_path_buf(),
            source: GameDirSource::ExecutableDir,
        });
    }

    let mut checked = String::new();
    if let Some(dir) = cwd {
        checked.push_str(&format!("\n  checked current directory: {}", dir.display()));
    }
    if let Some(dir) = invoked_exe_dir.filter(|d| Some(*d) != cwd) {
        checked.push_str(&format!(
            "\n  checked executable directory: {}",
            dir.display()
        ));
    }
    if let Some(dir) = exe_dir.filter(|d| Some(*d) != cwd && Some(*d) != invoked_exe_dir) {
        checked.push_str(&format!(
            "\n  checked executable directory: {}",
            dir.display()
        ));
    }
    bail!(
        "could not locate an NSS game directory containing system/system.ini{checked}\n\
         Hint: pass --game-dir <DIR>, set NSS_GAME_DIR=<DIR>, or run from a game installation directory containing system/system.ini."
    );
}

fn resolve_game_dir(
    explicit_flag: Option<&Path>,
    explicit_arg: Option<&Path>,
) -> Result<ResolvedGameDir> {
    let env_game_dir = std::env::var_os("NSS_GAME_DIR");
    let cwd = std::env::current_dir().ok();
    let argv0 = std::env::args_os().next();
    let invoked_dir = invoked_exe_dir(argv0.as_deref(), cwd.as_deref());
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    resolve_game_dir_with(
        explicit_flag,
        explicit_arg,
        env_game_dir.as_deref(),
        cwd.as_deref(),
        invoked_dir.as_deref(),
        exe_dir.as_deref(),
    )
}

fn mount_game_dir(resolved: &ResolvedGameDir) -> Result<Arc<Vfs>> {
    Vfs::mount(&resolved.path).with_context(|| {
        format!(
            "mounting game directory '{}' (from {})",
            resolved.path.display(),
            resolved.source.describe()
        )
    })
}

fn mount_and_boot(resolved: &ResolvedGameDir) -> Result<(Arc<Vfs>, ScriptContext)> {
    let vfs = mount_game_dir(resolved)?;
    if !vfs.has_asset(b"system/System.ini")? {
        bail!(
            "missing system/system.ini in game directory '{}' (from {})\n\
             Hint: point --game-dir or NSS_GAME_DIR at an existing NSS game installation containing system/system.ini (or its NPA archives).",
            resolved.path.display(),
            resolved.source.describe()
        );
    }
    let context = ScriptContext::boot(&vfs).with_context(|| {
        format!(
            "loading game configuration and scripts from '{}' (from {})",
            resolved.path.display(),
            resolved.source.describe()
        )
    })?;
    Ok((vfs, context))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    #[cfg(target_os = "linux")]
    let command = cli.command.unwrap_or(Command::Play {
        trace: false,
        save_dir: None,
        dir: None,
    });
    #[cfg(not(target_os = "linux"))]
    let command = cli.command;

    match command {
        Command::Run { steps, trace } => {
            let game_dir = resolve_game_dir(cli.game_dir.as_deref(), None)?;
            let (vfs, context) = mount_and_boot(&game_dir)?;
            player::run(&context, vfs, steps, trace)?;
        }
        #[cfg(target_os = "linux")]
        Command::Play {
            trace,
            save_dir,
            dir,
        } => {
            if let Some(path) = save_dir.as_deref() {
                validate_save_dir(path)?;
            }
            let game_dir = resolve_game_dir(cli.game_dir.as_deref(), dir.as_deref())?;
            let (vfs, context) = mount_and_boot(&game_dir)?;
            let save_dir =
                save_dir.unwrap_or_else(|| DiskSaveStore::default_for_game_dir(&game_dir.path));
            player::play(&context, vfs, save_dir, trace)?;
        }
        Command::VerifyPixels { cpu_only } => {
            let capture = pixels::NativePixels::load()?;
            println!("CPU: {} native pixels matched.", capture.check_cpu()?);
            if !cpu_only {
                let mut gpu = Vulkan::new().context(
                    "initializing Vulkan 1.1 compute device (re-run with `--cpu-only` on systems without a Vulkan 1.1 driver)",
                )?;
                let count = capture.check_vulkan(&mut gpu)?;
                println!(
                    "Vulkan 1.1 on {}: {count} native pixels matched.",
                    gpu.device_name()
                );
            }
        }
        Command::Boot => {
            let game_dir = resolve_game_dir(cli.game_dir.as_deref(), None)?;
            let (vfs, context) = mount_and_boot(&game_dir)?;
            for archive in vfs.archives() {
                println!(
                    "Mounted {} ({} records)",
                    archive.path.display(),
                    archive.members().len()
                );
            }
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
            let game_dir = resolve_game_dir(cli.game_dir.as_deref(), None)?;
            let vfs = mount_game_dir(&game_dir)?;
            let count = verify::verify_installation(&vfs).with_context(|| {
                format!(
                    "verifying installed scripts in '{}' (from {})",
                    game_dir.path.display(),
                    game_dir.source.describe()
                )
            })?;
            println!("{count} script sources and index digests match the native reference.");
        }
        Command::Asset { path } => {
            let game_dir = resolve_game_dir(cli.game_dir.as_deref(), None)?;
            let vfs = mount_game_dir(&game_dir)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    /// Build a minimal valid uncompressed/unencrypted NPA v1 archive with one file member.
    fn write_minimal_npa(path: &Path, member_name: &[u8], payload: &[u8]) -> Result<()> {
        let mut toc = Vec::new();
        toc.extend_from_slice(&(member_name.len() as u32).to_le_bytes());
        // With key1=0, key2=0, index=0: key_product=0, base=0, so byte[j] = name[j] + 4*j.
        for (j, &b) in member_name.iter().enumerate() {
            toc.push(b.wrapping_add((j as u8).wrapping_mul(4)));
        }
        toc.push(2); // FILE
        toc.extend_from_slice(&0u32.to_le_bytes()); // directory_id
        toc.extend_from_slice(&0u32.to_le_bytes()); // offset
        toc.extend_from_slice(&(payload.len() as u32).to_le_bytes()); // stored_len
        toc.extend_from_slice(&(payload.len() as u32).to_le_bytes()); // original_len

        let mut header = [0u8; 41];
        header[..7].copy_from_slice(b"NPA\x01\0\0\0");
        // key1 = 0, key2 = 0, compressed = 0, encrypted = 0
        header[17..21].copy_from_slice(&1u32.to_le_bytes()); // total records
        header[21..25].copy_from_slice(&0u32.to_le_bytes()); // dir_count
        header[25..29].copy_from_slice(&1u32.to_le_bytes()); // file_count
        header[37..41].copy_from_slice(&(toc.len() as u32).to_le_bytes()); // toc_size

        let mut bytes = Vec::with_capacity(header.len() + toc.len() + payload.len());
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(&toc);
        bytes.extend_from_slice(payload);
        fs::write(path, bytes)?;
        Ok(())
    }

    fn create_minimal_game_dir(root: &Path, sys_dir_name: &str, ini_name: &str) -> Result<()> {
        let sys_dir = root.join(sys_dir_name);
        let nss_dir = root.join("nss");
        fs::create_dir_all(&sys_dir)?;
        fs::create_dir_all(&nss_dir)?;
        // CP932 `[スクリプト]` + `start = nss/boot.nss`
        let mut ini = Vec::new();
        ini.extend_from_slice(b"[\x83\x58\x83\x4e\x83\x8a\x83\x76\x83\x67]\r\n");
        ini.extend_from_slice(b"start = nss/boot.nss\r\n");
        fs::write(sys_dir.join(ini_name), ini)?;
        fs::write(nss_dir.join("boot.nss"), b"\r\nchapter main {\r\n}\r\n")?;
        Ok(())
    }

    #[test]
    fn cli_preserves_all_subcommands_flags_and_ergonomic_defaults() {
        let parsed = Cli::try_parse_from(["chaos-interpreter", "--game-dir", "/games/ch", "boot"])
            .expect("boot parses");
        assert_eq!(parsed.game_dir, Some(PathBuf::from("/games/ch")));
        assert!(matches!(parsed.command, Some(Command::Boot)));

        let parsed = Cli::try_parse_from([
            "chaos-interpreter",
            "run",
            "--game-dir",
            "..",
            "--steps",
            "349",
            "--trace",
        ])
        .expect("run parses");
        assert_eq!(parsed.game_dir, Some(PathBuf::from("..")));
        assert!(matches!(
            parsed.command,
            Some(Command::Run {
                steps: 349,
                trace: true
            })
        ));

        let parsed =
            Cli::try_parse_from(["chaos-interpreter", "verify-index"]).expect("verify-index");
        assert_eq!(parsed.game_dir, None);
        assert!(matches!(parsed.command, Some(Command::VerifyIndex)));

        let parsed = Cli::try_parse_from(["chaos-interpreter", "verify-pixels", "--cpu-only"])
            .expect("verify-pixels");
        assert!(matches!(
            parsed.command,
            Some(Command::VerifyPixels { cpu_only: true })
        ));

        let parsed =
            Cli::try_parse_from(["chaos-interpreter", "--game-dir", "..", "asset", "cg/a.png"])
                .expect("asset");
        assert_eq!(parsed.game_dir, Some(PathBuf::from("..")));
        assert!(matches!(
            parsed.command,
            Some(Command::Asset { ref path }) if path == "cg/a.png"
        ));

        #[cfg(target_os = "linux")]
        {
            let parsed = Cli::try_parse_from([
                "chaos-interpreter",
                "play",
                "--trace",
                "--save-dir",
                "/tmp/saves",
            ])
            .expect("play flags");
            assert!(matches!(
                parsed.command,
                Some(Command::Play {
                    trace: true,
                    save_dir: Some(ref p),
                    dir: None,
                }) if p == Path::new("/tmp/saves")
            ));

            let parsed = Cli::try_parse_from(["chaos-interpreter", "play", "/games/ChäoS; HEAd"])
                .expect("play positional dir");
            assert!(matches!(
                parsed.command,
                Some(Command::Play {
                    trace: false,
                    save_dir: None,
                    dir: Some(ref p),
                }) if p == Path::new("/games/ChäoS; HEAd")
            ));

            // Passing both --game-dir and positional GAME_DIR is rejected cleanly.
            assert!(Cli::try_parse_from([
                "chaos-interpreter",
                "play",
                "--game-dir",
                "/games/a",
                "/games/b",
            ])
            .is_err());
            let parsed = Cli::try_parse_from([
                "chaos-interpreter",
                "--game-dir",
                "/games/a",
                "play",
                "/games/b",
            ])
            .expect("global --game-dir before subcommand parses");
            let Command::Play { dir, .. } = parsed.command.expect("play subcommand") else {
                unreachable!();
            };
            let conflict = resolve_game_dir_with(
                parsed.game_dir.as_deref(),
                dir.as_deref(),
                None,
                None,
                None,
                None,
            )
            .unwrap_err();
            assert!(format!("{conflict:#}").contains("cannot specify both --game-dir"));

            // No subcommand defaults to interactive play on Linux.
            let parsed = Cli::try_parse_from(["chaos-interpreter"]).expect("no subcommand");
            assert_eq!(parsed.game_dir, None);
            assert!(parsed.command.is_none());

            let parsed = Cli::try_parse_from(["chaos-interpreter", "--game-dir", "/games/ch"])
                .expect("game-dir with no subcommand");
            assert_eq!(parsed.game_dir, Some(PathBuf::from("/games/ch")));
            assert!(parsed.command.is_none());
        }
    }

    #[test]
    fn game_dir_resolution_precedence_and_auto_detection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cli_dir = tmp.path().join("cli_dir");
        let arg_dir = tmp.path().join("arg_dir");
        let env_dir = tmp.path().join("env_dir");
        let cwd_dir = tmp.path().join("cwd_dir");
        let invoked_dir = tmp.path().join("invoked_dir");
        let exe_dir = tmp.path().join("exe_dir");
        let empty_dir = tmp.path().join("empty_dir");

        for dir in [&cli_dir, &arg_dir, &env_dir, &empty_dir] {
            fs::create_dir_all(dir)?;
        }
        // Case-insensitive loose system/system.ini in cwd_dir, invoked_dir, and exe_dir.
        create_minimal_game_dir(&cwd_dir, "SYSTEM", "System.INI")?;
        create_minimal_game_dir(&invoked_dir, "system", "system.ini")?;
        create_minimal_game_dir(&exe_dir, "system", "system.ini")?;

        // 1. Explicit --game-dir beats env, cwd, exe.
        let env_os = env_dir.as_os_str();
        let resolved = resolve_game_dir_with(
            Some(&cli_dir),
            None,
            Some(env_os),
            Some(&cwd_dir),
            Some(&invoked_dir),
            Some(&exe_dir),
        )?;
        assert_eq!(resolved.path, cli_dir);
        assert_eq!(resolved.source, GameDirSource::CliFlag);

        // 2. Positional GAME_DIR beats env, cwd, exe.
        let resolved = resolve_game_dir_with(
            None,
            Some(&arg_dir),
            Some(env_os),
            Some(&cwd_dir),
            Some(&invoked_dir),
            Some(&exe_dir),
        )?;
        assert_eq!(resolved.path, arg_dir);
        assert_eq!(resolved.source, GameDirSource::CliArg);

        // 3. NSS_GAME_DIR beats cwd and exe.
        let resolved = resolve_game_dir_with(
            None,
            None,
            Some(env_os),
            Some(&cwd_dir),
            Some(&invoked_dir),
            Some(&exe_dir),
        )?;
        assert_eq!(resolved.path, env_dir);
        assert_eq!(resolved.source, GameDirSource::EnvVar);

        // 4. Empty NSS_GAME_DIR is ignored; falls through to cwd if it looks like a game dir.
        let empty_env = OsString::new();
        let resolved = resolve_game_dir_with(
            None,
            None,
            Some(empty_env.as_os_str()),
            Some(&cwd_dir),
            Some(&invoked_dir),
            Some(&exe_dir),
        )?;
        assert_eq!(resolved.path, cwd_dir);
        assert_eq!(resolved.source, GameDirSource::CurrentDir);

        // 5. Non-game cwd falls through to invoked executable dir (e.g. symlink inside game dir).
        let resolved = resolve_game_dir_with(
            None,
            None,
            None,
            Some(&empty_dir),
            Some(&invoked_dir),
            Some(&exe_dir),
        )?;
        assert_eq!(resolved.path, invoked_dir);
        assert_eq!(resolved.source, GameDirSource::ExecutableDir);

        // 6. Non-game cwd + non-game invoked dir falls through to resolved current_exe dir.
        let resolved = resolve_game_dir_with(
            None,
            None,
            None,
            Some(&empty_dir),
            Some(&empty_dir),
            Some(&exe_dir),
        )?;
        assert_eq!(resolved.path, exe_dir);
        assert_eq!(resolved.source, GameDirSource::ExecutableDir);

        // 7. invoked_exe_dir parses path-bearing argv[0] and ignores bare PATH command names.
        assert_eq!(
            invoked_exe_dir(Some(OsStr::new("chaos-interpreter")), Some(&empty_dir)),
            None
        );
        assert_eq!(
            invoked_exe_dir(Some(OsStr::new("./chaos-interpreter")), Some(&empty_dir)),
            Some(empty_dir.clone())
        );
        assert_eq!(
            invoked_exe_dir(Some(OsStr::new("sub/chaos-interpreter")), Some(&empty_dir)),
            Some(empty_dir.join("sub"))
        );
        let abs_link = invoked_dir.join("chaos-interpreter");
        assert_eq!(
            invoked_exe_dir(Some(abs_link.as_os_str()), Some(&empty_dir)),
            Some(invoked_dir.clone())
        );

        Ok(())
    }

    #[test]
    fn auto_detection_supports_npa_archives_and_unicode_space_paths() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let unicode_dir = tmp.path().join("日本語 フォルダ").join("ChäoS; HEAd");
        fs::create_dir_all(&unicode_dir)?;
        let ini = b"[\x83\x58\x83\x4e\x83\x8a\x83\x76\x83\x67]\r\nstart = nss/boot.nss\r\n";
        // Nitroplus `system.npa` stores `system.ini` under the archive name prefix `system`.
        write_minimal_npa(&unicode_dir.join("system.npa"), b"system.ini", ini)?;
        fs::create_dir_all(unicode_dir.join("nss"))?;
        fs::write(
            unicode_dir.join("nss").join("boot.nss"),
            b"\r\nchapter main {\r\n}\r\n",
        )?;

        assert!(looks_like_game_dir(&unicode_dir));
        let resolved = resolve_game_dir_with(None, None, None, Some(&unicode_dir), None, None)?;
        assert_eq!(resolved.path, unicode_dir);
        assert_eq!(resolved.source, GameDirSource::CurrentDir);

        let (_vfs, ctx) = mount_and_boot(&resolved)?;
        assert_eq!(ctx.files.len(), 1);
        Ok(())
    }

    #[test]
    fn game_dir_and_boot_errors_are_clear_and_actionable() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let empty_dir = tmp.path().join("not_a_game");
        let valid_dir = tmp.path().join("valid_game");
        fs::create_dir_all(&empty_dir)?;
        create_minimal_game_dir(&valid_dir, "system", "system.ini")?;
        let regular_file = tmp.path().join("some_file.ini");
        fs::write(&regular_file, b"not a dir")?;
        let missing_dir = tmp.path().join("does_not_exist");

        // Explicit nonexistent --game-dir fails clearly without falling back.
        let err = resolve_game_dir_with(
            Some(&missing_dir),
            None,
            None,
            Some(&valid_dir),
            Some(&valid_dir),
            Some(&valid_dir),
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("--game-dir"), "{msg}");
        assert!(msg.contains("does not exist"), "{msg}");

        // Explicit nonexistent NSS_GAME_DIR fails clearly without falling back to valid cwd.
        let err = resolve_game_dir_with(
            None,
            None,
            Some(missing_dir.as_os_str()),
            Some(&valid_dir),
            Some(&valid_dir),
            Some(&valid_dir),
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("NSS_GAME_DIR"), "{msg}");
        assert!(msg.contains("does not exist"), "{msg}");

        // Pointing --game-dir at a regular file fails clearly.
        let err =
            resolve_game_dir_with(Some(&regular_file), None, None, None, None, None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not a directory"), "{msg}");
        assert!(msg.contains("system/system.ini"), "{msg}");

        // Empty --game-dir "" fails clearly.
        let err = resolve_game_dir_with(
            Some(Path::new("")),
            None,
            None,
            Some(&valid_dir),
            None,
            None,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("empty game directory"), "{msg}");

        // Neither cwd nor exe_dir has system/system.ini -> clear actionable error.
        let other_empty = tmp.path().join("other_empty");
        fs::create_dir_all(&other_empty)?;
        let err =
            resolve_game_dir_with(None, None, None, Some(&empty_dir), None, Some(&other_empty))
                .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("system/system.ini"), "{msg}");
        assert!(msg.contains("--game-dir"), "{msg}");
        assert!(msg.contains("NSS_GAME_DIR"), "{msg}");
        assert!(msg.contains(&empty_dir.display().to_string()), "{msg}");
        assert!(msg.contains(&other_empty.display().to_string()), "{msg}");

        // Mounting an existing directory that lacks system/system.ini fails with actionable hint.
        let resolved = resolve_game_dir_with(Some(&empty_dir), None, None, None, None, None)?;
        let err = mount_and_boot(&resolved).err().expect("missing system.ini");
        let msg = format!("{err:#}");
        assert!(msg.contains("missing system/system.ini"), "{msg}");
        assert!(msg.contains("--game-dir"), "{msg}");
        assert!(msg.contains("NSS_GAME_DIR"), "{msg}");

        // Mounting a valid minimal game directory succeeds.
        let resolved = resolve_game_dir_with(Some(&valid_dir), None, None, None, None, None)?;
        let (_vfs, ctx) = mount_and_boot(&resolved)?;
        assert_eq!(ctx.files.len(), 1);
        Ok(())
    }

    #[test]
    fn save_dir_validation_rejects_empty_files_and_broken_symlinks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let existing_dir = tmp.path().join("saves");
        fs::create_dir_all(&existing_dir)?;
        let nonexistent_dir = tmp.path().join("new_saves").join("nested");
        let regular_file = tmp.path().join("not_a_dir");
        fs::write(&regular_file, b"x")?;

        validate_save_dir(&existing_dir)?;
        validate_save_dir(&nonexistent_dir)?;

        let err = validate_save_dir(Path::new("")).unwrap_err();
        assert!(format!("{err:#}").contains("--save-dir must not be empty"));

        let err = validate_save_dir(&regular_file).unwrap_err();
        assert!(format!("{err:#}").contains("is not a directory"));

        let err = validate_save_dir(&regular_file.join("child")).unwrap_err();
        assert!(format!("{err:#}").contains("accessing --save-dir"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let dir_link = tmp.path().join("saves_link");
            symlink(&existing_dir, &dir_link)?;
            validate_save_dir(&dir_link)?;

            let file_link = tmp.path().join("file_link");
            symlink(&regular_file, &file_link)?;
            let err = validate_save_dir(&file_link).unwrap_err();
            assert!(format!("{err:#}").contains("symlink to a non-directory"));

            let broken_link = tmp.path().join("broken_link");
            symlink(tmp.path().join("missing_target"), &broken_link)?;
            let err = validate_save_dir(&broken_link).unwrap_err();
            assert!(format!("{err:#}").contains("broken symlink"));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_japanese_space_game_dir_and_npa_work_while_broken_symlink_fails() -> Result<()> {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir()?;
        let real_dir = tmp.path().join("real_game");
        create_minimal_game_dir(&real_dir, "system", "system.ini")?;

        // Symlink with Japanese characters, spaces, and punctuation pointing to the game dir.
        let link_parent = tmp.path().join("テスト ゲーム");
        fs::create_dir_all(&link_parent)?;
        let link_dir = link_parent.join("ChäoS; HEAd 起動");
        symlink(&real_dir, &link_dir)?;

        let resolved = resolve_game_dir_with(None, None, None, Some(&link_dir), None, None)?;
        assert_eq!(resolved.path, link_dir);
        assert_eq!(resolved.source, GameDirSource::CurrentDir);
        let (_vfs, ctx) = mount_and_boot(&resolved)?;
        assert_eq!(ctx.files.len(), 1);

        // Canonical save directory hash matches whether addressed directly or via symlink.
        assert_eq!(
            DiskSaveStore::default_for_game_dir(&real_dir),
            DiskSaveStore::default_for_game_dir(&link_dir)
        );

        // A game directory with a symlinked `system.npa` also auto-detects and boots cleanly.
        let npa_target = tmp.path().join("packed_system.npa");
        let ini = b"[\x83\x58\x83\x4e\x83\x8a\x83\x76\x83\x67]\r\nstart = nss/boot.nss\r\n";
        write_minimal_npa(&npa_target, b"system.ini", ini)?;
        let symlink_npa_dir = tmp.path().join("symlink_npa_game");
        fs::create_dir_all(symlink_npa_dir.join("nss"))?;
        fs::write(
            symlink_npa_dir.join("nss").join("boot.nss"),
            b"\r\nchapter main {\r\n}\r\n",
        )?;
        symlink(&npa_target, symlink_npa_dir.join("system.npa"))?;
        assert!(looks_like_game_dir(&symlink_npa_dir));
        let resolved_npa =
            resolve_game_dir_with(None, None, None, Some(&symlink_npa_dir), None, None)?;
        let (_vfs, ctx) = mount_and_boot(&resolved_npa)?;
        assert_eq!(ctx.files.len(), 1);

        // A broken symlink passed via --game-dir fails with an actionable does-not-exist message.
        let broken = tmp.path().join("broken_link");
        symlink(tmp.path().join("missing_target"), &broken)?;
        let err = resolve_game_dir_with(Some(&broken), None, None, None, None, None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("does not exist"), "{msg}");
        Ok(())
    }
}
