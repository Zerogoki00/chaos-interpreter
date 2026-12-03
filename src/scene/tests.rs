use super::*;
use crate::render::{compose_cpu, FRAME_BYTES};
use crate::sound::{AudioBackend, Category, NullAudio, Playback, SoundId, SoundSource};
use std::{fs, rc::Rc};
use tempfile::tempdir;

fn command(scene: &mut Scene, word: &[u8], args: &[&[u8]]) -> Result<()> {
    scene.execute_command(word, &args.iter().map(|a| a.to_vec()).collect::<Vec<_>>())
}

fn command_in(
    scene: &mut Scene,
    scope: SceneScope<'_>,
    word: &[u8],
    args: &[&[u8]],
    audio: &mut dyn AudioBackend,
) -> Result<()> {
    scene.execute_command_in(
        scope,
        word,
        &args.iter().map(|a| a.to_vec()).collect::<Vec<_>>(),
        audio,
    )
}

#[test]
fn movie_clock_samples_pts_across_pause_restart_loop_and_replacement() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("clip.ngs"),
        include_bytes!("../../fixtures/movie_timestamps.nut"),
    )?;
    fs::write(root.path().join("bad.ngs"), b"not a movie")?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    command(&mut s, b"CreateName", &[b"group"])?;
    let create = |s: &mut Scene, file: &[u8]| {
        command(
            s,
            b"CreateMovie",
            &[b"group/clip", b"12", b"0", b"0", b"true", b"false", file],
        )
    };
    create(&mut s, b"clip.ngs")?;
    let pts = |s: &Scene| s.movie(b"group/clip").unwrap().frame_pts_us();
    assert_eq!(pts(&s), 0);
    assert_eq!(s.layers().len(), 1);
    // The second frame starts at 40 ms, but the reader last copied at 39 ms.
    s.advance_to(39)?;
    s.advance_to(40)?;
    assert_eq!(pts(&s), 0);
    s.advance_to(71)?;
    assert_eq!(pts(&s), 40_000);
    s.advance_to(169)?;
    assert_eq!(pts(&s), 160_000);
    create(&mut s, b"bad.ngs")?;
    create(&mut s, b"absent.ngs")?;
    assert_eq!(pts(&s), 160_000);

    s.request(
        SceneScope::ROOT,
        b"group/clip",
        Some(b"Pause"),
        &mut NullAudio,
    )?;
    s.advance_to(300)?;
    assert_eq!(pts(&s), 160_000);
    s.request(
        SceneScope::ROOT,
        b"group/clip",
        Some(b"Resume"),
        &mut NullAudio,
    )?;
    s.advance_to(342)?;
    assert_eq!(pts(&s), 0); // 211 ms wraps the 200 ms clip.
    s.advance_to(387)?;
    assert_eq!(pts(&s), 40_000);
    s.request(
        SceneScope::ROOT,
        b"group/clip",
        Some(b"Stop"),
        &mut NullAudio,
    )?;
    s.advance_to(600)?;
    assert_eq!(pts(&s), 0);
    s.request(
        SceneScope::ROOT,
        b"group/clip",
        Some(b"Play"),
        &mut NullAudio,
    )?;
    s.advance_to(760)?;
    assert_eq!(pts(&s), 160_000);
    create(&mut s, b"clip.ngs")?;
    assert_eq!(pts(&s), 0);
    command(&mut s, b"Delete", &[b"group"])?;
    assert!(s.movie(b"group/clip").is_none());
    assert!(s.layers().is_empty());
    Ok(())
}

fn rect(scene: &mut Scene, name: &[u8], x: i32, color: &[u8]) -> Result<()> {
    scene.create_color(
        SceneScope::ROOT,
        &ColorArgs {
            name: name.into(),
            priority: b"5".into(),
            x: x.to_string().into(),
            y: b"0".into(),
            width: b"4".into(),
            height: b"1".into(),
            color: color.into(),
        },
        &mut NullAudio,
    )
}
fn tex(scene: &mut Scene, name: &[u8], file: &[u8]) -> Result<()> {
    scene.create_texture(
        SceneScope::ROOT,
        &TextureArgs {
            name: name.into(),
            priority: b"5".into(),
            x: b"0".into(),
            y: b"0".into(),
            source: file.into(),
        },
        None,
        &mut NullAudio,
    )?;
    Ok(())
}
fn fade(
    scene: &mut Scene,
    target: &[u8],
    duration: &[u8],
    level: &[u8],
    ease: &[u8],
) -> Result<()> {
    scene.fade(
        SceneScope::ROOT,
        &FadeArgs {
            target: target.into(),
            duration: Some(duration.into()),
            opacity: Some(level.into()),
            ease: Some(ease.into()),
            wait: Some(b"false".into()),
        },
    )
}

#[test]
fn named_images_share_pixels_and_replacement_keeps_existing_textures_alive() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("art.jpg"),
        include_bytes!("../../fixtures/three_by_two.jpg"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    command(&mut s, b"LoadImage", &[b"art", b"art.jpg"])?;
    tex(&mut s, b"back", b"art")?;
    tex(&mut s, b"front", b"art")?;
    assert!(Rc::ptr_eq(
        &s.texture(b"back").unwrap().surface,
        &s.texture(b"front").unwrap().surface
    ));
    command(&mut s, b"Delete", &[b"art"])?;
    assert_eq!(s.textures().len(), 2);
    assert_eq!(s.texture(b"front").unwrap().surface.width, 3);
    Ok(())
}

#[test]
fn unrecognized_loose_file_falls_back_to_named_image_but_decode_errors_propagate() -> Result<()> {
    let root = tempdir()?;
    let jpeg = include_bytes!("../../fixtures/three_by_two.jpg");
    fs::write(root.path().join("art.jpg"), jpeg)?;
    let card = root.path().join("card");
    fs::write(&card, b"not an image")?;
    let vfs = Vfs::mount(root.path())?;
    let mut scene = Scene::new(vfs);
    command(&mut scene, b"LoadImage", &[b"card", b"art.jpg"])?;
    tex(&mut scene, b"button", b"card")?;
    let prior = Rc::clone(&scene.texture(b"button").unwrap().surface);
    assert_eq!((prior.width, prior.height), (3, 2));
    fs::write(&card, b"\x89PNG\r\n\x1a\ntruncated")?;
    assert!(tex(&mut scene, b"button", b"card").is_err());
    assert!(Rc::ptr_eq(
        &prior,
        &scene.texture(b"button").unwrap().surface
    ));
    fs::write(&card, jpeg)?;
    tex(&mut scene, b"button", b"card")?;
    assert!(matches!(
        &scene.texture(b"button").unwrap().source,
        TextureSource::Asset(crate::vfs::Asset::Loose(path)) if path == &card
    ));
    Ok(())
}

#[test]
fn hierarchical_wildcards_aliases_and_locks_select_at_the_requested_depth() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    command(&mut s, b"CreateChoice", &[b"menu"])?;
    s.set_alias(SceneScope::ROOT, b"menu", Some(b"list"))?;
    rect(&mut s, b"menu/MouseOver/label", 0, b"red")?;
    rect(&mut s, b"menuTop", 0, b"blue")?;
    rect(&mut s, b"missing/child", 0, b"white")?;
    assert!(s.rectangle(b"missing/child").is_none());
    s.set_alias(SceneScope::ROOT, b"menu/MouseOver/label", Some(b"glyph"))?;
    s.request(
        SceneScope::ROOT,
        b"@list/MouseOver/*",
        Some(b"Lock"),
        &mut NullAudio,
    )?;
    rect(&mut s, b"menu/MouseOver/label", 0, b"green")?;
    assert_eq!(s.rectangle(b"@glyph").unwrap().surface.argb, 0xffff0000);
    fade(&mut s, b"menu*ignored", b"0", b"0", b"null")?;
    assert_eq!(s.rectangle(b"menuTop").unwrap().opacity, 0);
    assert_eq!(s.rectangle(b"@glyph").unwrap().opacity, 255);
    fade(&mut s, b"menu*/*/*", b"0", b"500", b"null")?;
    assert_eq!(s.rectangle(b"@glyph").unwrap().opacity, 127);
    s.request(SceneScope::ROOT, b"@glyph", Some(b"UnLock"), &mut NullAudio)?;
    command(&mut s, b"Delete", &[b"menu*"])?;
    assert!(s.rectangle(b"@glyph").is_none());
    assert!(s.rectangle(b"menuTop").is_none());
    Ok(())
}

