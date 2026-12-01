use super::*;
use crate::render::{compose_cpu, FRAME_BYTES};
use crate::sound::Playback;
use std::{fs, rc::Rc};
use tempfile::tempdir;

fn command(scene: &mut Scene<'_>, word: &[u8], args: &[&[u8]]) -> Result<()> {
    scene.execute_command(word, &args.iter().map(|a| a.to_vec()).collect::<Vec<_>>())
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
    let mut s = Scene::new(&vfs);
    command(&mut s, b"CreateName", &[b"group"])?;
    let create = |s: &mut Scene<'_>, file: &[u8]| {
        command(
            s,
            b"CreateMovie",
            &[b"group/clip", b"12", b"0", b"0", b"true", b"false", file],
        )
    };
    create(&mut s, b"clip.ngs")?;
    let pts = |s: &Scene<'_>| s.movie(b"group/clip").unwrap().frame_pts_us();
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

    s.request(b"group/clip", Some(b"Pause"))?;
    s.advance_to(300)?;
    assert_eq!(pts(&s), 160_000);
    s.request(b"group/clip", Some(b"Resume"))?;
    s.advance_to(342)?;
    assert_eq!(pts(&s), 0); // 211 ms wraps the 200 ms clip.
    s.advance_to(387)?;
    assert_eq!(pts(&s), 40_000);
    s.request(b"group/clip", Some(b"Stop"))?;
    s.advance_to(600)?;
    assert_eq!(pts(&s), 0);
    s.request(b"group/clip", Some(b"Play"))?;
    s.advance_to(760)?;
    assert_eq!(pts(&s), 160_000);
    create(&mut s, b"clip.ngs")?;
    assert_eq!(pts(&s), 0);
    command(&mut s, b"Delete", &[b"group"])?;
    assert!(s.movie(b"group/clip").is_none());
    assert!(s.layers().is_empty());
    Ok(())
}

fn rect(scene: &mut Scene<'_>, name: &[u8], x: i32, color: &[u8]) -> Result<()> {
    scene.create_color(&ColorArgs {
        name: name.into(),
        priority: b"5".into(),
        x: x.to_string().into(),
        y: b"0".into(),
        width: b"4".into(),
        height: b"1".into(),
        color: color.into(),
    })
}
fn tex(scene: &mut Scene<'_>, name: &[u8], file: &[u8]) -> Result<()> {
    scene.create_texture(&TextureArgs {
        name: name.into(),
        priority: b"5".into(),
        x: b"0".into(),
        y: b"0".into(),
        source: file.into(),
    })
}
fn fade(
    scene: &mut Scene<'_>,
    target: &[u8],
    duration: &[u8],
    level: &[u8],
    ease: &[u8],
) -> Result<()> {
    scene.fade(&FadeArgs {
        target: target.into(),
        duration: Some(duration.into()),
        opacity: Some(level.into()),
        ease: Some(ease.into()),
        wait: Some(b"false".into()),
    })
}

#[test]
fn named_images_share_pixels_and_replacement_keeps_existing_textures_alive() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("art.jpg"),
        include_bytes!("../../fixtures/three_by_two.jpg"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(&vfs);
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
    let mut scene = Scene::new(&vfs);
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
    let mut s = Scene::new(&vfs);
    command(&mut s, b"CreateChoice", &[b"menu"])?;
    s.set_alias(b"menu", Some(b"list"))?;
    rect(&mut s, b"menu/MouseOver/label", 0, b"red")?;
    rect(&mut s, b"menuTop", 0, b"blue")?;
    rect(&mut s, b"missing/child", 0, b"white")?;
    assert!(s.rectangle(b"missing/child").is_none());
    s.set_alias(b"menu/MouseOver/label", Some(b"glyph"))?;
    s.request(b"@list/MouseOver/*", Some(b"Lock"))?;
    rect(&mut s, b"menu/MouseOver/label", 0, b"green")?;
    assert_eq!(s.rectangle(b"@glyph").unwrap().surface.argb, 0xffff0000);
    fade(&mut s, b"menu*ignored", b"0", b"0", b"null")?;
    assert_eq!(s.rectangle(b"menuTop").unwrap().opacity, 0);
    assert_eq!(s.rectangle(b"@glyph").unwrap().opacity, 255);
    fade(&mut s, b"menu*/*/*", b"0", b"500", b"null")?;
    assert_eq!(s.rectangle(b"@glyph").unwrap().opacity, 127);
    s.request(b"@glyph", Some(b"UnLock"))?;
    command(&mut s, b"Delete", &[b"menu*"])?;
    assert!(s.rectangle(b"@glyph").is_none());
    assert!(s.rectangle(b"menuTop").is_none());
    Ok(())
}

#[test]
fn logical_clock_samples_and_replaces_independent_actions() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(&vfs);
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
    s.create_sound(b"music", b"SILENT", b"synthetic")?;
    s.request(b"music", Some(b"Play"))?;
    command(&mut s, b"SetLoop", &[b"music", b"true"])?;
    s.set_volume(b"music", 100, 200, None);
    s.advance_to(450)?;
    assert_eq!(s.sounds().get(b"music").unwrap().volume, 600);
    assert_eq!(
        s.sounds().get(b"music").unwrap().playback,
        Playback::Playing
    );
    assert!(s.sounds().get(b"music").unwrap().looping);
    s.request(b"music", Some(b"Disused"))?;
    assert!(s.sounds().get(b"music").unwrap().disused);
    Ok(())
}

#[test]
fn erased_hit_children_still_gate_pointer_and_keyboard_activation() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut s = Scene::new(&vfs);
    for (name, x) in [(b"first".as_slice(), 2), (b"other".as_slice(), 8)] {
        command(&mut s, b"CreateChoice", &[name])?;
        let hit = node::join(name, b"MouseUsual/hit");
        rect(&mut s, &hit, x, b"#ffff")?;
        s.request(&hit, Some(b"Erase"))?;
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
    assert_eq!(s.take_process_events().len(), 2);
    assert_eq!(s.navigate(b"DOWN"), Some((10, 0)));
    assert_eq!(s.focused_choice(), Some(b"other".as_slice()));
    s.pointer(Some((1, 0)));
    assert!(s.focused_choice().is_none());
    s.pointer(Some((3, 0)));
    assert_eq!(s.focused_choice(), Some(b"first".as_slice()));
    assert_eq!(s.rectangle(b"first/MouseOver/text").unwrap().opacity, 255);
    let events = s.take_process_events();
    assert!(matches!(events.last(),Some(ProcessEvent::Start{function,..}) if function==b"Open"));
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
    let mut s = Scene::new(&vfs);
    command(&mut s, b"CreateChoice", &[b"option"])?;
    tex(&mut s, b"option/MouseUsual/area", b"area.png")?;
    s.request(b"option/MouseUsual/area", Some(b"Erase"))?;
    fade(&mut s, b"*/*/*", b"0", b"0", b"null")?;
    s.pointer(Some((0, 0)));
    assert!(s.focused_choice().is_none());
    s.pointer(Some((1, 0)));
    assert_eq!(s.focused_choice(), Some(b"option".as_slice()));
    s.pointer(Some((2, 0)));
    assert!(s.focused_choice().is_none());
    Ok(())
}
