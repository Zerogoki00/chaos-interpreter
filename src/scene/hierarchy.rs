use super::cube::{Camera, Cube};
use super::effects::{
    apply_tone_argb, parse_bezier_segments, BezierMove, BlurState, DrawEffectState, LensEffect,
    ShadeLevel, ShakeState, SplitKind, SplitState, ToneKind, WaveKind, WaveState,
};
use super::input::STATES;
use super::node::join;
use super::{
    decimal, integer_token, sprite_position, Ease, Kind, Node, Object, ProcessEvent, Scene,
    SceneScope, TextureSource, Tween, UserFileReader,
};
use crate::image::ImageSurface;
use crate::render::Rect;
use crate::sound::{AudioBackend, NullAudio};
use crate::vfs::display_bytes;
use anyhow::{bail, Context, Result};
use std::rc::Rc;

pub(crate) struct Transition {
    pub source: TextureSource,
    pub source_path: Option<Vec<u8>>,
    pub image: Rc<ImageSurface>,
    pub time: Tween<1>,
    pub edge: i32,
    pub from: i32,
    pub to: i32,
}

fn resolve_relative_coord(
    tok: &[u8],
    current: i32,
    parent_origin: i32,
    resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
) -> Option<i32> {
    if let Some(rest) = tok.strip_prefix(b"@") {
        if matches!(rest.first(), Some(b'$' | b'#')) {
            let v = resolve_var(rest)?;
            Some(current.wrapping_add(v as i32))
        } else {
            Some(current.wrapping_add(decimal(rest)))
        }
    } else {
        Some(decimal(tok).wrapping_add(parent_origin))
    }
}