#[test]
fn logical_clock_samples_and_replaces_independent_actions() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    rect(&mut s, b"box", 4, b"white")?;
    fade(&mut s, b"box", b"400", b"0", b"Axl1")?;
    command(&mut s, b"Move", &[b"box", b"400", b"@8", b"@4", b"Dxl1"])?;
    s.advance_to(200)?;
    let n = s.rectangle(b"box").unwrap();
    assert_eq!((n.x, n.y, n.opacity), (10, 3, 192));
    assert_eq!(s.action_left(b"box", b"Fade"), 200);
    fade(&mut s, b"box", b"100", b"1000", b"null")?;
    s.advance_to(300)?;
    assert_eq!(s.rectangle(b"box").unwrap().opacity, 255);
    assert_eq!(s.action_left(b"box", b"Move"), 100);
    assert_eq!(s.action_left(b"box", b"Fade"), 0);
    s.advance_to(100)?;
    assert_eq!(s.action_left(b"box", b"Move"), 100);
    s.advance_to(400)?;
    assert_eq!(s.rectangle(b"box").unwrap().x, 12);
    s.create_sound(
        SceneScope::ROOT,
        b"music",
        b"SILENT",
        b"synthetic",
        &mut NullAudio,
    )?;
    s.request(SceneScope::ROOT, b"music", Some(b"Play"), &mut NullAudio)?;
    command(&mut s, b"SetLoop", &[b"music", b"true"])?;
    s.set_volume(SceneScope::ROOT, b"music", 100, 200, None, &mut NullAudio);
    s.advance_to(450)?;
    assert_eq!(s.sounds().get(b"music").unwrap().volume, 600);
    assert_eq!(
        s.sounds().get(b"music").unwrap().playback,
        Playback::Playing
    );
    assert!(s.sounds().get(b"music").unwrap().looping);
    s.request(SceneScope::ROOT, b"music", Some(b"Disused"), &mut NullAudio)?;
    assert!(s.sounds().get(b"music").unwrap().disused);
    Ok(())
}

#[test]
fn erased_hit_children_still_gate_pointer_and_keyboard_activation() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    for (name, x) in [(b"first".as_slice(), 2), (b"other".as_slice(), 8)] {
        command(&mut s, b"CreateChoice", &[name])?;
        let hit = node::join(name, b"MouseUsual/hit");
        rect(&mut s, &hit, x, b"#ffff")?;
        s.request(SceneScope::ROOT, &hit, Some(b"Erase"), &mut NullAudio)?;
        rect(&mut s, &node::join(name, b"MouseOver/text"), x, b"red")?;
        rect(&mut s, &node::join(name, b"MouseClick/text"), x, b"blue")?;
        let proc = node::join(name, b"MouseOver/proc");
        command(
            &mut s,
            b"CreateProcess",
            &[&proc, b"100", b"0", b"0", b"Open"],
        )?;
    }
    fade(&mut s, b"*/*/*", b"0", b"0", b"null")?;
    command(
        &mut s,
        b"SetNextFocus",
        &[b"first/MouseUsual/hit", b"other/MouseUsual/hit", b"DOWN"],
    )?;
    command(
        &mut s,
        b"SetNextFocus",
        &[b"other/MouseUsual/hit", b"first/MouseUsual/hit", b"UP"],
    )?;
    let created = s.take_process_events();
    assert_eq!(created.len(), 2);
    let first_proc = match &created[0] {
        ProcessEvent::Create { id, function, .. } => {
            assert_eq!(function, b"Open");
            *id
        }
        other => panic!("expected Create event, got {other:?}"),
    };
    assert_eq!(s.navigate(b"DOWN"), Some((10, 0)));
    assert_eq!(s.focused_choice(), Some(b"other".as_slice()));
    s.pointer(Some((1, 0)));
    assert!(s.focused_choice().is_none());
    s.pointer(Some((3, 0)));
    assert_eq!(s.focused_choice(), Some(b"first".as_slice()));
    assert_eq!(s.rectangle(b"first/MouseOver/text").unwrap().opacity, 255);
    let events = s.take_process_events();
    assert_eq!(events.last(), Some(&ProcessEvent::Start { id: first_proc }));
    assert_eq!(s.process_function(first_proc), Some(b"Open".as_slice()));
    assert_eq!(s.confirm_choice(), Some(b"first".into()));
    let mut frame = vec![0; FRAME_BYTES];
    compose_cpu(0, &s.layers(), &mut frame)?;
    assert_eq!(&frame[8..12], &[255, 0, 0, 255]);
    Ok(())
}

#[test]
fn transparent_pixels_in_the_hit_sprite_do_not_take_focus() -> Result<()> {
    let root = tempdir()?;
    let mut file = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut file, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()?
            .write_image_data(&[128, 128, 128, 0, 128, 128, 128, 1])?;
    }
    fs::write(root.path().join("area.png"), file)?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    command(&mut s, b"CreateChoice", &[b"option"])?;
    tex(&mut s, b"option/MouseUsual/area", b"area.png")?;
    s.request(
        SceneScope::ROOT,
        b"option/MouseUsual/area",
        Some(b"Erase"),
        &mut NullAudio,
    )?;
    fade(&mut s, b"*/*/*", b"0", b"0", b"null")?;
    s.pointer(Some((0, 0)));
    assert!(s.focused_choice().is_none());
    s.pointer(Some((1, 0)));
    assert_eq!(s.focused_choice(), Some(b"option".as_slice()));
    s.pointer(Some((2, 0)));
    assert!(s.focused_choice().is_none());
    Ok(())
}

#[test]
fn paused_movie_does_not_sample_or_finish_while_clock_advances() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("clip.ngs"),
        include_bytes!("../../fixtures/movie_timestamps.nut"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    command(
        &mut s,
        b"CreateMovie",
        &[b"clip", b"1", b"0", b"0", b"false", b"false", b"clip.ngs"],
    )?;
    let pts = |s: &Scene| s.movie(b"clip").unwrap().frame_pts_us();

    // Sample at 39 ms (still frame 0), then pause at 45 ms (past frame 1 at 40 ms
    // but before the next 32 ms copy interval). Advancing while paused must be a no-op.
    s.advance_to(39)?;
    s.advance_to(45)?;
    assert_eq!(pts(&s), 0);
    s.request(SceneScope::ROOT, b"clip", Some(b"Pause"), &mut NullAudio)?;
    s.advance_to(100)?;
    s.advance_to(500)?;
    assert_eq!(pts(&s), 0);

    // Resuming advances from the paused 45 ms position on the next tick.
    s.request(SceneScope::ROOT, b"clip", Some(b"Resume"), &mut NullAudio)?;
    s.advance_to(500)?;
    assert_eq!(pts(&s), 40_000);

    // Pause a non-looping clip right at its 200 ms end (elapsed 169 ms at t=624,
    // elapsed 200 ms at t=655 < 32 ms after last_copy=624) and verify it does not
    // finish while paused.
    s.advance_to(624)?;
    assert_eq!(pts(&s), 160_000);
    s.advance_to(655)?;
    s.request(SceneScope::ROOT, b"clip", Some(b"Pause"), &mut NullAudio)?;
    s.advance_to(900)?;
    assert_eq!(pts(&s), 160_000);
    s.request(SceneScope::ROOT, b"clip", Some(b"Resume"), &mut NullAudio)?;
    s.advance_to(901)?;
    assert_eq!(pts(&s), 160_000);
    // Now finished (Stopped): further advances remain a no-op.
    s.advance_to(1200)?;
    assert_eq!(pts(&s), 160_000);
    Ok(())
}

#[test]
fn deleting_a_process_emits_delete_while_stop_request_emits_stop() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    command(&mut s, b"CreateName", &[b"group"])?;
    command(&mut s, b"CreateProcess", &[b"p1", b"0", b"0", b"0", b"F1"])?;
    command(
        &mut s,
        b"CreateProcess",
        &[b"group/p2", b"0", b"0", b"0", b"F2"],
    )?;
    command(&mut s, b"CreateProcess", &[b"p3", b"0", b"0", b"0", b"F3"])?;
    let created = s.take_process_events();
    let [p1, p2, p3] = match created.as_slice() {
        [ProcessEvent::Create { id: a, .. }, ProcessEvent::Create { id: b, .. }, ProcessEvent::Create { id: c, .. }] => {
            [*a, *b, *c]
        }
        other => panic!("unexpected create events: {other:?}"),
    };

    s.request(SceneScope::ROOT, b"p1", Some(b"Stop"), &mut NullAudio)?;
    assert_eq!(s.take_process_events(), vec![ProcessEvent::Stop { id: p1 }]);

    command(&mut s, b"Delete", &[b"p1"])?;
    assert_eq!(
        s.take_process_events(),
        vec![ProcessEvent::Delete { id: p1 }]
    );

    command(&mut s, b"Delete", &[b"group"])?;
    assert_eq!(
        s.take_process_events(),
        vec![ProcessEvent::Delete { id: p2 }]
    );

    rect(&mut s, b"p3", 0, b"red")?;
    assert_eq!(
        s.take_process_events(),
        vec![ProcessEvent::Delete { id: p3 }]
    );
    Ok(())
}

#[test]
fn confirm_choice_in_does_not_activate_mouse_click_for_non_waiting_manager() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    command(&mut s, b"CreateChoice", &[b"outer"])?;
    rect(&mut s, b"outer/MouseUsual/hit", 0, b"white")?;
    rect(&mut s, b"outer/MouseClick/text", 0, b"blue")?;
    command(
        &mut s,
        b"CreateProcess",
        &[b"outer/MouseClick/proc", b"0", b"0", b"0", b"OnClick"],
    )?;
    fade(&mut s, b"outer/MouseClick/text", b"0", b"0", b"null")?;
    let click_proc = match s.take_process_events().as_slice() {
        [ProcessEvent::Create { id, .. }] => *id,
        other => panic!("unexpected events: {other:?}"),
    };

    s.pointer_in(&[0], Some((1, 0)), &mut NullAudio);
    assert_eq!(s.focused_choice(), Some(b"outer".as_slice()));

    // Confirming while only manager 1 is waiting must not fire MouseClick on manager 0.
    assert_eq!(s.confirm_choice_in(&[1], &mut NullAudio), None);
    assert_eq!(s.rectangle(b"outer/MouseClick/text").unwrap().opacity, 0);
    assert!(s.take_process_events().is_empty());

    // Confirming for manager 0 activates MouseClick.
    assert_eq!(
        s.confirm_choice_in(&[0], &mut NullAudio),
        Some((0, b"outer".into()))
    );
    assert_eq!(s.rectangle(b"outer/MouseClick/text").unwrap().opacity, 255);
    assert_eq!(
        s.take_process_events(),
        vec![ProcessEvent::Start { id: click_proc }]
    );
    Ok(())
}

