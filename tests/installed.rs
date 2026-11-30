use anyhow::{Context, Result};
use nss_emulator::script::vm::{Action, Value, Vm};
use nss_emulator::script::{verify, ScriptContext};
use nss_emulator::sound::Category;
use nss_emulator::vfs::{display_bytes, guest_bytes, Asset, Vfs};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

fn game_dir() -> PathBuf {
    std::env::var_os("NSS_GAME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
}

fn native_call_fields(action: &Action) -> String {
    match action {
        Action::LoadFont(args) => format!(
            "\tLoadFont\t{}",
            args.operands().map(display_bytes).join("\t")
        ),
        Action::CreateColor(args) => format!(
            "\tCreateColor\t{}",
            args.operands().map(display_bytes).join("\t")
        ),
        Action::Fade(args) => format!(
            "\tFade\t{}\t{}",
            display_bytes(&args.target),
            args.parameters()
                .into_iter()
                .flatten()
                .map(display_bytes)
                .collect::<Vec<_>>()
                .join("\t")
        ),
        Action::CreateSound {
            name,
            category,
            path,
        } => format!(
            "\tCreateSound\t{}\t{}\t{}",
            display_bytes(name),
            display_bytes(category),
            display_bytes(path)
        ),
        Action::SetVolume {
            target,
            duration_ms,
            volume,
            ease,
        } => format!(
            "\tSetVolume\t{}\t{duration_ms}\t{volume}\t{}",
            display_bytes(target),
            ease.as_deref().map(display_bytes).unwrap_or_default()
        ),
        Action::SetAlias { target, alias } => format!(
            "\tSetAlias\t{}\t{}",
            display_bytes(target),
            display_bytes(alias)
        ),
        Action::Request { target, verb } => format!(
            "\tRequest\t{}\t{}",
            display_bytes(target),
            display_bytes(verb)
        ),
        Action::SetLoopPoint {
            target,
            start_ms,
            end_ms,
        } => format!(
            "\tSetLoopPoint\t{}\t{start_ms}\t{end_ms}",
            display_bytes(target)
        ),
        _ => String::new(),
    }
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn boot_dispatch_and_scene_match_x86_through_the_load_box_font_lock() -> Result<()> {
    let root = game_dir();
    let vfs = Vfs::mount(&root)?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_vfs(&ctx, &vfs);
    let font_name = guest_bytes("フォント１Ａ")?;
    let mut registered_handles = Vec::new();
    let mut rows = include_str!("../fixtures/boot_dispatch.tsv")
        .lines()
        .skip(1)
        .peekable();
    while let Some(row) = rows.next() {
        let result = loop {
            match vm.step() {
                Ok(Some(step)) if step.action == Action::Return => continue,
                result => break result,
            }
        };
        let (frame, pc, fields) = match result {
            Ok(Some(step)) => {
                assert!(rows.peek().is_some(), "expected boot to stop at {row}");
                if matches!(&step.action, Action::CreateSound { name, .. } if name == b"CH00") {
                    for (key, value) in [
                        (
                            "#SYSTEM_product_code",
                            Value::Text(b"CHAOS;HEAD TRIAL WEB VERSION2".into()),
                        ),
                        ("#SYSTEM_loading_image_x", Value::Number(1280.)),
                        ("$SYSTEM_spt_name", Value::Text(b"boot".into())),
                        ("$BGM_Init", Value::Number(1.)),
                        ("$音楽データ", Value::Text(b"CH00".into())),
                        ("$場所指定", Value::Text(b"sound/bgm/CH00".into())),
                    ] {
                        assert_eq!(vm.variables.get(&guest_bytes(key)?), Some(&value));
                    }
                    let sound = vm.sounds().unwrap().get(b"CH00").unwrap();
                    assert!(!sound.locked);
                    assert_eq!(sound.volume, 1000);
                    assert!(sound.alias.is_none() && sound.loop_points_ms.is_none());
                }
                if step.pc == 18072 && ctx.frame(step.frame).name == b"InitBGM" {
                    assert!(
                        matches!(step.action, Action::Call(id) if ctx.frame(id).name == b"CreateBGM")
                    );
                    assert_eq!(
                        vm.variables.get(&guest_bytes("$音楽データ")?),
                        Some(&Value::Text(b"CH01".into()))
                    );
                    let sounds = vm.sounds().unwrap();
                    let sound = sounds.get(b"@CH00").unwrap();
                    assert!(std::ptr::eq(sound, sounds.get(b"CH00").unwrap()));
                    assert_eq!(sound.category, Category::Bgm);
                    let mut signature = [0; 4];
                    sound
                        .asset
                        .as_ref()
                        .unwrap()
                        .open_stream()?
                        .read_exact(&mut signature)?;
                    assert_eq!(&signature, b"OggS");
                    assert_eq!(sound.volume, 0);
                    assert_eq!(sound.loop_points_ms, Some((2981, 43832)));
                    assert!(sounds.get(b"CH01").is_none());
                }
                if ctx.frame(step.frame).name == b"LoadBox" {
                    // Native state on return from each statement, including wait=true at 1276.
                    let expected = match step.pc {
                        1214 => Some([(255, false), (255, false)]),
                        1244 => Some([(0, false), (255, false)]),
                        1276 => Some([(0, false), (0, false)]),
                        1307 => Some([(0, true), (0, false)]),
                        1333 => Some([(0, true), (0, true)]),
                        _ => None,
                    };
                    if let Some(expected) = expected {
                        let actual = [b"@box11", b"@box12"].map(|target| {
                            let rect = vm.scene().unwrap().rectangle(target).unwrap();
                            (rect.opacity, rect.locked)
                        });
                        assert_eq!(actual, expected, "{row}");
                    }
                    if matches!(step.pc, 1361 | 1598) {
                        let scene = vm.scene().unwrap();
                        assert_eq!(scene.fonts().len(), 1);
                        let font = scene.font(&font_name).context("missing LoadBox font")?;
                        assert_eq!(font.name, font_name);
                        assert!(font.alias.is_none());
                        assert_eq!(font.locked, step.pc == 1598);
                        assert_eq!(font.face, b"ArialTahomaUnicod MS");
                        assert_eq!((font.size, font.weight, font.direction), (20, 500, 0x101));
                        assert_eq!((font.fill_rgb, font.outline_rgb), (0xffffff, 0));
                        let handles: Vec<_> = font.glyphs.iter().map(|g| g.handle).collect();
                        if step.pc == 1361 {
                            assert_eq!(handles.len(), 75);
                            assert!(!handles.contains(&0));
                            assert_eq!(handles.iter().collect::<HashSet<_>>().len(), 75);
                            // The reference digest follows the x86 resource's handles to the
                            // cache and hashes their ordered CP932 codes as big-endian u16s.
                            let mut digest = Sha256::new();
                            for glyph in &font.glyphs {
                                digest.update(glyph.code.to_be_bytes());
                            }
                            assert_eq!(
                                format!("{:x}", digest.finalize()),
                                "9495f2989adfc042f6482e9961e6310cd57e898a8de6c89052827e8db287082c"
                            );
                            registered_handles = handles;
                        } else {
                            assert_eq!(handles, registered_handles);
                        }
                    }
                } else if let Action::Request { target, .. } = &step.action {
                    let sound = vm
                        .sounds()
                        .unwrap()
                        .get(target)
                        .context("missing lock target")?;
                    assert!(
                        sound.locked,
                        "expected {} to be locked",
                        display_bytes(target)
                    );
                }
                (step.frame, step.pc, native_call_fields(&step.action))
            }
            Err(e) => {
                assert!(
                    rows.peek().is_none()
                        && format!("{e:#}")
                            .contains("unsupported assignment \"#play_speed_plus+=0\""),
                    "unexpected stop at {row}: {e:#}"
                );
                let (frame, pc) = vm.position().context("lost the calling frame")?;
                (frame, pc, String::new())
            }
            Ok(None) => anyhow::bail!("boot ended before {row}"),
        };
        let name = display_bytes(&ctx.frame(frame).name);
        assert_eq!(format!("{}\t{name}\t{pc}{fields}", frame.slot), row);
    }

    assert_eq!(vm.variables.get(b"$BOX_Init"), Some(&Value::Number(1.)));
    let scene = vm.scene().unwrap();
    assert!(scene.font(&font_name).unwrap().locked);
    assert_eq!(scene.rectangles().len(), 2);
    // SHA-256 of each original x86 surface's visible BGRA rows after LoadBox returns.
    for (rect, (name, y, height, hash)) in scene.rectangles().iter().zip([
        (
            "box11",
            0,
            50,
            "e7725955bf2aeb00256b3826a660221203307b29ff185e3bcfab8a2aba47bea3",
        ),
        (
            "box12",
            470,
            130,
            "0a1db95619e859eb71f945ae868cd863d05f052ea5144983611728bb38d9c26a",
        ),
    ]) {
        assert_eq!(rect.name, name.as_bytes());
        assert_eq!(rect.alias.as_deref(), Some(name.as_bytes()));
        assert!(rect.locked);
        assert_eq!(
            (rect.priority, rect.x, rect.y, rect.opacity),
            (20000, 0, y, 0)
        );
        let surface = &rect.surface;
        assert_eq!(
            (surface.width, surface.height, surface.argb),
            (800, height, 0xff000000)
        );
        let row = surface.argb.to_le_bytes().repeat(surface.width as usize);
        let mut digest = Sha256::new();
        for _ in 0..surface.height {
            digest.update(&row);
        }
        assert_eq!(format!("{:x}", digest.finalize()), hash, "{name}");
    }
    let sounds = vm.sounds().unwrap();
    assert_eq!(sounds.objects().len(), 33);
    for sound in sounds.objects() {
        assert!(
            sound.locked,
            "expected {} to stay locked",
            display_bytes(&sound.name)
        );
        assert_eq!(sound.alias.as_deref(), Some(sound.name.as_slice()));
        assert_eq!(sound.volume, 0);
        let expected_category = if sound.name.starts_with(b"CH_ED_") {
            Category::Se
        } else {
            Category::Bgm
        };
        assert_eq!(sound.category, expected_category);
        let filename = format!("{}.ogg", display_bytes(&sound.name).to_ascii_lowercase());
        let expected = root.join("sound/bgm").join(filename);
        assert!(
            matches!(&sound.asset, Some(Asset::Loose(path)) if path == &expected),
            "expected {}",
            expected.display()
        );
    }
    assert!(sounds.get(b"@CH01").unwrap().loop_points_ms.is_none());
    Ok(())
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