impl Scene {
    pub(crate) fn load_image(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        source: &[u8],
        user_reader: Option<UserFileReader<'_>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<Option<Vec<u8>>> {
        // Native LoadImage (0x40A8C0) loads via 0x4523C0 only, not named images,
        // and records gallery progress via 0x450690.
        let Some((image, gallery)) = self.file_image(source, true, user_reader)? else {
            return Ok(None);
        };
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(gallery);
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(gallery);
        }
        self.insert_object(
            target_manager,
            &canonical_name,
            Kind::Image,
            0,
            0,
            0,
            audio,
            |node| Object::Image { node, image },
        );
        Ok(gallery)
    }

    pub fn execute_command(&mut self, command: &[u8], args: &[Vec<u8>]) -> Result<()> {
        self.execute_command_in(SceneScope::ROOT, command, args, &mut NullAudio)
    }

    pub fn execute_command_in(
        &mut self,
        scope: SceneScope<'_>,
        command: &[u8],
        args: &[Vec<u8>],
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        self.execute_command_with_vars(scope, command, args, &|_| None, None, audio)
    }

    pub(crate) fn execute_command_with_vars(
        &mut self,
        scope: SceneScope<'_>,
        command: &[u8],
        args: &[Vec<u8>],
        resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
        user_reader: Option<UserFileReader<'_>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let arg = |i: usize| {
            args.get(i)
                .map(Vec::as_slice)
                .with_context(|| format!("missing {} argument {}", display_bytes(command), i + 1))
        };
        let name = arg(0)?;
        match command {
            b"CreateMovie" => {
                // The original reader returns -1 for any unrecognized flag. Both movie
                // flags are tested for nonzero, so only the word "false" disables one.
                let [looping, packed_alpha] =
                    [arg(4)?, arg(5)?].map(|flag| !flag.eq_ignore_ascii_case(b"false"));
                self.create_movie(
                    scope,
                    name,
                    decimal(arg(1)?),
                    [arg(2)?, arg(3)?],
                    looping,
                    packed_alpha,
                    arg(6)?,
                    audio,
                )?;
            }
            b"LoadImage" => {
                self.load_image(scope, name, arg(1)?, user_reader, audio)?;
            }
            b"LoadColor" => {
                self.load_color(scope, name, arg(1)?, arg(2)?, arg(3)?, audio)?;
            }
            b"LoadClipImage" => {
                self.load_clip_image(
                    scope,
                    name,
                    arg(1)?,
                    arg(2)?,
                    arg(3)?,
                    arg(4)?,
                    arg(5)?,
                    user_reader,
                    audio,
                )?;
            }
            b"CreateClipTexture" => {
                self.create_clip_texture(
                    scope,
                    name,
                    arg(1)?,
                    arg(2)?,
                    arg(3)?,
                    arg(4)?,
                    arg(5)?,
                    arg(6)?,
                    arg(7)?,
                    arg(8)?,
                    user_reader,
                    audio,
                )?;
            }
            b"CreateMask" => {
                let source = arg(4)?;
                let Some(image) = self.mask_image_source(scope, source, user_reader)? else {
                    return Ok(());
                };
                let Some((target_manager, canonical_name)) =
                    self.resolve_creation_target(scope.manager, name)?
                else {
                    return Ok(());
                };
                if !self.can_create(target_manager, &canonical_name) {
                    return Ok(());
                }
                let parent = self.parent_placement(target_manager, &canonical_name);
                let pos = sprite_position(
                    arg(2)?,
                    arg(3)?,
                    image.surface.width,
                    image.surface.height,
                    parent,
                    true,
                )?;
                let inherit_position = args.get(5).is_some_and(|v| v.eq_ignore_ascii_case(b"true"));
                if let Some((x, y)) = pos {
                    self.insert_object(
                        target_manager,
                        &canonical_name,
                        Kind::Mask,
                        decimal(arg(1)?),
                        x,
                        y,
                        audio,
                        |mut node| {
                            node.inherit_position = inherit_position;
                            Object::Mask {
                                node,
                                image,
                                inherit_position,
                            }
                        },
                    );
                } else {
                    self.remove_at(target_manager, &canonical_name, audio);
                }
            }
            b"CreateName" => {
                let Some((target_manager, canonical_name)) =
                    self.resolve_creation_target(scope.manager, name)?
                else {
                    return Ok(());
                };
                if self.can_create(target_manager, &canonical_name) {
                    self.insert_object(
                        target_manager,
                        &canonical_name,
                        Kind::Group,
                        0,
                        0,
                        0,
                        audio,
                        |mut node| {
                            // Native `0x433ED0` clears `+972` so actions on a group do not
                            // automatically recurse into arbitrary children.
                            node.inherit_position = false;
                            Object::Group(node)
                        },
                    );
                }
            }
            b"CreateChoice" => {
                let Some((target_manager, canonical_name)) =
                    self.resolve_creation_target(scope.manager, name)?
                else {
                    return Ok(());
                };
                if self.can_create(target_manager, &canonical_name) {
                    self.insert_object(
                        target_manager,
                        &canonical_name,
                        Kind::Choice,
                        0,
                        0,
                        0,
                        audio,
                        |mut node| {
                            node.inherit_position = false;
                            Object::Choice {
                                node,
                                state: b"MouseUsual",
                            }
                        },
                    );
                    for state in STATES {
                        self.insert_object(
                            target_manager,
                            &join(&canonical_name, state),
                            Kind::Group,
                            0,
                            0,
                            0,
                            audio,
                            |mut node| {
                                node.inherit_position = false;
                                Object::Group(node)
                            },
                        );
                    }
                }
            }
            b"CreateProcess" => {
                let Some((target_manager, canonical_name)) =
                    self.resolve_creation_target(scope.manager, name)?
                else {
                    return Ok(());
                };
                let function = arg(4)?;
                if !function.is_empty() && self.can_create(target_manager, &canonical_name) {
                    let id = self.insert_object(
                        target_manager,
                        &canonical_name,
                        Kind::Process,
                        decimal(arg(1)?),
                        decimal(arg(2)?),
                        decimal(arg(3)?),
                        audio,
                        |node| Object::Process {
                            node,
                            function: function.to_vec(),
                            active: false,
                        },
                    );
                    self.events.push(ProcessEvent::Create {
                        id,
                        manager: target_manager,
                        object: canonical_name,
                        function: function.into(),
                    });
                }
            }
            b"CreateCube" => {
                let faces = [arg(2)?, arg(3)?, arg(4)?, arg(5)?, arg(6)?, arg(7)?];
                self.create_cube(scope, name, decimal(arg(1)?), faces, user_reader, audio)?;
            }
            b"CreateCamera" => {
                self.create_camera(scope, name, arg(1)?, arg(2)?, arg(3)?, audio)?;
            }
            b"CreateEffect" => {
                self.create_effect(
                    scope,
                    name,
                    arg(1)?,
                    arg(2)?,
                    arg(3)?,
                    arg(4)?,
                    arg(5)?,
                    arg(6)?,
                    resolve_var,
                    audio,
                )?;
            }
            b"Delete" => {
                for id in self.selected(scope.manager, name) {
                    if self.node(id).is_some_and(|n| !n.locked) {
                        self.remove_subtree(id, audio);
                    }
                }
            }
            b"SetLoop" => {
                let enabled = arg(1)?.eq_ignore_ascii_case(b"true");
                for id in self.selected(scope.manager, name) {
                    if let Some(Object::Sound(sound)) = self.objects.get_mut(&id) {
                        sound.looping = enabled;
                        audio.set_loop(sound.sound_id(), enabled);
                    }
                }
            }
            b"Move" => {
                self.move_targets(
                    scope,
                    name,
                    decimal(arg(1)?),
                    arg(2)?,
                    arg(3)?,
                    None,
                    args.get(4).map_or(&[], Vec::as_slice),
                    resolve_var,
                );
            }
            b"MoveCube" | b"MoveCamera" => {
                self.move_targets(
                    scope,
                    name,
                    decimal(arg(1)?),
                    arg(2)?,
                    arg(3)?,
                    Some(arg(4)?),
                    args.get(5).map_or(&[], Vec::as_slice),
                    resolve_var,
                );
            }
            b"Zoom" => {
                self.zoom_targets(
                    scope,
                    name,
                    decimal(arg(1)?),
                    arg(2)?,
                    arg(3)?,
                    args.get(4).map_or(&[], Vec::as_slice),
                    resolve_var,
                );
            }
            b"Rotate" => {
                self.rotate_targets(
                    scope,
                    name,
                    decimal(arg(1)?),
                    [arg(2)?, arg(3)?, arg(4)?],
                    args.get(5).map_or(&[], Vec::as_slice),
                    resolve_var,
                );
            }
            b"Shake" => {
                self.shake_targets(
                    scope,
                    name,
                    decimal(arg(1)?),
                    decimal(arg(2)?),
                    decimal(arg(3)?),
                    decimal(arg(4)?),
                    decimal(arg(5)?),
                    decimal(arg(6)?),
                    args.get(7).map_or(&[], Vec::as_slice),
                );
            }
            b"BezierMove" => {
                self.bezier_move_targets(
                    scope,
                    name,
                    arg(1)?,
                    arg(2)?,
                    args.get(3).map_or(&[], Vec::as_slice),
                    resolve_var,
                );
            }
            b"SetFov" => {
                self.set_fov(scope, name, arg(1)?);
            }
            b"SetTone" => {
                self.set_tone(scope, name, arg(1)?);
            }
            b"SetShade" => {
                self.set_shade(scope, name, arg(1)?);
            }
            b"SetBlur" => {
                self.set_blur(
                    scope,
                    name,
                    arg(1)?,
                    args.get(2).map(Vec::as_slice),
                    args.get(3).map(Vec::as_slice),
                    args.get(4).map(Vec::as_slice),
                );
            }
            b"SetChip" => {
                self.set_chip(scope, name, arg(1)?, arg(2)?, arg(3)?, arg(4)?);
            }
            b"SetImage" => {
                self.set_image(scope, name, arg(1)?, user_reader)?;
            }
            b"DrawEffect" => {
                self.draw_effect(
                    scope,
                    name,
                    decimal(arg(1)?),
                    arg(2)?,
                    decimal(arg(3)?),
                    decimal(arg(4)?),
                    args.get(5).map_or(&[], Vec::as_slice),
                );
            }
            b"Disable" => {
                self.disable(scope, name);
            }
            b"DrawTransition" => {
                let duration = decimal(arg(1)?);
                let from = decimal(arg(2)?).clamp(0, 1000);
                let to = decimal(arg(3)?).clamp(0, 1000);
                let edge = decimal(arg(4)?).clamp(0, 1000);
                let ease = Ease::parse(arg(5)?);
                let mut ids = self.selected_recursive(scope.manager, name);
                ids.retain(|&id| self.node(id).is_some_and(Node::drawable));
                if ids.is_empty() {
                    return Ok(());
                }
                let source = arg(6)?;
                if source.eq_ignore_ascii_case(b"null") {
                    for id in ids {
                        self.transitions.remove(&id);
                    }
                    return Ok(());
                }
                let action_now = self.action_now;
                if source == b"SCREEN" {
                    // Native `0x440440` clears each target's prior transition before taking its own SCREEN capture.
                    for id in ids {
                        self.transitions.remove(&id);
                        let surface = ImageSurface::capture_screen(&self.layers())?;
                        let first = from * 255 / 1000;
                        let last = to * 255 / 1000;
                        let movement = Tween::timed(action_now, duration, [first], [last], ease);
                        if let Some(time) = movement
                            .or_else(|| (to < 1000).then(|| Tween::finished(action_now, [last])))
                        {
                            self.transitions.insert(
                                id,
                                Transition {
                                    source: TextureSource::Screen,
                                    source_path: None,
                                    image: Rc::new(surface),
                                    time,
                                    edge,
                                    from,
                                    to,
                                },
                            );
                        }
                    }
                    return Ok(());
                }
                // Native DrawTransition callback (0x440440) loads via 0x46F980 only (no named images).
                let Some((image, _)) = self.file_image(source, false, user_reader)? else {
                    return Ok(());
                };
                for id in ids {
                    self.transitions.remove(&id);
                    let first = from * 255 / 1000;
                    let last = to * 255 / 1000;
                    let movement = Tween::timed(action_now, duration, [first], [last], ease);
                    if let Some(time) = movement
                        .or_else(|| (to < 1000).then(|| Tween::finished(action_now, [last])))
                    {
                        self.transitions.insert(
                            id,
                            Transition {
                                source: image.source.clone(),
                                source_path: image.source_path.clone(),
                                image: Rc::clone(&image.surface),
                                time,
                                edge,
                                from,
                                to,
                            },
                        );
                    }
                }
            }
            b"SetNextFocus" => {
                let dest = arg(1)?;
                let direction = arg(2)?.to_ascii_uppercase();
                if let (Some(&source), Some(&dest)) = (
                    self.selected(scope.manager, name).first(),
                    self.selected(scope.manager, dest).first(),
                ) {
                    self.links.insert((source, direction), dest);
                }
            }
            _ => bail!("unsupported scene command {}", display_bytes(command)),
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn move_targets(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        x_tok: &[u8],
        y_tok: &[u8],
        z_tok: Option<&[u8]>,
        ease_tok: &[u8],
        resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
    ) {
        let ease = Ease::parse(ease_tok);
        let now = self.action_now;
        let ids = self.selected_recursive(scope.manager, target);
        let mut dirty_cameras = Vec::new();
        for id in ids {
            let parent_inherits = self
                .node(id)
                .and_then(|n| n.parent)
                .and_then(|pid| self.node(pid))
                .is_some_and(|p| p.inherit_position);
            let Some(node) = self.node_mut(id) else {
                continue;
            };
            let po = if parent_inherits {
                node.parent_origin
            } else {
                [0, 0, 0]
            };
            let from = [node.x, node.y, node.z];
            let Some(tx) = resolve_relative_coord(x_tok, from[0], po[0], resolve_var) else {
                continue;
            };
            let Some(ty) = resolve_relative_coord(y_tok, from[1], po[1], resolve_var) else {
                continue;
            };
            let Some(tz) = (match z_tok {
                Some(zt) => resolve_relative_coord(zt, from[2], po[2], resolve_var),
                None => Some(po[2]),
            }) else {
                continue;
            };
            let to = [tx, ty, tz];
            let tween = Tween::timed(now, duration, from, to, ease);
            node.bezier = None;
            node.movement = tween;
            if let Some(blur) = &mut node.blur {
                blur.last_move = tween;
                blur.last_bezier = None;
            }
            if tween.is_none() {
                [node.x, node.y, node.z] = to;
            }
            node.invalidate_spans();
            if node.kind == Kind::Camera {
                dirty_cameras.push(id);
            }
        }
        for cam in dirty_cameras {
            self.invalidate_subtree_spans(cam);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn zoom_targets(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        sx_tok: &[u8],
        sy_tok: &[u8],
        ease_tok: &[u8],
        resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
    ) {
        let ease = Ease::parse(ease_tok);
        let now = self.action_now;
        let ids = self.selected_recursive(scope.manager, target);
        for id in ids {
            let Some(node) = self.node_mut(id) else {
                continue;
            };
            let from = node.zoom;
            let Some(tx) = resolve_relative_coord(sx_tok, from[0], 0, resolve_var) else {
                continue;
            };
            let Some(ty) = resolve_relative_coord(sy_tok, from[1], 0, resolve_var) else {
                continue;
            };
            let to = [tx, ty];
            let tween = Tween::timed(now, duration, from, to, ease);
            node.scaling = tween;
            if let Some(blur) = &mut node.blur {
                blur.last_zoom = tween;
            }
            if tween.is_none() {
                node.zoom = to;
            }
            node.invalidate_spans();
        }
    }

    /// `Rotate(target, ms, angleX, angleY, angleZ, ease)` (`0x43FC50`).
    pub(crate) fn rotate_targets(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        angles: [&[u8]; 3],
        ease_tok: &[u8],
        resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
    ) {
        let ease = Ease::parse(ease_tok);
        let now = self.action_now;
        let ids = self.selected_recursive(scope.manager, target);
        let mut dirty_cameras = Vec::new();
        for id in ids {
            let Some(node) = self.node_mut(id) else {
                continue;
            };
            let from = node.rot_int;
            let Some(rx) = resolve_relative_coord(angles[0], from[0], 0, resolve_var) else {
                continue;
            };
            let Some(ry) = resolve_relative_coord(angles[1], from[1], 0, resolve_var) else {
                continue;
            };
            let Some(rz) = resolve_relative_coord(angles[2], from[2], 0, resolve_var) else {
                continue;
            };
            let to = [rx, ry, rz];
            let tween = Tween::timed(now, duration, from, to, ease);
            node.rotation_tween = tween;
            if let Some(blur) = &mut node.blur {
                blur.last_rotate = tween;
            }
            if tween.is_none() {
                node.rot_int = to;
                node.rotation = [f64::from(to[0]), f64::from(to[1]), f64::from(to[2])];
            }
            node.invalidate_spans();
            if node.kind == Kind::Camera {
                dirty_cameras.push(id);
            }
        }
        for cam in dirty_cameras {
            self.invalidate_subtree_spans(cam);
        }
    }

    /// `Shake(target, ms, x1, y1, x2, y2, period, ease)` (`0x4373C0` → `0x4401E0`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn shake_targets(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        period: i32,
        ease_tok: &[u8],
    ) {
        let ease = Ease::parse(ease_tok);
        let now = self.action_now;
        let ids = self.selected_recursive(scope.manager, target);
        if !(0..=1000).contains(&period) {
            return;
        }
        for id in ids {
            if let Some(node) = self.node_mut(id) {
                node.shake = ShakeState::new(now, duration, x1, y1, x2, y2, period, ease);
                node.invalidate_spans();
            }
        }
    }

    /// `BezierMove(target, ms, points, ease)` (`0x40C540` → `0x43E740`).
    pub(crate) fn bezier_move_targets(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration_tok: &[u8],
        points: &[u8],
        ease_tok: &[u8],
        resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
    ) {
        let Some(duration) = integer_token(duration_tok) else {
            return;
        };
        let ease = Ease::parse(ease_tok);
        let now = self.action_now;
        let ids = self.selected_recursive(scope.manager, target);
        for id in ids {
            let Some(node) = self.node_mut(id) else {
                continue;
            };
            let origin = [node.x, node.y];
            let Some(segments) = parse_bezier_segments(points, origin, resolve_var) else {
                continue;
            };
            node.movement = None;
            if duration <= 0 {
                if let Some(last) = segments.last() {
                    [node.x, node.y] = last.p3;
                }
                node.bezier = None;
                if let Some(blur) = &mut node.blur {
                    blur.last_bezier = None;
                    blur.last_move = None;
                }
            } else {
                let bezier = BezierMove {
                    start: now,
                    end: now.saturating_add(duration as u64),
                    ease,
                    segments,
                };
                [node.x, node.y] = bezier.segments[0].p0;
                if let Some(blur) = &mut node.blur {
                    blur.last_bezier = Some(bezier.clone());
                    blur.last_move = None;
                }
                node.bezier = Some(bezier);
            }
            node.invalidate_spans();
        }
    }

    /// `CreateCube(name, priority, front, back, right, left, top, bottom)` (`0x4095A0` → `0x4350F0`).
    pub(crate) fn create_cube(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority: i32,
        face_paths: [&[u8]; 6],
        user_reader: Option<UserFileReader<'_>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name)
            || self.has_camera_ancestor(target_manager, &canonical_name)
        {
            return Ok(());
        }
        let mut loaded = Vec::with_capacity(6);
        for path in face_paths {
            let Some((img, _)) = self.file_image(path, false, user_reader)? else {
                return Ok(());
            };
            if img.surface.width <= 0 || img.surface.width != img.surface.height {
                return Ok(());
            }
            if let Some(first) = loaded.first() {
                let first: &super::LoadedImage = first;
                if img.surface.width != first.surface.width {
                    return Ok(());
                }
            }
            loaded.push(img);
        }
        let faces: [super::LoadedImage; 6] = loaded.try_into().ok().expect("6 cube faces");
        self.insert_object(
            target_manager,
            &canonical_name,
            Kind::Cube,
            priority,
            0,
            0,
            audio,
            |node| Object::Cube(Box::new(Cube::new(node, faces))),
        );
        Ok(())
    }

    /// `SetFov(target, fov)` (`0x40E8E0` → `0x443400`).
    pub(crate) fn set_fov(&mut self, scope: SceneScope<'_>, target: &[u8], fov_tok: &[u8]) {
        let Some(fov) = integer_token(fov_tok) else {
            return;
        };
        if fov < 0 {
            return;
        }
        for id in self.selected_recursive(scope.manager, target) {
            if let Some(Object::Cube(cube)) = self.objects.get_mut(&id) {
                cube.fov_deg = fov as u32;
            }
        }
    }

    /// `CreateCamera(name, x, y, z)` (`0x409E60` → `0x4364C0`).
    pub(crate) fn create_camera(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
        z_tok: &[u8],
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let Some(z) = integer_token(z_tok) else {
            return Ok(());
        };
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }
        let parent = self.parent_placement(target_manager, &canonical_name);
        if let Some((x, y)) = sprite_position(x_tok, y_tok, 0, 0, parent, false)? {
            let id = self.insert_object(
                target_manager,
                &canonical_name,
                Kind::Camera,
                -1,
                x,
                y,
                audio,
                |mut node| {
                    node.z = z;
                    node.inherit_position = false;
                    Object::Camera(Camera::new(node))
                },
            );
            self.invalidate_subtree_spans(id);
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
        }
        Ok(())
    }

    /// `CreateEffect(name, priority, x, y, w, h, kind)` (`0x4081E0` → `0x434EE0`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_effect(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority_tok: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
        w_tok: &[u8],
        h_tok: &[u8],
        kind: &[u8],
        resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let (Some(w), Some(h)) = (integer_token(w_tok), integer_token(h_tok)) else {
            return Ok(());
        };
        if w <= 0 || w != h || !kind.eq_ignore_ascii_case(b"Lens") {
            return Ok(());
        }
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }
        let parent = self.parent_placement(target_manager, &canonical_name);
        if let Some((x, y)) = sprite_position(x_tok, y_tok, w, h, parent, true)? {
            let curvature =
                resolve_var(b"$SYSTEM_effect_lens_curvature").map_or(1.0, |v| v / 1000.0);
            let distance = resolve_var(b"$SYSTEM_effect_lens_distance").unwrap_or(1.0);
            self.insert_object(
                target_manager,
                &canonical_name,
                Kind::Effect,
                decimal(priority_tok),
                x,
                y,
                audio,
                |node| {
                    Object::Effect(Box::new(LensEffect::new(
                        node, w as u32, curvature, distance,
                    )))
                },
            );
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
        }
        Ok(())
    }

    /// `DrawEffect(target, ms, effect, from, to, ease)` (`0x40D7E0` → `0x437BD0`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_effect(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        effect: &[u8],
        from: i32,
        to: i32,
        ease_tok: &[u8],
    ) {
        let ease = Ease::parse(ease_tok);
        let now = self.action_now;
        let ids = self.selected_recursive(scope.manager, target);
        if effect.eq_ignore_ascii_case(b"null") {
            for id in ids {
                if let Some(node) = self.node_mut(id) {
                    node.draw_effect = None;
                    node.invalidate_spans();
                }
            }
            return;
        }
        let wave = WaveKind::parse(effect);
        let split = SplitKind::parse(effect);
        if wave.is_none() && split.is_none() {
            return;
        }
        for id in ids {
            let Some(obj) = self.objects.get(&id) else {
                continue;
            };
            if !matches!(
                obj,
                Object::Texture(_) | Object::Movie(_) | Object::Text(_) | Object::Rectangle(_)
            ) {
                continue;
            }
            let Some((w, h)) = Self::object_dimensions(obj) else {
                continue;
            };
            let start_y = obj.node().y;
            let state = if let Some(wk) = wave {
                WaveState::new(now, duration, wk, from, to, ease, w).map(DrawEffectState::Wave)
            } else if let Some(sk) = split {
                SplitState::new(now, duration, sk, from, to, ease, w, h, start_y)
                    .map(DrawEffectState::Split)
            } else {
                None
            };
            if let Some(effect_state) = state {
                if let Some(node) = self.node_mut(id) {
                    node.draw_effect = Some(effect_state);
                    node.invalidate_spans();
                }
            }
        }
    }

    /// `SetTone(target, mode)` (`0x438BC0` → `0x4426F0`).
    pub(crate) fn set_tone(&mut self, scope: SceneScope<'_>, target: &[u8], mode: &[u8]) {
        let Some(tone) = ToneKind::parse(mode) else {
            return;
        };
        for id in self.selected_recursive(scope.manager, target) {
            match self.objects.get_mut(&id) {
                Some(Object::Texture(tex)) => tex.filter.set_tone(&mut tex.surface, tone),
                Some(Object::Image { image, .. }) | Some(Object::Mask { image, .. }) => {
                    image.filter.set_tone(&mut image.surface, tone);
                }
                Some(Object::Text(text)) => text.set_tone(tone),
                Some(Object::Movie(movie)) => movie.set_tone(tone),
                Some(Object::Rectangle(rect)) => match tone {
                    None => {
                        if let Some(orig) = rect.original_argb.take() {
                            rect.surface.argb = orig;
                        }
                        rect.tone = None;
                    }
                    Some(kind) => {
                        rect.original_argb.get_or_insert(rect.surface.argb);
                        rect.surface.argb = apply_tone_argb(rect.surface.argb, kind);
                        rect.tone = Some(kind);
                    }
                },
                _ => {}
            }
        }
    }

    /// `SetShade(target, mode)` (`0x438A80` → `0x442620`).
    pub(crate) fn set_shade(&mut self, scope: SceneScope<'_>, target: &[u8], mode: &[u8]) {
        let Some(shade) = ShadeLevel::parse(mode) else {
            return;
        };
        for id in self.selected_recursive(scope.manager, target) {
            match self.objects.get_mut(&id) {
                Some(Object::Texture(tex)) => tex.filter.set_shade(&mut tex.surface, shade),
                Some(Object::Image { image, .. }) | Some(Object::Mask { image, .. }) => {
                    image.filter.set_shade(&mut image.surface, shade);
                }
                Some(Object::Text(text)) => text.set_shade(shade),
                Some(Object::Movie(movie)) => movie.set_shade(shade),
                _ => {}
            }
        }
    }

    /// `SetBlur(target, enabled, samples, level, delay_ms)` (`0x40E6C0` → `0x44E840`).
    pub(crate) fn set_blur(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        enabled_tok: &[u8],
        samples_tok: Option<&[u8]>,
        level_tok: Option<&[u8]>,
        delay_tok: Option<&[u8]>,
    ) {
        let enabled = enabled_tok.eq_ignore_ascii_case(b"true");
        let blur = if enabled {
            let (Some(s), Some(l), Some(d)) = (samples_tok, level_tok, delay_tok) else {
                return;
            };
            BlurState::new(decimal(s), decimal(l), decimal(d))
        } else {
            None
        };
        if enabled && blur.is_none() {
            return;
        }
        for id in self.selected_recursive(scope.manager, target) {
            if let Some(node) = self.node_mut(id) {
                if node.drawable() {
                    node.blur = blur.clone();
                    node.invalidate_spans();
                }
            }
        }
    }

    /// `SetChip(target, x, y, w, h)` (`0x40E0F0` → `0x4409D0`).
    pub(crate) fn set_chip(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
        w_tok: &[u8],
        h_tok: &[u8],
    ) {
        let (Some(x), Some(y), Some(w), Some(h)) = (
            integer_token(x_tok),
            integer_token(y_tok),
            integer_token(w_tok),
            integer_token(h_tok),
        ) else {
            return;
        };
        if x < 0 || y < 0 || w <= 0 || h <= 0 {
            return;
        }
        for id in self.selected_recursive(scope.manager, target) {
            let Some(obj) = self.objects.get_mut(&id) else {
                continue;
            };
            let Some((sw, sh)) = Self::raw_surface_dimensions(obj) else {
                continue;
            };
            if i64::from(x) + i64::from(w) > i64::from(sw)
                || i64::from(y) + i64::from(h) > i64::from(sh)
            {
                continue;
            }
            let node = obj.node_mut();
            node.chip = Some(Rect {
                x,
                y,
                width: w as u32,
                height: h as u32,
            });
            // Native `0x440A66..0x440B65`: resets pivot to center `(w >> 1, h >> 1)` with symmetric chip corners.
            node.pivot = None;
            node.corners_mode = crate::render::QuadCornersMode::Chip;
            node.invalidate_spans();
        }
    }

    /// `Disable(target)` (`0x40ECB0` → `0x443080`).
    pub(crate) fn disable(&mut self, scope: SceneScope<'_>, target: &[u8]) {
        for id in self.selected_recursive(scope.manager, target) {
            if matches!(self.objects.get(&id), Some(Object::Text(_))) {
                if let Some(Object::Text(text)) = self.objects.get_mut(&id) {
                    text.node.erased = true;
                }
                if self.text_icon.is_some_and(|ic| ic.owner == id) {
                    self.text_icon = None;
                }
            } else if !self.has_mask_ancestor(id) {
                if let Some(node) = self.node_mut(id) {
                    if node.drawable() {
                        node.opacity = 0;
                        node.fade = None;
                    }
                }
            }
        }
    }
}