#[test]
fn mask_inherit_position_flag_offsets_children_only_when_true() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("mask.jpg"),
        include_bytes!("../../fixtures/three_by_two.jpg"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    command(
        &mut s,
        b"CreateMask",
        &[b"fixed", b"1", b"10", b"20", b"mask.jpg", b"false"],
    )?;
    rect(&mut s, b"fixed/child", 3, b"red")?;
    command(
        &mut s,
        b"CreateMask",
        &[b"linked", b"2", b"10", b"20", b"mask.jpg", b"true"],
    )?;
    rect(&mut s, b"linked/child", 3, b"blue")?;
    let layers = s.layers();
    assert_eq!(layers.len(), 2);
    assert_eq!((layers[0].destination.x, layers[0].destination.y), (3, 0));
    assert_eq!((layers[1].destination.x, layers[1].destination.y), (13, 20));
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum AudioCall {
    Create(SoundId, Category, bool),
    Remove(SoundId),
    Playback(SoundId, Playback),
    Volume(SoundId, i32),
    Loop(SoundId, bool),
    LoopPoint(SoundId, i32, i32),
}

#[derive(Default)]
struct MockAudio {
    calls: Vec<AudioCall>,
    fail_create: bool,
}

impl AudioBackend for MockAudio {
    fn create(&mut self, id: SoundId, src: &SoundSource) -> Result<()> {
        if self.fail_create {
            anyhow::bail!("mock audio create failure");
        }
        self.calls
            .push(AudioCall::Create(id, src.category, src.asset.is_some()));
        Ok(())
    }

    fn remove(&mut self, id: SoundId) {
        self.calls.push(AudioCall::Remove(id));
    }

    fn set_playback(&mut self, id: SoundId, playback: Playback) {
        self.calls.push(AudioCall::Playback(id, playback));
    }

    fn set_volume(&mut self, id: SoundId, vol: i32) {
        self.calls.push(AudioCall::Volume(id, vol));
    }

    fn set_loop(&mut self, id: SoundId, looping: bool) {
        self.calls.push(AudioCall::Loop(id, looping));
    }

    fn set_loop_point(&mut self, id: SoundId, start_ms: i32, end_ms: i32) {
        self.calls.push(AudioCall::LoopPoint(id, start_ms, end_ms));
    }
}

#[test]
fn tree_links_and_subtree_deletion_clean_up_nested_processes_and_sounds() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    let mut audio = MockAudio::default();

    command_in(
        &mut s,
        SceneScope::ROOT,
        b"CreateName",
        &[b"root"],
        &mut audio,
    )?;
    command_in(
        &mut s,
        SceneScope::ROOT,
        b"CreateName",
        &[b"root/branch"],
        &mut audio,
    )?;
    command_in(
        &mut s,
        SceneScope::ROOT,
        b"CreateProcess",
        &[b"root/branch/worker", b"0", b"0", b"0", b"Tick"],
        &mut audio,
    )?;
    s.create_sound(
        SceneScope::ROOT,
        b"root/branch/sfx",
        b"SILENT",
        b"unused",
        &mut audio,
    )?;
    rect(&mut s, b"root/sibling", 0, b"white")?;

    let root_id = s.id_at(0, b"root").unwrap();
    let branch_id = s.id_at(0, b"root/branch").unwrap();
    let worker_id = s.id_at(0, b"root/branch/worker").unwrap();
    let sound_id = s.id_at(0, b"root/branch/sfx").unwrap();
    let sibling_id = s.id_at(0, b"root/sibling").unwrap();

    assert_eq!(s.node(root_id).unwrap().parent, None);
    assert_eq!(
        s.node(root_id).unwrap().children,
        vec![branch_id, sibling_id]
    );
    assert_eq!(s.node(branch_id).unwrap().parent, Some(root_id));
    assert_eq!(
        s.node(branch_id).unwrap().children,
        vec![worker_id, sound_id]
    );
    assert_eq!(s.node(worker_id).unwrap().parent, Some(branch_id));
    assert_eq!(s.node(sound_id).unwrap().parent, Some(branch_id));
    assert_eq!(s.node(sibling_id).unwrap().parent, Some(root_id));

    // Consume Create event, then delete `root/branch` and verify detachment + cleanup.
    assert_eq!(
        s.take_process_events(),
        vec![ProcessEvent::Create {
            id: worker_id,
            manager: 0,
            object: b"root/branch/worker".into(),
            function: b"Tick".into(),
        }]
    );
    let sfx_audio_id = s.sounds().get(b"root/branch/sfx").unwrap().sound_id;
    audio.calls.clear();

    command_in(
        &mut s,
        SceneScope::ROOT,
        b"Delete",
        &[b"root/branch"],
        &mut audio,
    )?;
    assert_eq!(s.node(root_id).unwrap().children, vec![sibling_id]);
    assert!(s.node(branch_id).is_none());
    assert!(s.node(worker_id).is_none());
    assert!(s.node(sound_id).is_none());
    assert!(s.sounds().get(b"root/branch/sfx").is_none());
    assert_eq!(
        s.take_process_events(),
        vec![ProcessEvent::Delete { id: worker_id }]
    );
    assert_eq!(audio.calls, vec![AudioCall::Remove(sfx_audio_id)]);

    // Replacing `root/sibling` removes the old node from `root.children` and appends the new one.
    rect(&mut s, b"root/sibling", 5, b"blue")?;
    let new_sibling_id = s.id_at(0, b"root/sibling").unwrap();
    assert_ne!(new_sibling_id, sibling_id);
    assert_eq!(s.node(root_id).unwrap().children, vec![new_sibling_id]);

    // Dropping manager 0 clears root and remaining children cleanly.
    s.drop_manager(0, &mut audio);
    assert!(s.node(root_id).is_none());
    assert!(s.node(new_sibling_id).is_none());
    assert!(s.rectangles().is_empty());
    Ok(())
}

#[test]
fn process_events_distinguish_recreated_processes_with_same_name_by_object_id() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);

    command(
        &mut s,
        b"CreateProcess",
        &[b"worker", b"0", b"0", b"0", b"First"],
    )?;
    let first_id = match s.take_process_events().as_slice() {
        [ProcessEvent::Create {
            id,
            manager: 0,
            object,
            function,
        }] if object == b"worker" && function == b"First" => *id,
        other => panic!("unexpected create events: {other:?}"),
    };

    s.request(SceneScope::ROOT, b"worker", Some(b"Start"), &mut NullAudio)?;
    s.request(SceneScope::ROOT, b"worker", Some(b"Pause"), &mut NullAudio)?;
    s.request(SceneScope::ROOT, b"worker", Some(b"Resume"), &mut NullAudio)?;
    s.request(SceneScope::ROOT, b"worker", Some(b"Stop"), &mut NullAudio)?;
    assert_eq!(
        s.take_process_events(),
        vec![
            ProcessEvent::Start { id: first_id },
            ProcessEvent::Pause { id: first_id },
            ProcessEvent::Resume { id: first_id },
            ProcessEvent::Stop { id: first_id },
        ]
    );

    // Delete and recreate under the exact same name: receives a strictly newer ObjectId.
    command(&mut s, b"Delete", &[b"worker"])?;
    command(
        &mut s,
        b"CreateProcess",
        &[b"worker", b"0", b"0", b"0", b"Second"],
    )?;
    let events = s.take_process_events();
    let second_id = match events.as_slice() {
        [ProcessEvent::Delete { id: deleted }, ProcessEvent::Create {
            id: created,
            manager: 0,
            object,
            function,
        }] if *deleted == first_id && object == b"worker" && function == b"Second" => *created,
        other => panic!("unexpected recreate events: {other:?}"),
    };
    assert!(second_id > first_id);

    // In-place replacement emits Delete(second_id) then Create(third_id).
    command(
        &mut s,
        b"CreateProcess",
        &[b"worker", b"0", b"0", b"0", b"Third"],
    )?;
    let events = s.take_process_events();
    let third_id = match events.as_slice() {
        [ProcessEvent::Delete { id: deleted }, ProcessEvent::Create {
            id: created,
            manager: 0,
            object,
            function,
        }] if *deleted == second_id && object == b"worker" && function == b"Third" => *created,
        other => panic!("unexpected replace events: {other:?}"),
    };
    assert!(third_id > second_id);
    assert_eq!(s.process_function(third_id), Some(b"Third".as_slice()));
    Ok(())
}

