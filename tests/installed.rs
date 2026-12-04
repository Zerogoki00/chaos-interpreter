use anyhow::{Context, Result};
use chaos_interpreter::scene::{Scene, TextureSource};
use chaos_interpreter::script::vm::{Action, Value, Vm};
use chaos_interpreter::script::{verify, ScriptContext};
use chaos_interpreter::sound::Category;
use chaos_interpreter::vfs::{display_bytes, guest_bytes, Asset, Vfs};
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
        Action::CreateTexture(args) => format!(
            "\tCreateTexture\t{}",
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
fn fresh_boot_matches_x86_through_the_four_logo_textures() -> Result<()> {
    compare_boot(None)
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn boot_with_saved_play_speed_matches_x86_through_the_four_logo_textures() -> Result<()> {
    compare_boot(Some((1., 7.)))
}

#[track_caller]
fn assert_play_speeds(vm: &Vm, backup: Option<f64>, speed: Option<f64>) {
    for (name, expected) in [
        (b"#play_speed_plus".as_slice(), backup),
        (b"#SYSTEM_play_speed", speed),
    ] {
        assert_eq!(
            vm.variables.get(name),
            expected.map(Value::Number).as_ref(),
            "{}",
            display_bytes(name)
        );
    }
}

fn check_boot_logo_textures(scene: &Scene, root: &Path) -> Result<()> {
    assert_eq!(scene.textures().len(), 4);
    // Hash all visible BGRA bytes from the registered x86 sprite surfaces.
    for (name, source, has_alpha, pixels_sha256) in [
        (
            "タイトルニトロプラス",
            "cg/sys/title/boot_nitroplus.jpg",
            false,
            "a4d8ec4516354aec3557dea6ffaa1cb4443b9f94515044087084bdad240fc278",
        ),
        (
            "タイトル5GK",
            "cg/sys/title/boot_5gk.jpg",
            false,
            "830812390dd31f1141066b5e8f23b0437e665491526e792d8c8715d6df5a2d86",
        ),
        (
            "タイトルCW",
            "cg/sys/title/boot_CW.png",
            true,
            "bb73c5fd5c0f0a603525c15d1b6352bbe65b703cd24b3e70f90bf877719a3388",
        ),
        (
            "タイトル注意事項",
            "cg/sys/title/注意事項.jpg",
            false,
            "830cff181c047b3d325141877a6c327e0a94eac80762769d5a7ae8ed551b27ca",
        ),
    ] {
        let guest_name = guest_bytes(name)?;
        let texture = scene
            .texture(&guest_name)
            .with_context(|| format!("missing logo texture {name}"))?;
        assert_eq!(texture.name.as_slice(), guest_name.as_ref());
        assert!(texture.alias.is_none());
        assert!(!texture.locked);
        assert_eq!(
            (texture.priority, texture.x, texture.y, texture.opacity),
            (100, 0, 0, 255)
        );
        let path = root.join(source);
        assert!(
            matches!(&texture.source, TextureSource::Asset(Asset::Loose(p)) if p == &path),
            "{source}"
        );
        let surface = &texture.surface;
        assert_eq!(
            (surface.width, surface.height, surface.stride),
            (800, 600, 3200)
        );
        assert_eq!(surface.has_alpha, has_alpha, "{name}");
        assert_eq!(surface.pixels.len(), 600 * 3200);
        assert_eq!(
            format!("{:x}", Sha256::digest(&surface.pixels)),
            pixels_sha256,
            "{name}"
        );
    }
    Ok(())
}

fn compare_boot(saved_speeds: Option<(f64, f64)>) -> Result<()> {
    let root = game_dir();
    let vfs = Vfs::mount(&root)?;
    let ctx = ScriptContext::boot(&vfs)?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let font_name = guest_bytes("フォント１Ａ")?;
    let title_color = guest_bytes("タイトルカラー")?;
    let mut registered_handles = Vec::new();
    let mut rows: Vec<_> = include_str!("../fixtures/boot_dispatch.tsv")
        .lines()
        .skip(1)
        .collect();
    if let Some((backup, speed)) = saved_speeds {
        vm.variables
            .set(b"#play_speed_plus", Value::Number(backup))?;
        vm.variables
            .set(b"#SYSTEM_play_speed", Value::Number(speed))?;
        // The saved-profile x86 capture differs only in the taken branch in main.
        let fallback = rows
            .iter()
            .position(|&row| row == "0\tmain\t1472")
            .context("missing fresh play-speed assignment in boot trace")?;
        rows.splice(fallback..=fallback, ["0\tmain\t1343", "0\tmain\t1390"]);
    }
    let (old_backup, old_speed) = saved_speeds.unzip();
    let initial_speed = Some(old_speed.unwrap_or(3.));
    let backup_after_branch = initial_speed;
    let mut rows = rows.into_iter().peekable();
    while let Some(row) = rows.next() {
        // The last native row records dispatch at the first wildcard Fade,
        // before it hides the four registered logos.
        let checkpoint = rows.peek().is_none();
        if checkpoint {
            check_boot_logo_textures(vm.scene().unwrap(), &root)?;
        }
        let result = loop {
            match vm.step() {
                Ok(Some(step)) if step.action == Action::Return => continue,
                result => break result,
            }
        };
        let (frame, pc, fields) = match result {
            Ok(Some(step)) => {
                match (ctx.frame(step.frame).name.as_slice(), step.pc) {
                    (b"main", 1030) => assert_play_speeds(&vm, old_backup, initial_speed),
                    (b"main", 1212) => {
                        assert_play_speeds(&vm, Some(old_backup.unwrap_or(0.)), initial_speed);
                    }
                    (b"main", 1238) => {
                        assert_eq!(step.action, Action::Branch(saved_speeds.is_some()))
                    }
                    (b"main", 1343 | 1472) => {
                        assert_play_speeds(&vm, backup_after_branch, initial_speed)
                    }
                    (b"main", 1390) => assert_eq!(step.action, Action::Skip),
                    (b"main", 1612) => assert_play_speeds(&vm, backup_after_branch, Some(3.)),
                    (b"main", 1732 | 1798) => {
                        let rect = vm
                            .scene()
                            .unwrap()
                            .rectangle(&title_color)
                            .context("missing title color")?;
                        assert_eq!(rect.opacity, if step.pc == 1732 { 255 } else { 0 });
                    }
                    (b"TitleCongratulations", 3244) => {
                        assert_eq!(step.action, Action::Branch(false))
                    }
                    (b"main", 1994) => assert!(vm.variables.get(b"$Logo").is_none()),
                    (b"TitleLogo", 11393) => {
                        assert_eq!(vm.variables.get(b"$Logo"), Some(&Value::Number(0.)))
                    }
                    (b"TitleLogo", 11409) => assert_eq!(step.action, Action::Branch(true)),
                    _ => {}
                }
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
                if let Action::CreateTexture(args) = &step.action {
                    let scene = vm.scene().unwrap();
                    assert!(scene.texture(args.operands()[0]).is_some(), "{row}");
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
                let fields = if checkpoint {
                    assert!(matches!(step.action, Action::Fade(_)), "{row}");
                    assert!(vm
                        .scene()
                        .unwrap()
                        .textures()
                        .iter()
                        .all(|t| t.opacity == 0));
                    String::new()
                } else {
                    native_call_fields(&step.action)
                };
                (step.frame, step.pc, fields)
            }
            Err(e) => return Err(e).with_context(|| format!("native prefix row {row}")),
            Ok(None) => anyhow::bail!("boot ended before {row}"),
        };
        let name = display_bytes(&ctx.frame(frame).name);
        assert_eq!(format!("{}\t{name}\t{pc}{fields}", frame.slot), row);
    }

    assert_eq!(vm.variables.get(b"$BOX_Init"), Some(&Value::Number(1.)));
    assert_play_speeds(&vm, backup_after_branch, Some(3.));
    for (key, value) in [
        (b"$PLACE_title".as_slice(), 1.),
        (b"$SYSTEM_menu_lock", 1.),
        (b"$TitleSelect", 0.),
        (b"$Logo", 0.),
    ] {
        assert_eq!(
            vm.variables.get(key),
            Some(&Value::Number(value)),
            "{}",
            display_bytes(key)
        );
    }
    let scene = vm.scene().unwrap();
    assert!(scene.font(&font_name).unwrap().locked);
    assert_eq!(scene.rectangles().len(), 3);
    // Native scene and SHA-256 of each rectangle's visible BGRA rows at the first PNG.
    for (name, alias, locked, geometry, hash) in [
        (
            b"box11".as_slice(),
            Some(b"box11".as_slice()),
            true,
            (20000, 0, 0, 800, 50),
            "e7725955bf2aeb00256b3826a660221203307b29ff185e3bcfab8a2aba47bea3",
        ),
        (
            b"box12",
            Some(b"box12".as_slice()),
            true,
            (20000, 0, 470, 800, 130),
            "0a1db95619e859eb71f945ae868cd863d05f052ea5144983611728bb38d9c26a",
        ),
        (
            title_color.as_ref(),
            None,
            false,
            (1000, 0, 0, 1280, 720),
            "771fa16b358e3195e00973cb8baa582a84f3c38d9ab2218742169515211b9889",
        ),
    ] {
        let rect = scene
            .rectangle(name)
            .with_context(|| format!("missing rectangle {}", display_bytes(name)))?;
        assert_eq!(rect.name, name);
        assert_eq!(rect.alias.as_deref(), alias);
        assert_eq!(rect.locked, locked);
        assert_eq!(rect.opacity, 0);
        let surface = &rect.surface;
        assert_eq!(
            (rect.priority, rect.x, rect.y, surface.width, surface.height),
            geometry
        );
        assert_eq!(surface.argb, 0xff000000);
        let row = surface.argb.to_le_bytes().repeat(surface.width as usize);
        let mut digest = Sha256::new();
        for _ in 0..surface.height {
            digest.update(&row);
        }
        assert_eq!(
            format!("{:x}", digest.finalize()),
            hash,
            "{}",
            display_bytes(name)
        );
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
        assert!(matches!(resolved, Asset::Packed(ref p) if p.member().hash == 0x47acf37f));
        let bytes = resolved.read_all()?;
        assert_ne!(bytes, std::fs::read(root.join(filename))?);
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), expected);
    }
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn start_movie_pictures_match_the_x86_sprite() -> Result<()> {
    let path = game_dir().join("dx/mv砂嵐.ngs");
    let mut movie = chaos_interpreter::movie::MovieDecoder::open(&path, false)?
        .context("missing Start movie video stream")?;
    assert_eq!((movie.surface().width, movie.surface().height), (800, 608));
    let points = [(0, 0), (110, 88), (399, 299), (602, 471), (799, 607)];
    let rows = include_str!("../fixtures/title_movie.tsv")
        .lines()
        .filter(|row| !row.starts_with('#'));
    assert_eq!(rows.clone().count(), 24);
    for row in rows {
        let fields: Vec<_> = row.split('\t').collect();
        let [wall_ms, pts, pixels] = fields[..] else {
            anyhow::bail!("invalid x86 movie sample {row}");
        };
        let pts: u64 = pts.parse()?;
        let media_ms = pts.div_ceil(1000);
        let when = format!("x86 wall time {wall_ms} ms, supplied media time {media_ms} ms");
        movie.sample(media_ms, false)?;
        assert_eq!(movie.frame_pts_us(), pts, "{when}");
        let mut expected = [0; 20];
        hex::decode_to_slice(pixels, &mut expected)?;
        let surface = movie.surface();
        for ((x, y), bgra) in points.into_iter().zip(expected.as_chunks::<4>().0) {
            let offset = y * surface.stride + x * 4;
            let actual = &surface.pixels[offset..offset + 4];
            for c in 0..3 {
                assert!(
                    actual[c].abs_diff(bgra[c]) <= 3,
                    "{when}, ({x}, {y}) BGRA {actual:?} vs {bgra:?}"
                );
            }
            assert_eq!(actual[3], bgra[3], "{when}, ({x}, {y}) alpha");
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn installed_ogg_vorbis_ch00_and_00100010ta_timing_loop_seek_amplitude_and_wait_play() -> Result<()>
{
    use chaos_interpreter::host::HeadlessHost;
    use chaos_interpreter::sound::{
        AudioBackend, Playback, SoftwareAudio, SoundId, SoundSource, MIXER_SAMPLE_RATE,
    };

    let vfs = Vfs::mount(&game_dir())?;

    // 1. CH00.ogg (stereo 44.1 kHz BGM, 43,832 ms): bit-exact seek parity at 2,981 ms,
    // sample-accurate SetLoopPoint(2981, 43832) wrap, live amplitude, and loop-off EOF.
    let ch00_asset = vfs.resolve(b"sound/bgm/ch00.ogg")?;
    let mut linear = SoftwareAudio::new();
    let mut seeked = SoftwareAudio::new();
    let ch00 = SoundId(1);
    let src = SoundSource {
        category: Category::Bgm,
        asset: Some(ch00_asset),
    };
    linear.create(ch00, &src)?;
    seeked.create(ch00, &src)?;
    assert_eq!(linear.duration_ms(ch00), 43_832);
    assert_eq!(linear.remain_ms(ch00), 0);

    linear.set_playback(ch00, Playback::Playing);
    let target_frame = (2_981u64 * MIXER_SAMPLE_RATE as u64 / 1_000) as usize;
    let mut skip_buf = vec![0.0f32; 4096 * 2];
    let mut remaining = target_frame;
    while remaining > 0 {
        let chunk = remaining.min(4096);
        linear.mix_into(&mut skip_buf[..chunk * 2]);
        remaining -= chunk;
    }
    let mut linear_tail = vec![0.0f32; 2048 * 2];
    linear.mix_into(&mut linear_tail);

    seeked.set_playback(ch00, Playback::Playing);
    seeked.seek_ms(ch00, 2_981);
    let mut seeked_tail = vec![0.0f32; 2048 * 2];
    seeked.mix_into(&mut seeked_tail);

    let max_diff = linear_tail
        .iter()
        .zip(seeked_tail.iter())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_diff <= 1e-6,
        "Vorbis seek_ms(2981) drifted from linear decode by {max_diff}"
    );
    assert!(
        seeked_tail.iter().any(|&s| s.abs() > 0.01),
        "expected audible non-zero PCM in CH00.ogg at 2,981 ms"
    );

    // Test SetLoopPoint(2981, 43832) wrapping across the end of CH00.ogg.
    seeked.set_loop_point(ch00, 2_981, 43_832);
    seeked.set_loop(ch00, true);
    seeked.seek_ms(ch00, 43_700);
    assert_eq!(seeked.position_ms(ch00), 43_700);
    assert_eq!(seeked.remain_ms(ch00), 132);
    seeked.advance_to(200);
    assert!(seeked.is_playing(ch00));
    let wrapped_pos = seeked.position_ms(ch00);
    assert!(
        (2_981..3_200).contains(&wrapped_pos),
        "expected CH00 loop wrap into 2981..3200 ms, got {wrapped_pos} ms"
    );
    assert!(
        seeked.amplitude(ch00) > 0,
        "expected non-zero SoundAmplitude on CH00.ogg after loop wrap"
    );

    // Turning looping off lets CH00.ogg finish cleanly at EOF.
    seeked.set_loop(ch00, false);
    seeked.seek_ms(ch00, 43_700);
    seeked.advance_to(400);
    assert!(!seeked.is_playing(ch00));
    assert_eq!(seeked.remain_ms(ch00), 0);
    assert_eq!(seeked.amplitude(ch00), 0);

    // 2. voice/ch01/00100010ta.ogg (mono 44.1 kHz VOICE, 2,640 ms) driven end-to-end
    // through an NSS script exercising DurationTime, RemainTime, PassageTime,
    // SoundAmplitude, SetStream, and WaitPlay waking at real Vorbis EOF.
    let tmp = std::env::temp_dir().join(format!("nss_installed_audio_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("nss"))?;
    std::fs::create_dir_all(tmp.join("voice/ch01"))?;
    std::fs::copy(
        game_dir().join("voice/ch01/00100010ta.ogg"),
        tmp.join("voice/ch01/00100010ta.ogg"),
    )?;
    std::fs::write(
        tmp.join("nss/00_boot.nss"),
        b"\nchapter main {\n\
            CreateSound(\"v\", VOICE, \"voice/ch01/00100010ta\");\n\
            $dur = DurationTime(\"v\");\n\
            $rem0 = RemainTime(\"v\");\n\
            Request(\"v\", Play);\n\
            $rem_play = RemainTime(\"v\");\n\
            Wait(250);\n\
            $amp_lead = SoundAmplitude(\"v\");\n\
            Wait(450);\n\
            $rem_700 = RemainTime(\"v\");\n\
            $pas_700 = PassageTime(\"v\");\n\
            $amp_700 = SoundAmplitude(\"v\");\n\
            SetStream(\"v\", 2000);\n\
            $rem_seek = RemainTime(\"v\");\n\
            WaitPlay(\"v\", null);\n\
            $rem_eof = RemainTime(\"v\");\n\
            $amp_eof = SoundAmplitude(\"v\");\n\
        }\n",
    )?;

    let run_result = (|| -> Result<()> {
        let tmp_vfs = Vfs::mount(&tmp)?;
        let ctx = ScriptContext::load(&tmp_vfs, b"nss/00_boot.nss", b"main")?;
        let mut vm = Vm::with_host(&ctx, tmp_vfs, Box::new(HeadlessHost::with_software_audio()));
        for _ in 0..500 {
            if vm.step()?.is_some() {
                continue;
            }
            if vm.position().is_none() {
                break;
            }
            let deadline = vm
                .next_deadline()
                .context("VM stalled waiting for WaitPlay on 00100010ta.ogg")?;
            vm.advance_to(deadline)?;
        }
        assert!(vm.position().is_none(), "script did not complete WaitPlay");
        assert_eq!(vm.variables.get(b"$dur"), Some(&Value::Number(2_640.0)));
        assert_eq!(vm.variables.get(b"$rem0"), Some(&Value::Number(0.0)));
        assert_eq!(
            vm.variables.get(b"$rem_play"),
            Some(&Value::Number(2_640.0))
        );
        // 00100010ta.ogg has ~500 ms of leading digital silence before speech begins.
        assert_eq!(vm.variables.get(b"$amp_lead"), Some(&Value::Number(0.0)));
        assert_eq!(vm.variables.get(b"$rem_700"), Some(&Value::Number(1_940.0)));
        assert_eq!(vm.variables.get(b"$pas_700"), Some(&Value::Number(700.0)));
        let amp = match vm.variables.get(b"$amp_700") {
            Some(Value::Number(v)) => *v,
            other => anyhow::bail!("unexpected $amp_700: {other:?}"),
        };
        assert!(
            amp > 0.0,
            "expected non-zero SoundAmplitude on 00100010ta.ogg during speech at 700 ms"
        );
        assert_eq!(vm.variables.get(b"$rem_seek"), Some(&Value::Number(640.0)));
        assert_eq!(vm.variables.get(b"$rem_eof"), Some(&Value::Number(0.0)));
        assert_eq!(vm.variables.get(b"$amp_eof"), Some(&Value::Number(0.0)));
        // 700 ms wait + ~640 ms remaining after SetStream(2000) -> ~1340..1345 ms guest time.
        assert!(
            (1_340..=1_345).contains(&vm.guest_time_ms()),
            "unexpected WaitPlay completion time {} ms",
            vm.guest_time_ms()
        );

        // 3. Installed MPEG-PS movie (`dx/mvout.ngs`) exposes stream duration on open and
        //    ignores out-of-range `SetStream` without stopping or corrupting its frame.
        std::fs::create_dir_all(tmp.join("dx"))?;
        std::fs::copy(game_dir().join("dx/mvout.ngs"), tmp.join("dx/mvout.ngs"))?;
        std::fs::write(
            tmp.join("nss/00_boot.nss"),
            b"\nchapter main {\n\
                CreateMovie(\"mv\", 1, 0, 0, false, false, \"dx/mvout.ngs\");\n\
                $mv_dur0 = DurationTime(\"mv\");\n\
                $mv_rem0 = RemainTime(\"mv\");\n\
                Wait(64);\n\
                SetStream(\"mv\", 99999);\n\
                $mv_rem64 = RemainTime(\"mv\");\n\
                WaitKey();\n\
            }\n",
        )?;
        let mv_vfs = Vfs::mount(&tmp)?;
        let mv_ctx = ScriptContext::load(&mv_vfs, b"nss/00_boot.nss", b"main")?;
        let mut mv_vm = Vm::with_host(
            &mv_ctx,
            std::sync::Arc::clone(&mv_vfs),
            Box::new(HeadlessHost::with_software_audio()),
        );
        for _ in 0..200 {
            if mv_vm.step()?.is_some() {
                continue;
            }
            if let Some(deadline) = mv_vm.next_deadline() {
                mv_vm.advance_to(deadline)?;
            } else {
                break;
            }
        }
        let mv = mv_vm.scene().unwrap().movie(b"mv").unwrap();
        assert!(mv.is_playing());
        let mv_dur0 = match mv_vm.variables.get(b"$mv_dur0") {
            Some(Value::Number(v)) => *v as u64,
            other => anyhow::bail!("unexpected $mv_dur0: {other:?}"),
        };
        assert!(
            (600..=750).contains(&mv_dur0),
            "unexpected dx/mvout.ngs duration {mv_dur0} ms"
        );
        assert_eq!(
            mv_vm.variables.get(b"$mv_rem0"),
            Some(&Value::Number(mv_dur0 as f64))
        );
        assert_eq!(
            mv_vm.variables.get(b"$mv_rem64"),
            Some(&Value::Number((mv_dur0 - 64) as f64))
        );

        // Advance `dx/mvout.ngs` to EOF, save, and reload: must keep final frame and RemainTime == 0.
        let eof_t = mv_vm.guest_time_ms() + mv_dur0 + 100;
        mv_vm.advance_to(eof_t)?;
        let eof_pts = mv_vm.scene().unwrap().movie(b"mv").unwrap().frame_pts_us();
        assert!(!mv_vm.scene().unwrap().movie(b"mv").unwrap().is_playing());
        assert!(mv_vm.scene().unwrap().movie(b"mv").unwrap().is_finished());
        assert!(eof_pts > 0);
        assert_eq!(
            mv_vm.scene().unwrap().remain_time_with(
                chaos_interpreter::scene::SceneScope::ROOT,
                b"mv",
                mv_vm.host().audio(),
            ),
            0
        );
        let snap = mv_vm.save_snapshot()?;
        mv_vm.restore_snapshot(&snap)?;
        let mv_after = mv_vm.scene().unwrap().movie(b"mv").unwrap();
        assert!(!mv_after.is_playing());
        assert!(mv_after.is_finished());
        assert_eq!(mv_after.frame_pts_us(), eof_pts);
        assert_eq!(
            mv_vm.scene().unwrap().remain_time_with(
                chaos_interpreter::scene::SceneScope::ROOT,
                b"mv",
                mv_vm.host().audio(),
            ),
            0
        );
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    run_result
}
