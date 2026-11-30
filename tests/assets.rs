use anyhow::Result;
use nss_emulator::vfs::{guest_bytes, Asset, Vfs};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use tempfile::tempdir;

// One directory-free NPA, with the same pair of little-endian keys as ex.npa.
fn archive(entries: &[(&[u8], &[u8], u32)], compressed: bool, encrypted: bool) -> Vec<u8> {
    let mut toc = Vec::new();
    let mut payload = Vec::new();
    for (i, &(name, stored, original_len)) in entries.iter().enumerate() {
        toc.extend((name.len() as u32).to_le_bytes());
        let base = 0xe1u8
            .wrapping_add(0x96)
            .wrapping_add(0x7f)
            .wrapping_add(0x98);
        toc.extend(name.iter().enumerate().map(|(j, b)| {
            b.wrapping_add(base)
                .wrapping_add(i as u8)
                .wrapping_add(4 * j as u8)
        }));
        toc.push(2);
        toc.extend(0u32.to_le_bytes());
        toc.extend((payload.len() as u32).to_le_bytes());
        toc.extend((stored.len() as u32).to_le_bytes());
        toc.extend(original_len.to_le_bytes());
        payload.extend_from_slice(stored);
    }
    let count = (entries.len() as u32).to_le_bytes();
    let mut file = b"NPA\x01\0\0\0NAGATO!!".to_vec();
    file.extend([compressed as u8, encrypted as u8]);
    file.extend(count);
    file.extend([0; 4]);
    file.extend(count);
    file.extend([0; 8]);
    file.extend((toc.len() as u32).to_le_bytes());
    file.extend(toc);
    file.extend(payload);
    file
}

#[test]
fn mount_order_hash_collisions_and_loose_cp932_paths() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("one.dat"),
        archive(&[(b"ab", b"one", 3), (b"ba", b"two", 3)], false, false),
    )?;
    fs::write(
        root.path().join("two.npa"),
        archive(&[(b"ab", b"prefer", 6)], false, false),
    )?;
    fs::create_dir(root.path().join("cg"))?;
    fs::write(root.path().join("cg/ab"), b"loose")?;
    fs::write(root.path().join("cg/ソ.NSS"), b"script")?;
    let vfs = Vfs::mount(root.path())?;
    assert_eq!(vfs.resolve(b"./CG/AB")?.read_all()?, b"one");
    assert_eq!(vfs.resolve(b"cg/ba")?.read_all()?, b"two");
    assert_eq!(vfs.resolve(b"two/ab")?.read_all()?, b"prefer");
    let loose = vfs.resolve(&guest_bytes("file:CG\\ソ.nss")?)?;
    assert!(matches!(loose, Asset::Loose(_)));
    let mut stream = loose.open_stream()?;
    assert_eq!(stream.seek_guest_end(-2)?, 4);
    let mut suffix = String::new();
    stream.read_to_string(&mut suffix)?;
    assert_eq!(suffix, "pt");
    Ok(())
}

#[test]
fn decrypt_at_member_relative_cursor_and_stop_at_member_end() -> Result<()> {
    let root = tempdir()?;
    let data = vec![0xb9; 4200];
    fs::write(
        root.path().join("ex"),
        archive(&[(b"ba", &data, 4200), (b"ab", b"next", 4)], false, true),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let file = vfs.resolve(b"ex/ba")?;
    let whole = file.read_all()?;
    assert_eq!(&whole[..2], &[224, 223]);
    assert_eq!(&whole[4096..4100], &[224, 223, 0xb9, 0xb9]);
    let mut s = file.open_stream()?;
    s.seek(SeekFrom::Start(4094))?;
    let mut part = [0; 8];
    s.read_exact(&mut part)?;
    assert_eq!(part, &whole[4094..4102]);
    assert_eq!(s.seek_guest_end(2)?, 4198);
    assert_eq!(s.read(&mut part)?, 2);
    assert_eq!(s.read(&mut part)?, 0);
    assert_eq!(file.open_stream()?.stream_position()?, 0);
    Ok(())
}

#[test]
fn streams_expose_zlib_bytes_and_whole_reads_inflate() -> Result<()> {
    // Fixed vectors generated with the independent Python format reader's permutation.
    let zlib = hex_bytes(
        "789c2b484cce4e4d5148492c495428cf2cc950a8cac94c5248cc4b5148cd4b2eaa2c28c9cccf0300f5470d8e",
    );
    let cipher = hex_bytes(
        "8c8bb4b7ffd2d5d5c119d763603e7a699ab07d1069697d81e064af59666a81edf7edcba1d44a88dddee86301",
    );
    let plain = b"packed data with zlib and encryption";
    for (stored, encrypted) in [(&zlib, false), (&cipher, true)] {
        let root = tempdir()?;
        fs::write(
            root.path().join("ex"),
            archive(&[(b"ga", stored, plain.len() as u32)], true, encrypted),
        )?;
        let vfs = Vfs::mount(root.path())?;
        let file = vfs.resolve(b"ga")?;
        assert_eq!(file.read_all()?, plain);
        let mut bytes = Vec::new();
        file.open_stream()?.read_to_end(&mut bytes)?;
        assert_eq!(bytes, zlib);
    }
    Ok(())
}

fn hex_bytes(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn reject_truncated_member_at_mount() -> Result<()> {
    let root = tempdir()?;
    let mut data = archive(&[(b"ab", b"one", 3)], false, false);
    data.pop();
    fs::write(root.path().join("broken"), data)?;
    assert!(Vfs::mount(root.path()).is_err());
    Ok(())
}