#[test]
fn action_mask_and_scene_scope_queries_isolate_managers_and_apply_prefixes() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("art.jpg"),
        include_bytes!("../../fixtures/three_by_two.jpg"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    let mut audio = NullAudio;

    // Verify ActionMask bit operations and command mapping.
    let mv_fade = ActionMask::MOVE | ActionMask::FADE;
    assert!(mv_fade.contains(ActionMask::MOVE));
    assert!(mv_fade.contains(ActionMask::FADE));
    assert!(!mv_fade.contains(ActionMask::ZOOM));
    assert!(mv_fade.intersects(ActionMask::FADE | ActionMask::ZOOM));
    assert!(ActionMask::ALL.contains(mv_fade | ActionMask::MEDIA | ActionMask::TRANSITION));
    assert_eq!(ActionMask::from_command(b"WaitFade"), ActionMask::FADE);
    assert_eq!(ActionMask::from_command(b"WaitMove"), ActionMask::MOVE);
    assert_eq!(ActionMask::from_command(b"WaitZoom"), ActionMask::ZOOM);
    assert_eq!(ActionMask::from_command(b"WaitAction"), ActionMask::ALL);
    assert_eq!(ActionMask::from_command(b"WaitPlay"), ActionMask::ALL);
    assert_eq!(ActionMask::from_command(b"Unknown"), ActionMask::NONE);

    // Manager 0: prefixed subtree `sub` with an image, color rect, and sound.
    let m0_root = SceneScope::ROOT;
    let m0_sub = SceneScope::new(0, Some(b"sub"));
    command_in(&mut s, m0_root, b"CreateName", &[b"sub"], &mut audio)?;
    command_in(
        &mut s,
        m0_root,
        b"LoadImage",
        &[b"sub/pic", b"art.jpg"],
        &mut audio,
    )?;
    s.set_alias(m0_root, b"sub/pic", Some(b"shared_pic"))?;
    s.create_color(
        m0_root,
        &ColorArgs {
            name: b"sub/box".into(),
            priority: b"1".into(),
            x: b"0".into(),
            y: b"0".into(),
            width: b"8".into(),
            height: b"4".into(),
            color: b"white".into(),
        },
        &mut audio,
    )?;
    s.create_sound(m0_root, b"sub/bgm", b"SILENT", b"unused", &mut audio)?;
    s.fade(
        m0_root,
        &FadeArgs {
            target: b"sub/box".into(),
            duration: Some(b"200".into()),
            opacity: Some(b"0".into()),
            ease: Some(b"null".into()),
            wait: Some(b"false".into()),
        },
    )?;
    command_in(
        &mut s,
        m0_root,
        b"Move",
        &[b"sub/box", b"500", b"10", b"20", b"null"],
        &mut audio,
    )?;
    command_in(
        &mut s,
        m0_root,
        b"Zoom",
        &[b"sub/box", b"300", b"2000", b"2000", b"null"],
        &mut audio,
    )?;
    s.set_volume(m0_root, b"sub/bgm", 400, 200, None, &mut audio);

    // Manager 1: same path `sub/box` with different dimensions and shorter fade.
    let m1_root = SceneScope::new(1, None);
    let m1_sub = SceneScope::new(1, Some(b"sub"));
    command_in(&mut s, m1_root, b"CreateName", &[b"sub"], &mut audio)?;
    s.create_color(
        m1_root,
        &ColorArgs {
            name: b"sub/box".into(),
            priority: b"1".into(),
            x: b"0".into(),
            y: b"0".into(),
            width: b"12".into(),
            height: b"6".into(),
            color: b"red".into(),
        },
        &mut audio,
    )?;
    s.fade(
        m1_root,
        &FadeArgs {
            target: b"sub/box".into(),
            duration: Some(b"100".into()),
            opacity: Some(b"0".into()),
            ease: Some(b"null".into()),
            wait: Some(b"false".into()),
        },
    )?;

    s.advance_to(50)?;

    // ActionMask queries select only the requested channels and respect manager isolation.
    assert_eq!(
        s.action_left_mask(Some(0), b"sub/box", ActionMask::FADE),
        150
    );
    assert_eq!(
        s.action_left_mask(Some(0), b"sub/box", ActionMask::MOVE),
        450
    );
    assert_eq!(
        s.action_left_mask(Some(0), b"sub/box", ActionMask::ZOOM),
        250
    );
    assert_eq!(
        s.action_left_mask(Some(0), b"sub/box", ActionMask::FADE | ActionMask::ZOOM),
        250
    );
    assert_eq!(
        s.action_left_mask(Some(0), b"sub/box", ActionMask::ALL),
        450
    );
    assert_eq!(
        s.action_left_mask(Some(1), b"sub/box", ActionMask::FADE),
        50
    );
    assert_eq!(s.action_left_mask(Some(1), b"sub/box", ActionMask::MOVE), 0);
    assert_eq!(
        s.action_left_mask(Some(0), b"sub/bgm", ActionMask::MEDIA),
        350
    );

    // SceneScope read-only queries qualify relative targets with `prefix` and resolve `@alias` globally.
    assert_eq!(s.remain_time(m0_sub, b"box"), 450);
    assert_eq!(s.duration_time(m0_sub, b"box"), 500);
    assert_eq!(s.remain_time(m1_sub, b"box"), 50);
    assert_eq!(s.duration_time(m1_sub, b"box"), 100);
    assert_eq!(s.remain_time(m0_sub, b"bgm"), 350);
    assert_eq!(s.duration_time(m0_sub, b"bgm"), 400);

    assert_eq!(s.image_dimensions(m0_sub, b"box"), Some((8, 4)));
    assert_eq!(s.image_dimensions(m1_sub, b"box"), Some((12, 6)));
    assert_eq!(s.image_dimensions(m0_sub, b"pic"), Some((3, 2)));
    assert_eq!(s.image_dimensions(m1_sub, b"pic"), None);
    assert_eq!(s.image_dimensions(m1_sub, b"@shared_pic"), Some((3, 2)));

    let expected_sound_id = s.sounds().get(b"sub/bgm").unwrap().sound_id();
    assert_eq!(s.sound_id(m0_sub, b"bgm"), Some(expected_sound_id));
    assert_eq!(s.sound_id(m1_sub, b"bgm"), None);
    Ok(())
}

#[test]
fn mock_audio_backend_receives_all_lifecycle_playback_volume_loop_and_removal_callbacks(
) -> Result<()> {
    let root = tempdir()?;
    fs::write(root.path().join("track.ogg"), b"OggSfake")?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(vfs);
    let mut audio = MockAudio::default();

    // 1. Create sound with real VFS asset.
    s.create_sound(SceneScope::ROOT, b"bgm", b"BGM", b"track", &mut audio)?;
    let bgm_id = s.sound_id(SceneScope::ROOT, b"bgm").unwrap();
    assert_eq!(
        audio.calls,
        vec![AudioCall::Create(bgm_id, Category::Bgm, true)]
    );
    audio.calls.clear();

    // 2. Failed AudioBackend::create leaves the existing sound intact.
    audio.fail_create = true;
    assert!(s
        .create_sound(SceneScope::ROOT, b"bgm", b"SILENT", b"unused", &mut audio)
        .is_err());
    audio.fail_create = false;
    assert_eq!(s.sound_id(SceneScope::ROOT, b"bgm"), Some(bgm_id));
    assert!(audio.calls.is_empty());

    // 3. Playback state transitions: Play, Pause, Resume, Stop.
    s.request(SceneScope::ROOT, b"bgm", Some(b"Play"), &mut audio)?;
    s.request(SceneScope::ROOT, b"bgm", Some(b"Pause"), &mut audio)?;
    s.request(SceneScope::ROOT, b"bgm", Some(b"Resume"), &mut audio)?;
    s.request(SceneScope::ROOT, b"bgm", Some(b"Stop"), &mut audio)?;
    assert_eq!(
        audio.calls,
        vec![
            AudioCall::Playback(bgm_id, Playback::Playing),
            AudioCall::Playback(bgm_id, Playback::Paused),
            AudioCall::Playback(bgm_id, Playback::Playing),
            AudioCall::Playback(bgm_id, Playback::Stopped),
        ]
    );
    audio.calls.clear();

    // 4. Loop and loop points.
    command_in(
        &mut s,
        SceneScope::ROOT,
        b"SetLoop",
        &[b"bgm", b"true"],
        &mut audio,
    )?;
    s.set_loop_point(SceneScope::ROOT, b"bgm", 1200, 9800, &mut audio)?;
    assert_eq!(
        audio.calls,
        vec![
            AudioCall::Loop(bgm_id, true),
            AudioCall::LoopPoint(bgm_id, 1200, 9800),
        ]
    );
    audio.calls.clear();

    // 5. Immediate volume change + timed volume change across advance_to_with.
    s.set_volume(SceneScope::ROOT, b"bgm", 0, 800, None, &mut audio);
    s.set_volume(SceneScope::ROOT, b"bgm", 100, 200, None, &mut audio);
    assert_eq!(audio.calls, vec![AudioCall::Volume(bgm_id, 800)]);
    audio.calls.clear();

    s.advance_to_with(50, &mut audio)?;
    s.advance_to_with(100, &mut audio)?;
    s.advance_to_with(150, &mut audio)?;
    assert_eq!(
        audio.calls,
        vec![
            AudioCall::Volume(bgm_id, 500),
            AudioCall::Volume(bgm_id, 200),
        ]
    );
    audio.calls.clear();

    // 6. Choice hover/leave/usual/navigate/click starts nested state sounds through pointer_in,
    // advance_to_with, navigate_in, and confirm_choice_in.
    command_in(
        &mut s,
        SceneScope::ROOT,
        b"CreateChoice",
        &[b"btn"],
        &mut audio,
    )?;
    s.create_color(
        SceneScope::ROOT,
        &ColorArgs {
            name: b"btn/MouseUsual/hit".into(),
            priority: b"1".into(),
            x: b"0".into(),
            y: b"0".into(),
            width: b"10".into(),
            height: b"10".into(),
            color: b"white".into(),
        },
        &mut audio,
    )?;
    s.create_sound(
        SceneScope::ROOT,
        b"btn/MouseUsual/usual",
        b"SE",
        b"track",
        &mut audio,
    )?;
    s.create_sound(
        SceneScope::ROOT,
        b"btn/MouseOver/hover",
        b"SE",
        b"track",
        &mut audio,
    )?;
    s.create_sound(
        SceneScope::ROOT,
        b"btn/MouseLeave/leave",
        b"SE",
        b"track",
        &mut audio,
    )?;
    s.create_sound(
        SceneScope::ROOT,
        b"btn/MouseClick/click",
        b"SE",
        b"track",
        &mut audio,
    )?;
    let usual_id = s
        .sound_id(SceneScope::ROOT, b"btn/MouseUsual/usual")
        .unwrap();
    let hover_id = s
        .sound_id(SceneScope::ROOT, b"btn/MouseOver/hover")
        .unwrap();
    let leave_id = s
        .sound_id(SceneScope::ROOT, b"btn/MouseLeave/leave")
        .unwrap();
    let click_id = s
        .sound_id(SceneScope::ROOT, b"btn/MouseClick/click")
        .unwrap();
    audio.calls.clear();

    s.pointer_in(&[0], Some((5, 5)), &mut audio);
    s.pointer_in(&[0], None, &mut audio);
    s.advance_to_with(200, &mut audio)?;
    assert_eq!(s.navigate_in(&[0], b"DOWN", &mut audio), None);
    assert_eq!(
        s.confirm_choice_in(&[0], &mut audio),
        Some((0, b"btn".into()))
    );
    assert_eq!(
        audio.calls,
        vec![
            AudioCall::Playback(hover_id, Playback::Playing),
            AudioCall::Playback(leave_id, Playback::Playing),
            AudioCall::Playback(usual_id, Playback::Playing),
            AudioCall::Playback(hover_id, Playback::Playing),
            AudioCall::Playback(click_id, Playback::Playing),
        ]
    );
    audio.calls.clear();

    // 7. Replacing `bgm` with a ColorRect notifies removal; dropping manager removes choice sounds.
    s.create_color(
        SceneScope::ROOT,
        &ColorArgs {
            name: b"bgm".into(),
            priority: b"1".into(),
            x: b"0".into(),
            y: b"0".into(),
            width: b"4".into(),
            height: b"4".into(),
            color: b"black".into(),
        },
        &mut audio,
    )?;
    s.drop_manager(0, &mut audio);
    assert_eq!(
        audio.calls,
        vec![
            AudioCall::Remove(bgm_id),
            AudioCall::Remove(usual_id),
            AudioCall::Remove(hover_id),
            AudioCall::Remove(leave_id),
            AudioCall::Remove(click_id),
        ]
    );
    Ok(())
}

