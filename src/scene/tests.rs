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
        &mut NullAudio,
    )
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
    assert_eq!(audio.calls, vec![AudioCall::Remove(SoundId(sound_id.0))]);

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
