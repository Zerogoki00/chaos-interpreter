use super::input::STATES;
use super::node::join;
use super::texture::LoadedImage;
use super::{decimal, exact_target, sprite_position, Ease, Kind, Node, Scene, Tween};
use crate::image::ImageSurface;
use crate::vfs::display_bytes;
use anyhow::{bail, Context, Result};
use std::rc::Rc;

pub(super) enum Content<'a> {
    Image(LoadedImage<'a>),
    Mask {
        image: LoadedImage<'a>,
        independent: bool,
    },
    Choice {
        state: &'static [u8],
    },
    Group,
    Process {
        function: Vec<u8>,
    },
}
pub(super) struct Extra<'a> {
    pub node: Node,
    pub content: Content<'a>,
}
pub(super) struct Transition {
    pub image: Rc<ImageSurface>,
    pub time: Tween<1>,
    pub edge: i32,
    pub from: i32,
    pub to: i32,
}

impl<'a> Scene<'a> {
    fn extra(
        &mut self,
        name: &[u8],
        kind: Kind,
        priority: i32,
        pos: (i32, i32),
        content: Content<'a>,
    ) {
        let node = self.register(name, kind, priority, pos.0, pos.1);
        self.extras.push(Extra { node, content });
    }
    pub fn execute_command(&mut self, command: &[u8], args: &[Vec<u8>]) -> Result<()> {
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
                    name,
                    decimal(arg(1)?),
                    [arg(2)?, arg(3)?],
                    looping,
                    packed_alpha,
                    arg(6)?,
                )?;
            }
            b"LoadImage" | b"CreateMask" => {
                let mask = command == b"CreateMask";
                let source = arg(if mask { 4 } else { 1 })?;
                let Some(image) = self.image_source(source)? else {
                    return Ok(());
                };
                exact_target(name)?;
                if !self.can_create(name) {
                    return Ok(());
                }
                if mask {
                    let pos = sprite_position(
                        arg(2)?,
                        arg(3)?,
                        image.surface.width,
                        image.surface.height,
                    )?;
                    let independent = args.get(5).is_some_and(|v| v.eq_ignore_ascii_case(b"true"));
                    if let Some(pos) = pos {
                        self.extra(
                            name,
                            Kind::Mask,
                            decimal(arg(1)?),
                            pos,
                            Content::Mask { image, independent },
                        );
                    } else {
                        self.remove(name);
                    }
                } else {
                    self.extra(name, Kind::Image, 0, (0, 0), Content::Image(image));
                }
            }
            b"CreateName" => {
                exact_target(name)?;
                if self.can_create(name) {
                    self.extra(name, Kind::Group, 0, (0, 0), Content::Group);
                }
            }
            b"CreateChoice" => {
                exact_target(name)?;
                if self.can_create(name) {
                    self.extra(
                        name,
                        Kind::Choice,
                        0,
                        (0, 0),
                        Content::Choice {
                            state: b"MouseUsual",
                        },
                    );
                    for state in STATES {
                        self.extra(&join(name, state), Kind::Group, 0, (0, 0), Content::Group);
                    }
                }
            }
            b"CreateProcess" => {
                exact_target(name)?;
                let function = arg(4)?;
                if !function.is_empty() && self.can_create(name) {
                    self.extra(
                        name,
                        Kind::Process,
                        decimal(arg(1)?),
                        (decimal(arg(2)?), decimal(arg(3)?)),
                        Content::Process {
                            function: function.to_vec(),
                        },
                    );
                    self.events.push((
                        self.manager,
                        super::ProcessEvent::Create {
                            object: name.into(),
                            function: function.into(),
                        },
                    ));
                }
            }
            b"Delete" => {
                for id in self.selected(name) {
                    if let Some(node) = self.node(id).filter(|n| !n.locked) {
                        let (manager, path) = (node.manager, node.name.clone());
                        self.remove_objects(manager, Some(&path));
                    }
                }
            }
            b"SetLoop" => {
                let enabled = arg(1)?.eq_ignore_ascii_case(b"true");
                let names = self.selected(name);
                for s in self
                    .sounds
                    .objects
                    .iter_mut()
                    .filter(|s| names.contains(&s.id))
                {
                    s.looping = enabled;
                }
            }
            b"Move" | b"Zoom" => {
                let duration = decimal(arg(1)?);
                let xy = [arg(2)?, arg(3)?];
                let ease = Ease::parse(args.get(4).map_or(&[], Vec::as_slice));
                let now = self.now;
                for id in self.selected(name) {
                    let node = self.node_mut(id).unwrap();
                    let moving = command == b"Move";
                    let from = if moving { [node.x, node.y] } else { node.zoom };
                    let to = std::array::from_fn(|i| {
                        xy[i]
                            .strip_prefix(b"@")
                            .map_or_else(|| decimal(xy[i]), |v| from[i].wrapping_add(decimal(v)))
                    });
                    let tween = Tween::new(now, duration, from, to, ease);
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
                let mut names = self.selected(name);
                names.retain(|&id| self.node(id).is_some_and(Node::drawable));
                if names.is_empty() {
                    return Ok(());
                }
                let source = arg(6)?;
                if source == b"SCREEN" {
                    // The native callback clears each target's old transition before its own capture.
                    bail!("DrawTransition SCREEN capture per target is pending");
                }
                let Some(image) = self.image_source(source)? else {
                    return Ok(());
                };
                for id in names {
                    self.transitions.remove(&id);
                    let first = from * 255 / 1000;
                    let last = to * 255 / 1000;
                    let movement = Tween::new(self.now, duration, [first], [last], ease);
                    if let Some(time) =
                        movement.or_else(|| (to < 1000).then(|| Tween::finished(self.now, [last])))
                    {
                        self.transitions.insert(
                            id,
                            Transition {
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
                if let (Some(&source), Some(&dest)) =
                    (self.selected(name).first(), self.selected(dest).first())
                {
                    self.links.insert((source, direction), dest);
                }
            }
            _ => bail!("unsupported scene command {}", display_bytes(command)),
        }
        Ok(())
    }
}