#[test]
fn disused_prunes_unlocked_idle_objects_and_respects_locks_and_active_media() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("card.jpg"),
        include_bytes!("../../fixtures/three_by_two.jpg"),
    )?;
    fs::write(dir.path().join("track.wav"), b"RIFF")?;
    let mut s = Scene::new(Vfs::mount(dir.path())?);
    let mut audio = NullAudio;

    // 1. ColorRect with active Fade + Disused survives until fade finishes, then prunes.
    rect(&mut s, b"box", 0, b"WHITE")?;
    fade(&mut s, b"box", b"100", b"0", b"null")?;
    s.request(SceneScope::ROOT, b"box", Some(b"Disused"), &mut audio)?;
    assert!(s.rectangle(b"box").unwrap().disused);
    s.advance_to_with(50, &mut audio)?;
    assert!(s.rectangle(b"box").is_some());
    s.advance_to_with(100, &mut audio)?;
    assert!(s.rectangle(b"box").is_none());

    // 2. Locked object with Disused stays alive until UnLock + tick.
    rect(&mut s, b"pinned", 0, b"WHITE")?;
    s.request(SceneScope::ROOT, b"pinned", Some(b"Lock"), &mut audio)?;
    s.request(SceneScope::ROOT, b"pinned", Some(b"Disused"), &mut audio)?;
    s.advance_to_with(120, &mut audio)?;
    assert!(s.rectangle(b"pinned").is_some());
    s.request(SceneScope::ROOT, b"pinned", Some(b"UnLock"), &mut audio)?;
    s.advance_to_with(120, &mut audio)?;
    assert!(s.rectangle(b"pinned").is_none());

    // 3. Playing Sound marked Disused stays alive until Stop, then prunes.
    s.create_sound(SceneScope::ROOT, b"se", b"SE", b"track", &mut audio)?;
    s.request(SceneScope::ROOT, b"se", Some(b"Play"), &mut audio)?;
    s.request(SceneScope::ROOT, b"se", Some(b"Disused"), &mut audio)?;
    s.advance_to_with(200, &mut audio)?;
    assert!(s.sounds().get(b"se").is_some());
    s.request(SceneScope::ROOT, b"se", Some(b"Stop"), &mut audio)?;
    s.advance_to_with(200, &mut audio)?;
    assert!(s.sounds().get(b"se").is_none());

    // 4. Texture marked Disused prunes when idle.
    tex(&mut s, b"pic", b"card.jpg")?;
    s.request(SceneScope::ROOT, b"pic", Some(b"Disused"), &mut audio)?;
    s.advance_to_with(210, &mut audio)?;
    assert!(s.texture(b"pic").is_none());
    Ok(())
}

#[test]
fn set_vertex_pivots_zoom_placement_and_validates_bounds() -> Result<()> {
    let dir = tempdir()?;
    let mut s = Scene::new(Vfs::mount(dir.path())?);
    let mut audio = NullAudio;
    // CreateColor 800 x 1200 at (0, 0).
    s.create_color(
        SceneScope::ROOT,
        &ColorArgs {
            name: b"bg".into(),
            priority: b"100".into(),
            x: b"0".into(),
            y: b"0".into(),
            width: b"800".into(),
            height: b"1200".into(),
            color: b"BLACK".into(),
        },
        &mut audio,
    )?;
    // Default center pivot with 1500% zoom -> (-200, -300, 1200, 1800).
    s.execute_command(
        b"Zoom",
        &[b"bg".into(), b"0".into(), b"1500".into(), b"1500".into()],
    )?;
    assert_eq!(
        s.sprite_rect(b"bg"),
        Some(crate::render::Rect {
            x: -200,
            y: -300,
            width: 1200,
            height: 1800,
        })
    );
    // SetVertex(400, 0) pins top-center -> (-200, 0, 1200, 1800).
    s.set_vertex(SceneScope::ROOT, b"bg", b"400", b"0");
    assert_eq!(s.rectangle(b"bg").unwrap().pivot, Some((400, 0)));
    assert_eq!(
        s.sprite_rect(b"bg"),
        Some(crate::render::Rect {
            x: -200,
            y: 0,
            width: 1200,
            height: 1800,
        })
    );
    // Keywords (left/top, right/bottom, center/middle).
    s.set_vertex(SceneScope::ROOT, b"bg", b"left", b"top");
    assert_eq!(s.rectangle(b"bg").unwrap().pivot, Some((0, 0)));
    assert_eq!(
        s.sprite_rect(b"bg"),
        Some(crate::render::Rect {
            x: 0,
            y: 0,
            width: 1200,
            height: 1800,
        })
    );
    s.set_vertex(SceneScope::ROOT, b"bg", b"right", b"bottom");
    assert_eq!(s.rectangle(b"bg").unwrap().pivot, Some((800, 1200)));
    assert_eq!(
        s.sprite_rect(b"bg"),
        Some(crate::render::Rect {
            x: -400,
            y: -600,
            width: 1200,
            height: 1800,
        })
    );
    // Out-of-range numeric axes keep their previous pivot; >=16-byte tokens are ignored.
    s.set_vertex(SceneScope::ROOT, b"bg", b"-1", b"9999");
    assert_eq!(s.rectangle(b"bg").unwrap().pivot, Some((800, 1200)));
    s.set_vertex(SceneScope::ROOT, b"bg", b"0123456789abcdef", b"0");
    assert_eq!(s.rectangle(b"bg").unwrap().pivot, Some((800, 1200)));
    s.set_vertex(SceneScope::ROOT, b"bg", b"center", b"middle");
    assert_eq!(s.rectangle(b"bg").unwrap().pivot, Some((400, 600)));
    Ok(())
}

