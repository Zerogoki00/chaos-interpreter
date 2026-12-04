use anyhow::Result;
use chaos_interpreter::scene::TextureSource;
use chaos_interpreter::script::{vm::Vm, ScriptContext};
use chaos_interpreter::sound::Category;
use chaos_interpreter::vfs::{guest_bytes, Asset, Vfs};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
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
fn texture_decodes_the_compressed_archive_member_before_a_loose_file() -> Result<()> {
    let root = tempdir()?;
    let jpg = include_bytes!("../fixtures/three_by_two.jpg");
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(jpg)?;
    fs::write(
        root.path().join("cg.npa"),
        archive(
            &[(b"image.bin", &encoder.finish()?, jpg.len() as u32)],
            true,
            false,
        ),
    )?;
    fs::create_dir(root.path().join("cg"))?;
    fs::write(root.path().join("cg/image.bin"), b"loose")?;
    fs::write(
        root.path().join("test.nss"),
        b"\nchapter main { CreateTexture(\"logo\", 100, 0, 0, \"CG/Image.Bin\"); }\n",
    )?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    vm.step()?.unwrap();
    let logo = vm.scene().unwrap().texture(b"logo").unwrap();
    assert!(matches!(
        logo.source,
        TextureSource::Asset(Asset::Packed(ref packed)) if packed.member().name == b"image.bin"
    ));
    assert_eq!(
        (logo.surface.width, logo.surface.height, logo.surface.stride),
        (3, 2, 12)
    );
    Ok(())
}

