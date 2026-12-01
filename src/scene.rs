mod color;
mod fade;
mod font;
mod hierarchy;
mod input;
mod layers;
mod movie;
mod node;
mod position;
mod texture;
pub(crate) mod time;

use crate::sound::{Playback, Sounds};
use crate::vfs::{display_bytes, Vfs};
use anyhow::{ensure, Context, Result};
pub use color::{ColorArgs, ColorRect, SolidSurface};
pub use fade::FadeArgs;
pub use font::{Font, FontArgs, FontGlyph};
use hierarchy::{Content, Extra, Transition};
pub use input::ProcessEvent;
pub use movie::Movie;
pub(crate) use node::Kind;
pub use node::Node;
use node::{parent, path_matches, segment_matches, within, ObjectId};
use position::sprite_position;
use std::collections::{HashMap, HashSet};
pub use texture::{Texture, TextureArgs, TextureSource};
use time::{Ease, Tween};

pub(crate) fn matches_target(name: &[u8], alias: Option<&[u8]>, target: &[u8]) -> bool {
    match target.strip_prefix(b"@") {
        Some(wanted) => {
            !wanted.contains(&b'/') && segment_matches(alias.unwrap_or_default(), wanted)
        }
        None => path_matches(name, target),
    }
}

pub struct Scene<'a> {
    vfs: &'a Vfs,
    manager: u64,
    pub(crate) sounds: Sounds<'a>,
    rectangles: Vec<ColorRect>,
    textures: Vec<Texture<'a>>,
    movies: Vec<Movie>,
    fonts: Vec<Font>,
    extras: Vec<Extra<'a>>,
    last_order: u64,
    last_glyph_handle: u64,
    now: u64,
    focus: Option<ObjectId>,
    events: Vec<(u64, ProcessEvent)>,
    links: HashMap<(ObjectId, Vec<u8>), ObjectId>,
    transitions: HashMap<ObjectId, Transition>,
}

impl<'a> Scene<'a> {
    pub fn new(vfs: &'a Vfs) -> Self {
        Self {
            vfs,
            manager: 0,
            sounds: Sounds::new(vfs),
            rectangles: Vec::new(),
            textures: Vec::new(),
            movies: Vec::new(),
            fonts: Vec::new(),
            extras: Vec::new(),
            last_order: 0,
            last_glyph_handle: 0,
            now: 0,
            focus: None,
            events: Vec::new(),
            links: HashMap::new(),
            transitions: HashMap::new(),
        }
    }