#[test]
fn smoothing_request_rules_match_native_render_modes() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("card.jpg"),
        include_bytes!("../../fixtures/three_by_two.jpg"),
    )?;
    let mut s = Scene::new(Vfs::mount(dir.path())?);
    let mut audio = NullAudio;

    rect(&mut s, b"solid", 0, b"WHITE")?;
    tex(&mut s, b"tex", b"card.jpg")?;
    assert!(!s.rectangle(b"solid").unwrap().smoothing);
    assert!(!s.texture(b"tex").unwrap().smoothing);

    // Solid color rects ignore Smoothing (native 0x444ED2).
    s.request(SceneScope::ROOT, b"solid", Some(b"Smoothing"), &mut audio)?;
    assert!(!s.rectangle(b"solid").unwrap().smoothing);

    // Texture Smoothing works in NormalRender and propagates to Layer::smoothing.
    s.request(SceneScope::ROOT, b"tex", Some(b"Smoothing"), &mut audio)?;
    assert!(s.texture(b"tex").unwrap().smoothing);
    assert!(s.layers().iter().any(|l| l.smoothing));

    // NormalRender preserves smoothing (native 0x41313A); AddRender/SubRender clear it.
    s.request(SceneScope::ROOT, b"tex", Some(b"NormalRender"), &mut audio)?;
    assert!(s.texture(b"tex").unwrap().smoothing);
    s.request(SceneScope::ROOT, b"tex", Some(b"AddRender"), &mut audio)?;
    assert!(!s.texture(b"tex").unwrap().smoothing);
    // Smoothing while in AddRender has no effect.
    s.request(SceneScope::ROOT, b"tex", Some(b"Smoothing"), &mut audio)?;
    assert!(!s.texture(b"tex").unwrap().smoothing);

    s.request(SceneScope::ROOT, b"tex", Some(b"NormalRender"), &mut audio)?;
    s.request(SceneScope::ROOT, b"tex", Some(b"Smoothing"), &mut audio)?;
    assert!(s.texture(b"tex").unwrap().smoothing);
    s.request(SceneScope::ROOT, b"tex", Some(b"SubRender"), &mut audio)?;
    assert!(!s.texture(b"tex").unwrap().smoothing);

    s.request(SceneScope::ROOT, b"tex", Some(b"NormalRender"), &mut audio)?;
    s.request(SceneScope::ROOT, b"tex", Some(b"Smoothing"), &mut audio)?;
    s.request(SceneScope::ROOT, b"tex", Some(b"UnSmoothing"), &mut audio)?;
    assert!(!s.texture(b"tex").unwrap().smoothing);
    Ok(())
}

#[test]
fn sound_pan_and_frequency_tweens_clamp_and_forward_to_audio_backend() -> Result<()> {
    #[derive(Default)]
    struct PanFreqAudio {
        pans: Vec<(SoundId, i32)>,
        freqs: Vec<(SoundId, i32)>,
    }
    impl AudioBackend for PanFreqAudio {
        fn set_pan(&mut self, id: SoundId, pan: i32) {
            self.pans.push((id, pan));
        }
        fn set_frequency(&mut self, id: SoundId, factor: i32) {
            self.freqs.push((id, factor));
        }
    }

    let dir = tempdir()?;
    fs::write(dir.path().join("bgm.ogg"), b"OggS")?;
    let mut s = Scene::new(Vfs::mount(dir.path())?);
    let mut audio = PanFreqAudio::default();
    s.create_sound(SceneScope::ROOT, b"bgm", b"BGM", b"bgm", &mut audio)?;
    let id = s.sound_id(SceneScope::ROOT, b"bgm").unwrap();
    assert_eq!(s.sounds().get(b"bgm").unwrap().pan, 0);
    assert_eq!(s.sounds().get(b"bgm").unwrap().frequency, 1000);

    // Immediate pan with clamping (-1000..=1000) and relative adjustment.
    s.set_pan(
        SceneScope::ROOT,
        b"bgm",
        0,
        RelativeInt::Absolute(2500),
        None,
        &mut audio,
    );
    assert_eq!(s.sounds().get(b"bgm").unwrap().pan, 1000);
    s.set_pan(
        SceneScope::ROOT,
        b"bgm",
        100,
        RelativeInt::Relative(-2000),
        None,
        &mut audio,
    );
    assert_eq!(s.remain_time(SceneScope::ROOT, b"bgm"), 100);
    assert_eq!(s.duration_time(SceneScope::ROOT, b"bgm"), 100);
    s.advance_to_with(50, &mut audio)?;
    assert_eq!(s.sounds().get(b"bgm").unwrap().pan, 0);
    s.advance_to_with(100, &mut audio)?;
    assert_eq!(s.sounds().get(b"bgm").unwrap().pan, -1000);

    // Frequency clamps to >= 1 and interpolates over time.
    s.set_frequency(
        SceneScope::ROOT,
        b"bgm",
        0,
        RelativeInt::Absolute(0),
        None,
        &mut audio,
    );
    assert_eq!(s.sounds().get(b"bgm").unwrap().frequency, 1);
    s.set_frequency(
        SceneScope::ROOT,
        b"bgm",
        200,
        RelativeInt::Relative(999),
        None,
        &mut audio,
    );
    assert_eq!(s.remain_time(SceneScope::ROOT, b"bgm"), 200);
    s.advance_to_with(200, &mut audio)?;
    assert_eq!(s.sounds().get(b"bgm").unwrap().frequency, 500);
    s.advance_to_with(300, &mut audio)?;
    assert_eq!(s.sounds().get(b"bgm").unwrap().frequency, 1000);
    assert_eq!(audio.pans, vec![(id, 1000), (id, 0), (id, -1000)]);
    assert_eq!(audio.freqs, vec![(id, 1), (id, 500), (id, 1000)]);
    Ok(())
}

#[test]
fn create_window_validates_dimensions_and_stores_bounds() -> Result<()> {
    let dir = tempdir()?;
    let mut s = Scene::new(Vfs::mount(dir.path())?);
    let mut audio = NullAudio;

    // Non-numeric or negative width/height silently skips.
    s.create_window(
        SceneScope::ROOT,
        b"bad",
        b"100",
        b"0",
        b"0",
        b"Auto",
        b"100",
        Some(b"true"),
        &mut audio,
    )?;
    assert!(s.window(b"bad").is_none());
    s.create_window(
        SceneScope::ROOT,
        b"neg",
        b"100",
        b"0",
        b"0",
        b"-10",
        b"100",
        Some(b"false"),
        &mut audio,
    )?;
    assert!(s.window(b"neg").is_none());

    s.create_window(
        SceneScope::ROOT,
        b"box10",
        b"20500",
        b"center",
        b"middle",
        b"600",
        b"200",
        Some(b"TRUE"),
        &mut audio,
    )?;
    let w = s.window(b"box10").unwrap();
    assert_eq!(
        (w.priority, w.x, w.y, w.width, w.height, w.inherit_transform),
        (20500, 100, 200, 600, 200, true)
    );
    assert_eq!(
        s.image_dimensions(SceneScope::ROOT, b"box10"),
        Some((600, 200))
    );
    Ok(())
}

#[test]
fn disused_tracks_backend_playback_completion_and_preserves_paused_media() -> Result<()> {
    #[derive(Default)]
    struct LiveAudio {
        playing: std::collections::HashSet<SoundId>,
        removed: Vec<SoundId>,
    }
    impl AudioBackend for LiveAudio {
        fn remove(&mut self, id: SoundId) {
            self.playing.remove(&id);
            self.removed.push(id);
        }
        fn set_playback(&mut self, id: SoundId, p: Playback) {
            match p {
                Playback::Playing => {
                    self.playing.insert(id);
                }
                Playback::Paused | Playback::Stopped => {
                    self.playing.remove(&id);
                }
            }
        }
        fn is_playing(&self, id: SoundId) -> bool {
            self.playing.contains(&id)
        }
    }

    let dir = tempdir()?;
    fs::write(dir.path().join("se.ogg"), b"OggS")?;
    fs::write(
        dir.path().join("clip.nut"),
        include_bytes!("../../fixtures/movie_timestamps.nut"),
    )?;
    let mut s = Scene::new(Vfs::mount(dir.path())?);
    let mut audio = LiveAudio::default();

    // 1. Disused sound on a playback-tracking backend stays alive while playing, transitions to
    //    Stopped and prunes once the backend finishes playback (calling audio.remove).
    s.create_sound(SceneScope::ROOT, b"se", b"SE", b"se", &mut audio)?;
    let se_id = s.sound_id(SceneScope::ROOT, b"se").unwrap();
    s.request(SceneScope::ROOT, b"se", Some(b"Play"), &mut audio)?;
    s.request(SceneScope::ROOT, b"se", Some(b"Disused"), &mut audio)?;
    s.advance_to_with(50, &mut audio)?;
    assert!(s.sounds().get(b"se").is_some());
    // Simulate clip ending naturally in the backend.
    audio.playing.remove(&se_id);
    s.advance_to_with(100, &mut audio)?;
    assert!(s.sounds().get(b"se").is_none());
    assert_eq!(audio.removed, vec![se_id]);

    // 2. Non-disused sound also updates playback to Stopped when backend playback finishes.
    s.create_sound(SceneScope::ROOT, b"keep", b"SE", b"se", &mut audio)?;
    let keep_id = s.sound_id(SceneScope::ROOT, b"keep").unwrap();
    s.request(SceneScope::ROOT, b"keep", Some(b"Play"), &mut audio)?;
    assert_eq!(s.sounds().get(b"keep").unwrap().playback, Playback::Playing);
    audio.playing.remove(&keep_id);
    s.advance_to_with(120, &mut audio)?;
    assert_eq!(s.sounds().get(b"keep").unwrap().playback, Playback::Stopped);

    // 3. Paused sound marked Disused survives advance_to_with until explicitly stopped.
    s.create_sound(SceneScope::ROOT, b"paused_se", b"SE", b"se", &mut audio)?;
    s.request(SceneScope::ROOT, b"paused_se", Some(b"Play"), &mut audio)?;
    s.request(SceneScope::ROOT, b"paused_se", Some(b"Disused"), &mut audio)?;
    s.request(SceneScope::ROOT, b"paused_se", Some(b"Pause"), &mut audio)?;
    s.advance_to_with(150, &mut audio)?;
    assert!(s.sounds().get(b"paused_se").is_some());
    s.request(SceneScope::ROOT, b"paused_se", Some(b"Stop"), &mut audio)?;
    s.advance_to_with(160, &mut audio)?;
    assert!(s.sounds().get(b"paused_se").is_none());

    // 4. Paused movie marked Disused survives advance_to_with, then prunes after Resume + EOF.
    command_in(
        &mut s,
        SceneScope::ROOT,
        b"CreateMovie",
        &[b"mv", b"1", b"0", b"0", b"false", b"false", b"clip.nut"],
        &mut audio,
    )?;
    s.request(SceneScope::ROOT, b"mv", Some(b"Disused"), &mut audio)?;
    s.request(SceneScope::ROOT, b"mv", Some(b"Pause"), &mut audio)?;
    s.advance_to_with(500, &mut audio)?;
    assert!(s.movie(b"mv").is_some());
    s.request(SceneScope::ROOT, b"mv", Some(b"Resume"), &mut audio)?;
    // Movie is 200ms long: after 256ms of playback it reaches EOF and prunes.
    s.advance_to_with(800, &mut audio)?;
    assert!(s.movie(b"mv").is_none());
    Ok(())
}