#[test]
fn scene_movie_uses_a_loose_path_even_when_the_archive_contains_a_match() -> Result<()> {
    let root = tempdir()?;
    let video = include_bytes!("../fixtures/movie_timestamps.nut");
    fs::create_dir(root.path().join("dx"))?;
    let path = root.path().join("dx/ソ 01.ngs");
    fs::write(&path, video)?;
    fs::write(
        root.path().join("dx.npa"),
        archive(
            &[
                (&guest_bytes("ソ 01.ngs")?, b"junk", 4),
                (b"only.ngs", video, video.len() as u32),
            ],
            false,
            false,
        ),
    )?;
    fs::write(
        root.path().join("test.nss"),
        guest_bytes(
            r#"
            chapter main {
                $path="DX/ソ 01.NGS";
                CreateMovie("clip", 12, INRIGHT, INBOTTOM, tRuE, FaLsE, $path);
                SetAlias("clip", "active");
                Request("@active", Lock);
                CreateColor("clip", 5, 0, 0, 4, 1, BLACK);
                CreateMovie("archive", 1, 0, 0, true, false, "dx/only.ngs");
            }
        "#,
        )?
        .as_ref(),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    while vm.step()?.is_some() {}
    let scene = vm.scene().unwrap();
    let movie = scene.movie(b"@active").unwrap();
    assert_eq!((movie.priority, movie.x, movie.y), (12, 796, 598));
    assert_eq!(movie.path(), path);
    assert!(movie.looping && movie.locked);
    assert_eq!((movie.surface().width, movie.surface().height), (4, 2));
    assert!(scene.rectangle(b"clip").is_none());
    assert!(scene.movie(b"archive").is_none());
    Ok(())
}

#[test]
fn sound_tries_each_suffix_through_the_archive_and_loose_resolver() -> Result<()> {
    const PCM: &[u8] = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x40\x1f\0\0\x01\0\x08\0data\x02\0\0\0\x80\x80";
    let root = tempdir()?;
    fs::create_dir(root.path().join("s"))?;
    for filename in ["EXACT", "Wave.WAV", "packed.ogg"] {
        fs::write(root.path().join("s").join(filename), PCM)?;
    }
    let entries = [b"exact.wav".as_slice(), b"wave.ogg", b"packed.ogg"]
        .map(|name| (name, PCM, PCM.len() as u32));
    fs::write(root.path().join("s.npa"), archive(&entries, false, false))?;
    fs::write(
        root.path().join("test.nss"),
        br#"
chapter main {
    CreateSound("one", BGM, "s/exact");
    CreateSound("two", SE, "s/wave");
    CreateSound("three", VOICE2, "s/PACKED");
    CreateSound("missing", BGM, "s/missing");
    CreateSound("missing_child", BGM, "s/exact/child");
}
"#,
    )?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    for _ in 0..10 {
        if vm.step()?.is_none() {
            break;
        }
    }
    assert!(vm.position().is_none());
    let sounds = vm.sounds().unwrap();
    assert_eq!(sounds.objects().len(), 3);
    for (name, expected) in [(b"one", "s/EXACT"), (b"two", "s/Wave.WAV")] {
        let sound = sounds.get(name).unwrap();
        assert!(
            matches!(&sound.asset, Some(Asset::Loose(path)) if path == &root.path().join(expected))
        );
    }
    let packed = sounds.get(b"three").unwrap();
    assert_eq!(packed.category, Category::Voice);
    let asset = packed.asset.as_ref().unwrap();
    assert!(matches!(asset, Asset::Packed(packed) if packed.member().name == b"packed.ogg"));
    let mut header = [0; 4];
    asset.open_stream()?.read_exact(&mut header)?;
    assert_eq!(&header, b"RIFF");
    assert!(sounds.get(b"missing").is_none());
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

#[test]
fn asset_and_stream_are_send_sync_static_across_threads() -> Result<()> {
    use chaos_interpreter::scene::Sound;
    use chaos_interpreter::sound::SoundSource;
    use chaos_interpreter::vfs::{AssetStream, PackedAsset};

    fn assert_send_sync_static<T: Send + Sync + 'static>() {}
    assert_send_sync_static::<Vfs>();
    assert_send_sync_static::<PackedAsset>();
    assert_send_sync_static::<Asset>();
    assert_send_sync_static::<AssetStream>();
    assert_send_sync_static::<SoundSource>();
    assert_send_sync_static::<Sound>();

    let root = tempdir()?;
    let loose_bytes = b"loose audio stream payload";
    fs::write(root.path().join("loose.bin"), loose_bytes)?;

    let cipher = hex_bytes(
        "8c8bb4b7ffd2d5d5c119d763603e7a699ab07d1069697d81e064af59666a81edf7edcba1d44a88dddee86301",
    );
    let plain = b"packed data with zlib and encryption";
    let raw_data = vec![0xb9; 4200];
    fs::write(
        root.path().join("ex"),
        archive(&[(b"ga", &cipher, plain.len() as u32)], true, true),
    )?;
    fs::write(
        root.path().join("raw.npa"),
        archive(&[(b"ba", &raw_data, 4200)], false, true),
    )?;

    // Resolve owned Assets and open AssetStreams, then drop Vfs before spawning the thread.
    let (loose, compressed, encrypted, expected_encrypted, mut loose_stream, mut packed_stream) = {
        let vfs = Vfs::mount(root.path())?;
        let loose = vfs.resolve(b"loose.bin")?;
        let compressed = vfs.resolve(b"ex/ga")?;
        let encrypted = vfs.resolve(b"raw/ba")?;
        let expected_encrypted = encrypted.read_all()?;
        let loose_stream = loose.open_stream()?;
        let packed_stream = encrypted.open_stream()?;
        (
            loose,
            compressed,
            encrypted,
            expected_encrypted,
            loose_stream,
            packed_stream,
        )
    };

    let compressed_clone = compressed.clone();
    let handle = std::thread::spawn(move || -> Result<()> {
        assert_eq!(loose.read_all()?, loose_bytes);
        assert_eq!(compressed.read_all()?, plain);
        assert_eq!(compressed_clone.read_all()?, plain);
        assert!(compressed.to_string().contains(":: ga"));

        let mut fresh_stream = encrypted.open_stream()?;
        fresh_stream.seek(SeekFrom::Start(4094))?;
        let mut window = [0; 8];
        fresh_stream.read_exact(&mut window)?;
        assert_eq!(window, &expected_encrypted[4094..4102]);

        assert_eq!(
            loose_stream.seek_guest_end(-7)?,
            loose_bytes.len() as u64 - 7
        );
        let mut tail = Vec::new();
        loose_stream.read_to_end(&mut tail)?;
        assert_eq!(tail, b"payload");

        assert_eq!(packed_stream.seek_guest_end(4)?, 4196);
        let mut packed_tail = Vec::new();
        packed_stream.read_to_end(&mut packed_tail)?;
        assert_eq!(packed_tail, &expected_encrypted[4196..]);
        Ok(())
    });
    handle.join().expect("asset worker thread panicked")?;
    Ok(())
}
