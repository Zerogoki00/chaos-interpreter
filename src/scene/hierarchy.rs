use super::input::STATES;
use super::node::join;
use super::{
    decimal, exact_target, sprite_position, Ease, Kind, Node, Object, ProcessEvent, Scene,
    SceneScope, TextureSource, Tween,
};
use crate::image::ImageSurface;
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

impl Scene {
    pub(crate) fn load_image(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        source: &[u8],
        audio: &mut dyn AudioBackend,
    ) -> Result<Option<Vec<u8>>> {
        // Native LoadImage (0x40A8C0) loads via 0x4523C0 only, not named images,
        // and records gallery progress via 0x450690.
        let Some((image, gallery)) = self.file_image(source, true)? else {
            return Ok(None);
        };
        exact_target(name)?;
        if !self.can_create(scope.manager, name) {
            return Ok(gallery);
        }
        self.insert_object(scope.manager, name, Kind::Image, 0, 0, 0, audio, |node| {
            Object::Image { node, image }
        });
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
                self.load_image(scope, name, arg(1)?, audio)?;
            }
            b"CreateMask" => {
                let source = arg(4)?;
                let Some(image) = self.mask_image_source(scope, source)? else {
                    return Ok(());
                };
                exact_target(name)?;
                if !self.can_create(scope.manager, name) {
                    return Ok(());
                }
                let pos = sprite_position(
                    arg(2)?,
                    arg(3)?,
                    image.surface.width,
                    image.surface.height,
                )?;
                let inherit_position =
                    args.get(5).is_some_and(|v| v.eq_ignore_ascii_case(b"true"));
                if let Some((x, y)) = pos {
                    self.insert_object(
                        scope.manager,
                        name,
                        Kind::Mask,
                        decimal(arg(1)?),
                        x,
                        y,
                        audio,
                        |node| Object::Mask {
                            node,
                            image,
                            inherit_position,
                        },
                    );
                } else {
                    self.remove_at(scope.manager, name, audio);
                }
            }
            b"CreateName" => {
                exact_target(name)?;
                if self.can_create(scope.manager, name) {
                    self.insert_object(
                        scope.manager,
                        name,
                        Kind::Group,
                        0,
                        0,
                        0,
                        audio,
                        Object::Group,
                    );
                }
            }
            b"CreateChoice" => {
                exact_target(name)?;
                if self.can_create(scope.manager, name) {
                    self.insert_object(scope.manager, name, Kind::Choice, 0, 0, 0, audio, |node| {
                        Object::Choice {
                            node,
                            state: b"MouseUsual",
                        }
                    });
                    for state in STATES {
                        self.insert_object(
                            scope.manager,
                            &join(name, state),
                            Kind::Group,
                            0,
                            0,
                            0,
                            audio,
                            Object::Group,
                        );
                    }
                }
            }
            b"CreateProcess" => {
                exact_target(name)?;
                let function = arg(4)?;
                if !function.is_empty() && self.can_create(scope.manager, name) {
                    let id = self.insert_object(
                        scope.manager,
                        name,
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
                        manager: scope.manager,
                        object: name.into(),
                        function: function.into(),
                    });
                }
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
            b"Move" | b"Zoom" => {
                let duration = decimal(arg(1)?);
                let xy = [arg(2)?, arg(3)?];
                let ease = Ease::parse(args.get(4).map_or(&[], Vec::as_slice));
                let now = self.now;
                for id in self.selected(scope.manager, name) {
                    let node = self.node_mut(id).unwrap();
                    let moving = command == b"Move";
                    let from = if moving { [node.x, node.y] } else { node.zoom };
                    let to = std::array::from_fn(|i| {
                        xy[i]
                            .strip_prefix(b"@")
                            .map_or_else(|| decimal(xy[i]), |v| from[i].wrapping_add(decimal(v)))
                    });
                    let tween = Tween::timed(now, duration, from, to, ease);
                    if moving {
                        node.movement = tween;
                        if tween.is_none() {
                            [node.x, node.y] = to;
                        }
                    } else {
                        node.scaling = tween;
                        if tween.is_none() {
                            node.zoom = to;
                        }
                    }
                }
            }
            b"DrawTransition" => {
                let duration = decimal(arg(1)?);
                let from = decimal(arg(2)?).clamp(0, 1000);
                let to = decimal(arg(3)?).clamp(0, 1000);
                let edge = decimal(arg(4)?).clamp(0, 1000);
                let ease = Ease::parse(arg(5)?);
                let mut ids = self.selected(scope.manager, name);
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
                if source == b"SCREEN" {
                    // The native callback clears each target's old transition before its own capture.
                    bail!("DrawTransition SCREEN capture per target is pending");
                }
                // Native DrawTransition callback (0x440440) loads via 0x46F980 only (no named images).
                let Some((image, _)) = self.file_image(source, false)? else {
                    return Ok(());
                };
                for id in ids {
                    self.transitions.remove(&id);
                    let first = from * 255 / 1000;
                    let last = to * 255 / 1000;
                    let movement = Tween::timed(self.now, duration, [first], [last], ease);
                    if let Some(time) =
                        movement.or_else(|| (to < 1000).then(|| Tween::finished(self.now, [last])))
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
}