#[test]
fn movie_replay_remaining_ms_never_schedules_dead_wake_before_sample_tick() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("clip.nut"),
        include_bytes!("../../fixtures/movie_timestamps.nut"),
    )?;
    let mut s = Scene::new(Vfs::mount(dir.path())?);
    let mut audio = NullAudio;
    command_in(
        &mut s,
        SceneScope::ROOT,
        b"CreateMovie",
        &[b"mv", b"1", b"0", b"0", b"false", b"false", b"clip.nut"],
        &mut audio,
    )?;
    // First pass learns known_end_ms = Some(200).
    s.advance_to_with(224, &mut audio)?;
    assert!(!s.movie(b"mv").unwrap().is_playing());
    // Second pass at t = 1000: advance to 1192 (last_copy = 1192, end_at = 1200).
    s.advance_to_with(1000, &mut audio)?;
    s.request(SceneScope::ROOT, b"mv", Some(b"Play"), &mut audio)?;
    for tick in [1032, 1064, 1096, 1128, 1160, 1192] {
        s.advance_to_with(tick, &mut audio)?;
    }
    assert!(s.movie(b"mv").unwrap().is_playing());
    // Must wait for the real 32ms sample tick (1224), not schedule a no-op wake at 1200 (8ms).
    assert_eq!(s.movie(b"mv").unwrap().remaining_ms(1192), Some(32));
    s.advance_to_with(1224, &mut audio)?;
    assert!(!s.movie(b"mv").unwrap().is_playing());
    Ok(())
}

#[test]
fn gallery_progress_flag_handles_backslashes_and_cp932_trail_bytes() {
    use super::texture::gallery_progress_flag;
    assert_eq!(
        gallery_progress_flag(b"cg\\bg\\bg001.jpg"),
        Some(b"#bg001".to_vec())
    );
    // CP932 "ソ" is 0x83 0x5C (trail byte 0x5C == '\\') — must NOT split inside "ソ".
    let mut path = b"cg/bg/bg_".to_vec();
    path.extend_from_slice(&[0x83, 0x5C]);
    path.extend_from_slice(b"test.png");
    let mut expected = b"#bg_".to_vec();
    expected.extend_from_slice(&[0x83, 0x5C]);
    expected.extend_from_slice(b"test");
    assert_eq!(gallery_progress_flag(&path), Some(expected));
}

#[test]
fn looping_movie_resyncs_audio_on_each_video_wrap() -> Result<()> {
    #[derive(Default)]
    struct MovieAudioSpy {
        loops: Vec<(SoundId, bool)>,
        seeks: Vec<(SoundId, u64)>,
        playbacks: Vec<(SoundId, Playback)>,
        active: std::collections::HashSet<SoundId>,
    }

    impl AudioBackend for MovieAudioSpy {
        fn create_movie_audio(&mut self, id: SoundId, _path: &std::path::Path) -> Result<bool> {
            self.active.insert(id);
            Ok(true)
        }
        fn remove(&mut self, id: SoundId) {
            self.active.remove(&id);
        }
        fn set_loop(&mut self, id: SoundId, looping: bool) {
            self.loops.push((id, looping));
        }
        fn seek_ms(&mut self, id: SoundId, ms: u64) {
            self.seeks.push((id, ms));
        }
        fn set_playback(&mut self, id: SoundId, state: Playback) {
            self.playbacks.push((id, state));
        }
        fn track_count(&self) -> usize {
            self.active.len()
        }
    }

    let dir = tempdir()?;
    fs::write(
        dir.path().join("clip.nut"),
        include_bytes!("../../fixtures/movie_timestamps.nut"),
    )?;
    let mut s = Scene::new(Vfs::mount(dir.path())?);
    let mut audio = MovieAudioSpy::default();

    // Create a looping 200 ms movie.
    command_in(
        &mut s,
        SceneScope::ROOT,
        b"CreateMovie",
        &[b"mv", b"1", b"0", b"0", b"true", b"false", b"clip.nut"],
        &mut audio,
    )?;
    let sid = s.movie(b"mv").unwrap().sound_id();
    assert_eq!(audio.track_count(), 1);
    // Audio backend loop flag must be false so video loop wraps act as master sync clock.
    assert_eq!(audio.loops, vec![(sid, false)]);
    assert_eq!(audio.seeks, Vec::new());

    // Step in 32 ms ticks across 4 full loops (0..=960 ms).
    for step in 1..=30 {
        s.advance_to_with(step * 32, &mut audio)?;
    }
    // 960 / 200 = 4 wraps (at t=224, 416, 608, 800 ms, quantized to the clip's time_base).
    assert_eq!(
        audio.seeks,
        vec![(sid, 23), (sid, 15), (sid, 7), (sid, 0)],
        "looping movie must re-sync audio to exact wrapped video position on every loop"
    );
    assert_eq!(
        audio.playbacks.len(),
        5, // initial Play + 4 loop-wrap Play restarts
        "each loop wrap must restart playback in case shorter audio reached EOF"
    );

    // Deleting the movie cleans up its audio track cleanly.
    s.execute_command_in(SceneScope::ROOT, b"Delete", &[b"mv".to_vec()], &mut audio)?;
    assert_eq!(audio.track_count(), 0);
    Ok(())
}

#[test]
fn sync_all_audio_removes_eof_restored_text_voice_without_leaking() -> Result<()> {
    #[derive(Default)]
    struct VoiceRestoreAudio {
        tracks: std::collections::HashSet<SoundId>,
        duration: u64,
    }

    impl AudioBackend for VoiceRestoreAudio {
        fn create(&mut self, id: SoundId, _source: &SoundSource) -> Result<()> {
            self.tracks.insert(id);
            Ok(())
        }
        fn remove(&mut self, id: SoundId) {
            self.tracks.remove(&id);
        }
        fn duration_ms(&self, id: SoundId) -> u64 {
            if self.tracks.contains(&id) {
                self.duration
            } else {
                0
            }
        }
        fn track_count(&self) -> usize {
            self.tracks.len()
        }
    }

    let dir = tempdir()?;
    fs::write(dir.path().join("voice.ogg"), b"OggS")?;
    let mut s = Scene::new(Vfs::mount(dir.path())?);
    let mut dummy = NullAudio;
    // Create a Text object with an active voice pointing at `voice.ogg`, then simulate
    // snapshot restore where saved voice cursor >= audio duration.
    s.create_text(
        SceneScope::ROOT,
        b"tb",
        b"10",
        b"0",
        b"0",
        b"400",
        b"100",
        b"hi",
        &|_| None,
        &mut dummy,
    )?;
    for obj in s.objects.values_mut() {
        if let Object::Text(text) = obj {
            text.active_voice = Some(super::text::TextVoice {
                name: b"v".to_vec(),
                class: b"c".to_vec(),
                src: b"voice".to_vec(),
                should_play: true,
            });
            text.restored_voice_playing = true;
            text.restored_voice_pos_ms = 5_000;
        }
    }

    let mut audio = VoiceRestoreAudio {
        tracks: std::collections::HashSet::new(),
        duration: 1_500,
    };
    s.sync_all_audio(0, &mut audio)?;
    assert_eq!(
        audio.track_count(),
        0,
        "at-EOF restored text voice must remove the Phase-1 created track rather than leaking it"
    );
    for obj in s.objects.values() {
        if let Object::Text(text) = obj {
            assert!(!text.voice_audio_active);
        }
    }
    Ok(())
}

