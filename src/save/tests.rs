use super::codec::{base64_decode, base64_encode, GuestBytes};
use super::Snapshot;
use anyhow::Result;

#[test]
fn guest_bytes_round_trips_utf8_and_arbitrary_cp932() -> Result<()> {
    let ascii = GuestBytes(b"nss/boot.nss".to_vec());
    let json = serde_json::to_string(&ascii)?;
    assert_eq!(json, "\"nss/boot.nss\"");
    assert_eq!(serde_json::from_str::<GuestBytes>(&json)?, ascii);

    // Raw CP932 bytes including non-UTF-8 sequences and standalone 0xA0.
    let cp932 = GuestBytes(vec![0x94, 0x77, 0x8C, 0x69, 0xA0, 0xFF]);
    let json = serde_json::to_string(&cp932)?;
    assert!(json.contains("\"hex\""), "{json}");
    assert_eq!(serde_json::from_str::<GuestBytes>(&json)?, cp932);
    Ok(())
}

#[test]
fn base64_round_trips_all_lengths_and_rejects_malformed() -> Result<()> {
    for len in 0..=16 {
        let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
        let encoded = base64_encode(&data);
        assert_eq!(base64_decode(&encoded)?, data);
    }
    assert!(base64_decode("abc").is_err());
    assert!(base64_decode("ab=d").is_err());
    assert!(base64_decode("!!!!").is_err());
    Ok(())
}

#[test]
fn snapshot_rejects_unknown_schema_version() {
    let bad = br#"{"schema_version":999,"guest_time_ms":0,"variables":{"scenario":[],"common":[],"random_seed":0},"backlog":{"word_in_row":30,"code_units":[],"current_col":0,"rows":0,"lines":0,"enabled":false,"dirty":false,"entries":[]},"vm":{"next_instance":1,"chapters":[],"processes":[],"locals":[],"running":0,"next_process":0,"pointer_position":null},"scene":null}"#;
    let err = Snapshot::from_json_bytes(bad).unwrap_err().to_string();
    assert!(err.contains("999"), "{err}");
}

#[test]
fn restore_and_restart_reuse_font_engine_cache_and_config() -> Result<()> {
    use crate::script::{vm::Vm, ScriptContext};
    use crate::vfs::Vfs;
    use std::{fs, rc::Rc, sync::Arc};
    use tempfile::tempdir;

    let dir = tempdir()?;
    fs::write(
        dir.path().join("main.nss"),
        b"\nchapter main {\n    CreateColor(\"c\", 1, 0, 0, 8, 8, WHITE);\n    WaitKey();\n}\n",
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    while vm.step()?.is_some() {}

    let font_ptr = Rc::as_ptr(&vm.gameplay.scene.as_ref().unwrap().font_engine);
    let snap = vm.save_snapshot()?;
    vm.restore_snapshot(&snap)?;
    assert_eq!(
        Rc::as_ptr(&vm.gameplay.scene.as_ref().unwrap().font_engine),
        font_ptr,
        "restore_snapshot must reuse live FontEngine cache"
    );
    vm.restart_entry(&ctx)?;
    assert_eq!(
        Rc::as_ptr(&vm.gameplay.scene.as_ref().unwrap().font_engine),
        font_ptr,
        "restart_entry must reuse live FontEngine cache"
    );
    Ok(())
}

#[test]
fn restore_rejects_oversized_backlog_without_mutating_vm() -> Result<()> {
    use crate::backlog::MAX_BACKLOG_CODE_UNITS;
    use crate::script::{vm::Vm, ScriptContext};
    use crate::vfs::Vfs;
    use std::{fs, sync::Arc};
    use tempfile::tempdir;

    let dir = tempdir()?;
    fs::write(
        dir.path().join("main.nss"),
        b"\nchapter main { WaitKey(); }\n",
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    while vm.step()?.is_some() {}

    let mut snap = vm.save_snapshot()?;
    snap.backlog.code_units = vec![b'A' as u16; MAX_BACKLOG_CODE_UNITS + 1];
    let err = vm.restore_snapshot(&snap).unwrap_err().to_string();
    assert!(err.contains("code units"), "{err}");
    assert!(vm.backlog.is_empty());

    // Also reject a single BacklogEntry whose byte payload exceeds the backlog byte cap.
    let mut entry_snap = vm.save_snapshot()?;
    entry_snap
        .backlog
        .entries
        .push(super::schema::SavedBacklogEntry {
            text: GuestBytes(vec![b'x'; MAX_BACKLOG_CODE_UNITS * 4 + 1]),
            voice_path: None,
            voice_class: None,
        });
    let err = vm.restore_snapshot(&entry_snap).unwrap_err().to_string();
    assert!(err.contains("entries exceed"), "{err}");
    assert!(vm.backlog.is_empty());
    Ok(())
}