    pub fn sounds(&self) -> &Sounds<'a> {
        &self.sounds
    }
    pub fn rectangles(&self) -> &[ColorRect] {
        &self.rectangles
    }
    pub fn rectangle(&self, target: &[u8]) -> Option<&ColorRect> {
        self.rectangles
            .iter()
            .find(|n| self.matches(n, target, None))
    }
    pub fn textures(&self) -> &[Texture<'a>] {
        &self.textures
    }
    pub fn texture(&self, target: &[u8]) -> Option<&Texture<'a>> {
        self.textures.iter().find(|n| self.matches(n, target, None))
    }
    pub fn movie(&self, target: &[u8]) -> Option<&Movie> {
        self.movies.iter().find(|n| self.matches(n, target, None))
    }
    pub fn fonts(&self) -> &[Font] {
        &self.fonts
    }
    pub fn font(&self, target: &[u8]) -> Option<&Font> {
        self.fonts.iter().find(|n| self.matches(n, target, None))
    }

    pub(crate) fn use_manager(&mut self, manager: u64) {
        self.manager = manager;
    }

    fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.sounds
            .objects
            .iter()
            .map(|s| &s.node)
            .chain(self.rectangles.iter().map(|r| &r.node))
            .chain(self.textures.iter().map(|t| &t.node))
            .chain(self.movies.iter().map(|m| &m.node))
            .chain(self.fonts.iter().map(|f| &f.node))
            .chain(self.extras.iter().map(|e| &e.node))
    }

    fn nodes_mut(&mut self) -> impl Iterator<Item = &mut Node> + use<'_, 'a> {
        self.sounds
            .objects
            .iter_mut()
            .map(|s| &mut s.node)
            .chain(self.rectangles.iter_mut().map(|r| &mut r.node))
            .chain(self.textures.iter_mut().map(|t| &mut t.node))
            .chain(self.movies.iter_mut().map(|m| &mut m.node))
            .chain(self.fonts.iter_mut().map(|f| &mut f.node))
            .chain(self.extras.iter_mut().map(|e| &mut e.node))
    }

    fn node_at(&self, manager: u64, name: &[u8]) -> Option<&Node> {
        self.nodes()
            .find(|n| n.manager == manager && n.name == name)
    }

    fn node(&self, id: ObjectId) -> Option<&Node> {
        self.nodes().find(|n| n.id == id)
    }
    fn dimensions(&self, node: &Node) -> (i32, i32) {
        match node.kind {
            Kind::Texture => self
                .textures
                .iter()
                .find(|s| s.id == node.id)
                .map_or((0, 0), |s| (s.surface.width, s.surface.height)),
            Kind::Movie => self
                .movies
                .iter()
                .find(|m| m.id == node.id)
                .map_or((0, 0), |m| (m.surface().width, m.surface().height)),
            Kind::Rectangle => self
                .rectangles
                .iter()
                .find(|s| s.id == node.id)
                .map_or((0, 0), |s| (s.surface.width, s.surface.height)),
            Kind::Mask => self
                .extras
                .iter()
                .find(|e| e.node.id == node.id)
                .and_then(|e| match &e.content {
                    Content::Mask { image, .. } => {
                        Some((image.surface.width, image.surface.height))
                    }
                    _ => None,
                })
                .unwrap_or_default(),
            _ => (0, 0),
        }
    }

    fn node_mut(&mut self, id: ObjectId) -> Option<&mut Node> {
        self.nodes_mut().find(|n| n.id == id)
    }

    // Ordinary guest paths start at their manager root. Aliases start in the
    // global display list. Host inspection can see names across all managers.
    fn matches(&self, n: &Node, target: &[u8], manager: Option<u64>) -> bool {
        if !target.starts_with(b"@") && manager.is_some_and(|m| m != n.manager) {
            return false;
        }
        if matches_target(&n.name, n.alias.as_deref(), target) {
            return true;
        }
        // An @alias can stand for a parent path. Resolve the named descendant below it.
        if let Some(token) = target.strip_prefix(b"@") {
            if let Some(slash) = token.iter().position(|&b| b == b'/') {
                return self.nodes().any(|a| {
                    a.manager == n.manager
                        && segment_matches(a.alias.as_deref().unwrap_or_default(), &token[..slash])
                        && n.name
                            .strip_prefix(a.name.as_slice())
                            .and_then(|suffix| suffix.strip_prefix(b"/"))
                            .is_some_and(|suffix| path_matches(suffix, &token[slash + 1..]))
                });
            }
        }
        false
    }

    fn selected(&self, target: &[u8]) -> Vec<ObjectId> {
        let mut matches: Vec<_> = self
            .nodes()
            .filter(|n| self.matches(n, target, Some(self.manager)))
            .collect();
        matches.sort_unstable_by_key(|n| (n.priority, n.id));
        matches.into_iter().map(|node| node.id).collect()
    }

    fn can_create(&self, name: &[u8]) -> bool {
        !name.is_empty()
            && !self.node_at(self.manager, name).is_some_and(|n| n.locked)
            && parent(name).is_none_or(|p| self.node_at(self.manager, p).is_some())
    }

    fn register(&mut self, name: &[u8], kind: Kind, priority: i32, x: i32, y: i32) -> Node {
        self.remove(name);
        self.last_order += 1;
        let mut node = Node::new(name, kind, priority, x, y);
        node.id = ObjectId(self.last_order);
        node.manager = self.manager;
        node
    }

    fn remove(&mut self, name: &[u8]) {
        if self.node_at(self.manager, name).is_some() {
            self.remove_objects(self.manager, Some(name));
        }
    }

    pub(crate) fn drop_manager(&mut self, manager: u64) {
        self.remove_objects(manager, None);
    }

    fn remove_objects(&mut self, manager: u64, root: Option<&[u8]>) {
        let removed: HashSet<_> = self
            .nodes()
            .filter(|n| n.manager == manager && root.is_none_or(|path| within(&n.name, path)))
            .map(|n| n.id)
            .collect();
        for extra in &self.extras {
            if removed.contains(&extra.node.id) && matches!(extra.content, Content::Process { .. })
            {
                self.events.push((
                    extra.node.manager,
                    ProcessEvent::Stop {
                        object: extra.node.name.clone(),
                    },
                ));
            }
        }
        self.sounds.objects.retain(|s| !removed.contains(&s.id));
        self.rectangles.retain(|r| !removed.contains(&r.id));
        self.textures.retain(|t| !removed.contains(&t.id));
        self.movies.retain(|m| !removed.contains(&m.id));
        self.fonts.retain(|f| !removed.contains(&f.id));
        self.extras.retain(|e| !removed.contains(&e.node.id));
        self.transitions.retain(|id, _| !removed.contains(id));
        self.links
            .retain(|(from, _), to| !removed.contains(from) && !removed.contains(to));
        if self.focus.is_some_and(|id| removed.contains(&id)) {
            self.focus = None;
        }
    }

    pub(crate) fn create_sound(&mut self, name: &[u8], category: &[u8], path: &[u8]) -> Result<()> {
        if let Some(mut sound) = self.sounds.load(name, category, path)? {
            if self.can_create(name) {
                sound.node = self.register(name, Kind::Sound, 0, 0, 0);
                self.sounds.objects.push(sound);
            }
        }
        Ok(())
    }

    pub(crate) fn create_color(&mut self, args: &ColorArgs) -> Result<()> {
        let Some(surface) = args.surface()? else {
            return Ok(());
        };
        exact_target(&args.name)?;
        if !self.can_create(&args.name) {
            return Ok(());
        }
        let position = sprite_position(&args.x, &args.y, surface.width, surface.height)?;
        if let Some((x, y)) = position {
            let node = self.register(&args.name, Kind::Rectangle, args.priority_value(), x, y);
            self.rectangles.push(ColorRect { node, surface });
        } else {
            self.remove(&args.name);
        }
        Ok(())
    }

    pub(crate) fn set_volume(
        &mut self,
        target: &[u8],
        duration: i32,
        volume: i32,
        ease: Option<&[u8]>,
    ) {
        let names = self.selected(target);
        let ease = Ease::parse(ease.unwrap_or_default());
        for sound in self
            .sounds
            .objects
            .iter_mut()
            .filter(|s| names.contains(&s.id))
        {
            sound.set_volume(self.now, duration, volume, ease);
        }
    }

    pub(crate) fn set_loop_point(
        &mut self,
        target: &[u8],
        start_ms: i32,
        end_ms: i32,
    ) -> Result<()> {
        let names = self.selected(target);
        ensure!(
            !names
                .iter()
                .any(|&id| self.node(id).unwrap().kind != Kind::Sound),
            "SetLoopPoint requires a sound target"
        );
        for sound in self
            .sounds
            .objects
            .iter_mut()
            .filter(|s| names.contains(&s.id))
        {
            sound.loop_points_ms = Some((start_ms, end_ms));
        }
        Ok(())
    }

    pub(crate) fn set_alias(&mut self, target: &[u8], alias: Option<&[u8]>) -> Result<()> {
        if target.is_empty() {
            return Ok(());
        }
        let alias = alias.context("missing SetAlias argument 2")?;
        for node in self.nodes_mut() {
            if segment_matches(node.alias.as_deref().unwrap_or_default(), alias) {
                node.alias = None;
            }
        }
        let names = self.selected(target);
        for node in self.nodes_mut().filter(|n| names.contains(&n.id)) {
            node.alias = (!alias.is_empty()).then(|| alias.into());
        }
        Ok(())
    }

    pub(crate) fn request(&mut self, target: &[u8], verb: Option<&[u8]>) -> Result<()> {
        let names = self.selected(target);
        if names.is_empty() {
            return Ok(());
        }
        let word = verb
            .context("missing Request argument 2")?
            .split(|b| matches!(b, b' ' | b'\t' | 0))
            .next()
            .unwrap_or_default();
        for id in names {
            let Some(node) = self.node_mut(id) else {
                continue;
            };
            match word {
                b"Lock" => node.locked = true,
                b"UnLock" => node.locked = false,
                b"NormalRender" => node.mode = crate::render::BlendMode::Normal,
                b"AddRender" => node.mode = crate::render::BlendMode::Add,
                b"SubRender" => node.mode = crate::render::BlendMode::Subtract,
                b"Erase" if node.drawable() => node.erased = true,
                b"Enter" if node.drawable() => node.erased = false,
                b"Start" | b"Stop" if node.kind == Kind::Process => {
                    self.process_request(id, word == b"Start")
                }
                b"Pause" | b"Resume" if node.kind == Kind::Process => {
                    let manager = node.manager;
                    let object = node.name.clone();
                    let event = if word == b"Pause" {
                        ProcessEvent::Pause { object }
                    } else {
                        ProcessEvent::Resume { object }
                    };
                    self.events.push((manager, event));
                }
                b"Play" | b"Stop" | b"Pause" | b"Resume" if node.kind == Kind::Movie => {
                    let movie = self.movies.iter_mut().find(|m| m.id == id).unwrap();
                    movie.request(word, self.now)?;
                }
                b"Play" | b"Stop" | b"Pause" | b"Resume" | b"Disused"
                    if node.kind == Kind::Sound =>
                {
                    let sound = self.sounds.objects.iter_mut().find(|s| s.id == id).unwrap();
                    match word {
                        b"Play" | b"Resume" => sound.playback = Playback::Playing,
                        b"Stop" => sound.playback = Playback::Stopped,
                        b"Pause" => sound.playback = Playback::Paused,
                        _ => sound.disused = true,
                    }
                }
                b"Smoothing" | b"UnSmoothing" if node.kind == Kind::Texture => {
                    anyhow::bail!("texture request {} is pending", display_bytes(word))
                }
                b"CompulsorySuspend" | b"EntrustSuspend" if node.kind == Kind::Sound => {
                    anyhow::bail!("sound request {} is pending", display_bytes(word))
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn advance_to(&mut self, ms: u64) -> Result<()> {
        let now = self.now.max(ms);
        if now > self.now {
            self.finish_leaves();
        }
        self.now = now;
        self.sounds.advance_to(now);
        for node in self.nodes_mut() {
            if let Some([v]) = Tween::advance(&mut node.fade, now) {
                node.opacity = v as u8;
            }
            if let Some([x, y]) = Tween::advance(&mut node.movement, now) {
                node.x = x;
                node.y = y;
            }
            if let Some(zoom) = Tween::advance(&mut node.scaling, now) {
                node.zoom = zoom;
            }
        }
        // After a reveal to full opacity the native callback restores the sprite blitter.
        // Other endpoints keep the last mask lookup table until replaced.
        self.transitions
            .retain(|_, t| t.time.left(now) > 0 || t.to < 1000);
        // Each player samples the same committed guest tick, even if another file fails.
        let mut error = None;
        for movie in &mut self.movies {
            if let Err(cause) = movie.advance_to(now) {
                error.get_or_insert(cause);
            }
        }
        error.map_or(Ok(()), Err)
    }

    pub fn action_left(&self, target: &[u8], command: &[u8]) -> u64 {
        self.action_left_in(self.manager, target, command)
    }

    pub(crate) fn action_left_in(&self, manager: u64, target: &[u8], command: &[u8]) -> u64 {
        self.nodes()
            .filter(|n| self.matches(n, target, Some(manager)))
            .map(|n| {
                match command {
                    b"Fade" | b"WaitFade" => n.fade.map(|t| t.left(self.now)),
                    b"Move" | b"WaitMove" => n.movement.map(|t| t.left(self.now)),
                    b"Zoom" | b"WaitZoom" => n.scaling.map(|t| t.left(self.now)),
                    b"DrawTransition" => self.transitions.get(&n.id).map(|t| t.time.left(self.now)),
                    _ => None,
                }
                .unwrap_or(0)
            })
            .max()
            .unwrap_or(0)
    }
}

// Creation takes a literal qualified name. Command selectors are handled separately.
pub(crate) fn exact_target(name: &[u8]) -> Result<()> {
    ensure!(
        !name.starts_with(b"@") && !name.contains(&b'*'),
        "invalid scene creation name {:?}",
        display_bytes(name)
    );
    Ok(())
}

// The native integer-token check accepts signs anywhere. Its caller then uses atol.
pub(crate) fn integer_token(s: &[u8]) -> Option<i32> {
    (!s.is_empty()
        && s.iter()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-')))
    .then(|| decimal(s))
}

pub(crate) fn decimal(mut s: &[u8]) -> i32 {
    // The CRT also treats vertical tab as leading whitespace.
    while let Some((b' ' | b'\t'..=b'\r', rest)) = s.split_first() {
        s = rest;
    }
    let negative = s.starts_with(b"-");
    let digits = s
        .strip_prefix(b"-")
        .or_else(|| s.strip_prefix(b"+"))
        .unwrap_or(s);
    let mut result = 0i32;
    for &c in digits.iter().take_while(|c| c.is_ascii_digit()) {
        let digit = i32::from(c - b'0');
        result = result
            .saturating_mul(10)
            .saturating_add(if negative { -digit } else { digit });
    }
    result
}

#[cfg(test)]
mod tests;