#[test]
fn looping_movie_audio_sync_prevents_double_advance_and_handles_tail_pause_seek_and_longer_audio(
) -> Result<()> {
    #[derive(Clone, Copy)]
    struct MockTrack {
        playback: Playback,
        looping: bool,
        pos_ms: u64,
        dur_ms: u64,
    }

    struct MockTimedAudio {
        clock_ms: u64,
        default_dur_ms: u64,
        tracks: std::collections::HashMap<SoundId, MockTrack>,
    }

    impl MockTimedAudio {
        fn new(default_dur_ms: u64) -> Self {
            Self {
                clock_ms: 0,
                default_dur_ms,
                tracks: std::collections::HashMap::new(),
            }
        }
    }

    impl AudioBackend for MockTimedAudio {
        fn create_movie_audio(&mut self, id: SoundId, _path: &std::path::Path) -> Result<bool> {
            self.tracks.insert(
                id,
                MockTrack {
                    playback: Playback::Stopped,
                    looping: false,
                    pos_ms: 0,
                    dur_ms: self.default_dur_ms,
                },
            );
            Ok(true)
        }
        fn remove(&mut self, id: SoundId) {
            self.tracks.remove(&id);
        }
        fn set_loop(&mut self, id: SoundId, looping: bool) {
            if let Some(t) = self.tracks.get_mut(&id) {
                t.looping = looping;
            }
        }
        fn seek_ms(&mut self, id: SoundId, ms: u64) {
            if let Some(t) = self.tracks.get_mut(&id) {
                t.pos_ms = ms.min(t.dur_ms);
                if t.playback == Playback::Playing && !t.looping && t.pos_ms >= t.dur_ms {
                    t.playback = Playback::Stopped;
                    t.pos_ms = 0;
                }
            }
        }
        fn set_playback(&mut self, id: SoundId, state: Playback) {
            if let Some(t) = self.tracks.get_mut(&id) {
                match state {
                    Playback::Playing => {
                        if t.playback == Playback::Playing {
                            return;
                        }
                        if !t.looping && t.pos_ms >= t.dur_ms {
                            t.playback = Playback::Stopped;
                            t.pos_ms = 0;
                        } else {
                            t.playback = Playback::Playing;
                        }
                    }
                    Playback::Paused => t.playback = Playback::Paused,
                    Playback::Stopped => {
                        t.playback = Playback::Stopped;
                        t.pos_ms = 0;
                    }
                }
            }
        }
        fn advance_to(&mut self, now_ms: u64) {
            if now_ms <= self.clock_ms {
                return;
            }
            let dt = now_ms - self.clock_ms;
            self.clock_ms = now_ms;
            for t in self.tracks.values_mut() {
                if t.playback == Playback::Playing {
                    let next = t.pos_ms.saturating_add(dt);
                    if !t.looping && next >= t.dur_ms {
                        t.playback = Playback::Stopped;
                        t.pos_ms = 0;
                    } else if t.looping && t.dur_ms > 0 {
                        t.pos_ms = next % t.dur_ms;
                    } else {
                        t.pos_ms = next;
                    }
                }
            }
        }
        fn sync_clock_ms(&mut self, now_ms: u64) {
            self.clock_ms = now_ms;
        }
        fn duration_ms(&self, id: SoundId) -> u64 {
            self.tracks.get(&id).map_or(0, |t| t.dur_ms)
        }
        fn position_ms(&self, id: SoundId) -> u64 {
            self.tracks.get(&id).map_or(0, |t| t.pos_ms)
        }
        fn is_playing(&self, id: SoundId) -> bool {
            self.tracks
                .get(&id)
                .is_some_and(|t| t.playback == Playback::Playing)
        }
        fn pause_if_playing(&mut self, id: SoundId) -> bool {
            if let Some(t) = self.tracks.get_mut(&id) {
                if t.playback == Playback::Playing {
                    t.playback = Playback::Paused;
                    return true;
                }
            }
            false
        }
        fn tracks_playback(&self) -> bool {
            true
        }
        fn track_count(&self) -> usize {
            self.tracks.len()
        }
    }

    let dir = tempdir()?;
    fs::write(
        dir.path().join("clip.nut"),
        include_bytes!("../../fixtures/movie_timestamps.nut"),
    )?;
    let vfs = Vfs::mount(dir.path())?;

    // --- Case 1: Shorter audio (a_dur = 190 ms < v_dur = 200 ms) ---
    let mut s = Scene::new(Arc::clone(&vfs));
    let mut audio = MockTimedAudio::new(190);
    command_in(
        &mut s,
        SceneScope::ROOT,
        b"CreateMovie",
        &[b"mv", b"1", b"0", b"0", b"true", b"false", b"clip.nut"],
        &mut audio,
    )?;
    let sid = s.movie(b"mv").unwrap().sound_id();

    // Advance into silent tail (190 <= 192 < 200 ms): audio naturally stops at EOF.
    for tick in [32u64, 64, 96, 128, 160] {
        s.advance_to_with(tick, &mut audio)?;
        assert!(audio.is_playing(sid));
        assert_eq!(audio.position_ms(sid), tick);
    }
    s.advance_to_with(192, &mut audio)?;
    assert!(
        !audio.is_playing(sid),
        "audio must stop at EOF in silent tail"
    );

    // Overlay suspend/resume during silent tail must NOT resurrect audio from 0 ms!
    s.suspend_for_overlay(&mut audio);
    s.resume_from_overlay(&mut audio);
    assert!(
        !audio.is_playing(sid),
        "overlay resume in silent tail must not resurrect finished audio"
    );

    // Pause + Resume during silent tail must NOT resurrect audio from 0 ms!
    s.request(SceneScope::ROOT, b"mv", Some(b"Pause"), &mut audio)?;
    s.request(SceneScope::ROOT, b"mv", Some(b"Resume"), &mut audio)?;
    assert!(
        !audio.is_playing(sid),
        "Pause+Resume in silent tail must not resurrect finished audio"
    );

    // Next video wrap at t=224 (dt=32 ms): audio MUST land at exact wrapped 23 ms, NOT 23+32=55 ms!
    s.advance_to_with(224, &mut audio)?;
    assert!(audio.is_playing(sid));
    assert_eq!(
        audio.position_ms(sid),
        23,
        "loop wrap must not double-advance audio by +dt on the wrap tick"
    );

    // Large step (dt=232 ms, t=224 -> 456 ms) crossing loop 2: audio MUST land at exact 55 ms!
    s.advance_to_with(456, &mut audio)?;
    assert!(audio.is_playing(sid));
    assert_eq!(
        audio.position_ms(sid),
        55,
        "large dt step across loop boundary must land at exact wrapped video time"
    );

    // Enter silent tail again (t=592 -> wrapped 191 ms >= 190 ms), then SetStream("mv", 50) while Playing!
    s.advance_to_with(592, &mut audio)?;
    assert!(!audio.is_playing(sid));
    s.set_stream(SceneScope::ROOT, b"mv", 50, &mut audio)?;
    assert!(
        audio.is_playing(sid),
        "SetStream back below a_dur on a playing movie must restart audio"
    );
    assert_eq!(audio.position_ms(sid), 50);

    // Enter silent tail again, Pause, SetStream(60) while Paused, then Resume -> plays from 60 ms!
    s.advance_to_with(734, &mut audio)?; // 50 + 142 = 192 ms -> silent tail
    assert!(!audio.is_playing(sid));
    s.request(SceneScope::ROOT, b"mv", Some(b"Pause"), &mut audio)?;
    s.set_stream(SceneScope::ROOT, b"mv", 60, &mut audio)?;
    assert!(!audio.is_playing(sid));
    s.request(SceneScope::ROOT, b"mv", Some(b"Resume"), &mut audio)?;
    assert!(
        audio.is_playing(sid),
        "Resume after Paused SetStream below a_dur must play audio"
    );
    assert_eq!(audio.position_ms(sid), 60);

    // Paused SetStream into silent tail (>= a_dur=190) + Resume -> stays silent until next wrap.
    s.request(SceneScope::ROOT, b"mv", Some(b"Pause"), &mut audio)?;
    s.set_stream(SceneScope::ROOT, b"mv", 195, &mut audio)?;
    // Verify sync_all_audio on a Paused silent-tail movie also keeps audio Stopped on Resume!
    let mut restored_audio = MockTimedAudio::new(190);
    s.sync_all_audio(734, &mut restored_audio)?;
    s.request(
        SceneScope::ROOT,
        b"mv",
        Some(b"Resume"),
        &mut restored_audio,
    )?;
    assert!(
        !restored_audio.is_playing(sid),
        "sync_all_audio + Resume of Paused silent-tail movie must not resurrect audio"
    );

    // --- Case 2: Longer audio (a_dur = 260 ms > v_dur = 200 ms) ---
    let mut s_long = Scene::new(Arc::clone(&vfs));
    let mut audio_long = MockTimedAudio::new(260);
    command_in(
        &mut s_long,
        SceneScope::ROOT,
        b"CreateMovie",
        &[b"mv", b"1", b"0", b"0", b"true", b"false", b"clip.nut"],
        &mut audio_long,
    )?;
    let sid_long = s_long.movie(b"mv").unwrap().sound_id();
    for step in 1..=10 {
        s_long.advance_to_with(step * 32, &mut audio_long)?;
    }
    // t=320 -> wrapped at t=224 to 23 ms, then advanced 96 ms (320-224) -> 119 ms (within 1 ms of v_pos=119).
    let expected_pos = s_long.movie(b"mv").unwrap().position_ms(320);
    assert!(audio_long.is_playing(sid_long));
    assert!(
        (audio_long.position_ms(sid_long) as i64 - expected_pos as i64).abs() <= 1,
        "longer-audio looping movie must wrap with video (a_pos={}, v_pos={})",
        audio_long.position_ms(sid_long),
        expected_pos
    );
    Ok(())
}
