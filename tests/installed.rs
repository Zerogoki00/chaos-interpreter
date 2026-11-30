use anyhow::{Context, Result};
use nss_emulator::script::{verify, ScriptContext};
use nss_emulator::vfs::{guest_bytes, Asset, Vfs};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn game_dir() -> PathBuf {
    std::env::var_os("NSS_GAME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn all_native_indexes_and_configured_boot() -> Result<()> {
    let vfs = Vfs::mount(&game_dir())?;
    assert_eq!(verify::verify_installation(&vfs)?, 260);
    let ctx = ScriptContext::boot(&vfs)?;
    let counts: Vec<_> = ctx
        .files
        .iter()
        .map(|file| verify::counts(&file.frames))
        .collect();
    assert_eq!(
        counts,
        [
            [1, 0, 0, 19, 0, 0, 0],
            [0, 0, 0, 41, 0, 0, 0],
            [0, 0, 0, 36, 0, 0, 0]
        ]
    );
    let entry = ctx.frame(ctx.entry);
    assert_eq!((entry.body, entry.begin, entry.end), (445, 445, 2878));
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn installed_archive_matches_reference_reader() -> Result<()> {
    let root = game_dir();
    let vfs = Vfs::mount(&root)?;
    let archive = vfs
        .archives()
        .find(|a| a.path.ends_with("ex.npa"))
        .context("missing ex.npa")?;
    let mut digest = Sha256::new();
    // Same ordered fields as an independent export from nss_analysis/npa_tool.py.
    for member in archive.members() {
        digest.update([if member.is_directory { 1 } else { 2 }]);
        digest.update((member.name.len() as u32).to_le_bytes());
        digest.update(&member.name);
        for field in [
            member.hash,
            member.directory_id,
            member.offset,
            member.stored_len,
            member.original_len,
        ] {
            digest.update(field.to_le_bytes());
        }
    }
    assert_eq!(archive.members().len(), 2941);
    assert_eq!(
        format!("{:x}", digest.finalize()),
        "945a27b895afa16734baae66fda98c0571a76f87b8d34ddb7b48ea5ba2e1f926"
    );
    for (filename, expected) in [
        (
            "cg/bg/bg039_01_2_松濤_優愛.png",
            "cb0a018ab74f00fad4261111074285831d7b287f8bba273ea00200a816c2f6e2",
        ),
        (
            "cg/bg/bg039_02_1_松濤_優愛.png",
            "b651d41e7cb3f1fe2874230b4d0fe978c47774e2ce373876d1d1bc8b207fab0c",
        ),
    ] {
        let resolved = vfs.resolve(&guest_bytes(filename)?)?;
        assert!(matches!(resolved, Asset::Packed(_, m) if m.hash == 0x47acf37f));
        let bytes = resolved.read_all()?;
        assert_ne!(bytes, std::fs::read(root.join(filename))?);
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), expected);
    }
    Ok(())
}
