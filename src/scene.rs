mod color;
mod fade;
mod font;
mod hierarchy;
mod input;
mod layers;
mod movie;
mod node;
mod position;
mod sound;
mod texture;
pub(crate) mod time;

use crate::sound::{AudioBackend, Category, NullAudio, Playback, SoundId, SoundSource};
use crate::vfs::{display_bytes, Vfs};
use anyhow::{ensure, Context, Result};
pub use color::{ColorArgs, ColorRect, SolidSurface};
pub use fade::FadeArgs;
pub use font::{Font, FontArgs, FontGlyph};
use hierarchy::Transition;
pub use input::ProcessEvent;
pub use movie::Movie;
pub(crate) use node::Kind;
use node::{join, parent, path_matches, segment_matches};
pub use node::{Node, ObjectId};
use position::sprite_position;
pub use sound::{Sound, Sounds};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use texture::LoadedImage;
pub use texture::{Texture, TextureArgs, TextureSource};
pub use time::ActionMask;
use time::{Ease, Tween};

/// Explicit guest resolution scope (chapter manager + optional scene/process prefix).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SceneScope<'a> {
    pub manager: u64,
    pub prefix: Option<&'a [u8]>,
}

impl SceneScope<'static> {
    pub const ROOT: Self = Self {
        manager: 0,
        prefix: None,
    };
}

impl<'a> SceneScope<'a> {
    pub const fn new(manager: u64, prefix: Option<&'a [u8]>) -> Self {
        Self { manager, prefix }
    }
}

fn qualify<'b>(scope: SceneScope<'_>, target: &'b [u8]) -> Cow<'b, [u8]> {
    match scope.prefix {
        Some(prefix) if !target.is_empty() && !target.starts_with(b"@") => {
            Cow::Owned(join(prefix, target))
        }
        _ => Cow::Borrowed(target),
    }
}

pub(crate) fn matches_target(name: &[u8], alias: Option<&[u8]>, target: &[u8]) -> bool {
    match target.strip_prefix(b"@") {
        Some(wanted) => {
            !wanted.contains(&b'/') && segment_matches(alias.unwrap_or_default(), wanted)
        }
        None => path_matches(name, target),
    }
}

#[derive(Default)]
struct ManagerIndex {
    by_path: HashMap<Vec<u8>, ObjectId>,
    roots: Vec<ObjectId>,
}

enum Object {
    Rectangle(ColorRect),
    Texture(Texture),
    Movie(Box<Movie>),
    Sound(Sound),
    Font(Font),
    Image {
        node: Node,
        image: LoadedImage,
    },
    Mask {
        node: Node,
        image: LoadedImage,
        inherit_position: bool,
    },
    Choice {
        node: Node,
        state: &'static [u8],
    },
    Group(Node),
    Process {
        node: Node,
        function: Vec<u8>,
    },
}

impl Object {
    fn node(&self) -> &Node {
        match self {
            Self::Rectangle(r) => &r.node,
            Self::Texture(t) => &t.node,
            Self::Movie(m) => &m.node,
            Self::Sound(s) => &s.node,
            Self::Font(f) => &f.node,
            Self::Image { node, .. }
            | Self::Mask { node, .. }
            | Self::Choice { node, .. }
            | Self::Group(node)
            | Self::Process { node, .. } => node,
        }
    }

    fn node_mut(&mut self) -> &mut Node {
        match self {
            Self::Rectangle(r) => &mut r.node,
            Self::Texture(t) => &mut t.node,
            Self::Movie(m) => &mut m.node,
            Self::Sound(s) => &mut s.node,
            Self::Font(f) => &mut f.node,
            Self::Image { node, .. }
            | Self::Mask { node, .. }
            | Self::Choice { node, .. }
            | Self::Group(node)
            | Self::Process { node, .. } => node,
        }
    }
}

pub struct Scene {
    vfs: Arc<Vfs>,
    objects: BTreeMap<ObjectId, Object>,
    managers: HashMap<u64, ManagerIndex>,
    last_order: u64,
    last_glyph_handle: u64,
    now: u64,
    focus: Option<ObjectId>,
    events: Vec<ProcessEvent>,
    links: HashMap<(ObjectId, Vec<u8>), ObjectId>,
    transitions: HashMap<ObjectId, Transition>,
}

impl Scene {
    pub fn new(vfs: Arc<Vfs>) -> Self {
        Self {
            vfs,
            objects: BTreeMap::new(),
            managers: HashMap::new(),
            last_order: 0,
            last_glyph_handle: 0,
            now: 0,
            focus: None,
            events: Vec::new(),
            links: HashMap::new(),
            transitions: HashMap::new(),
        }
    }

    pub fn sounds(&self) -> Sounds<'_> {
        Sounds(self)
    }

    pub fn rectangles(&self) -> Vec<&ColorRect> {
        self.objects
            .values()
            .filter_map(|obj| match obj {
                Object::Rectangle(rect) => Some(rect),
                _ => None,
            })
            .collect()
    }

    pub fn rectangle(&self, target: &[u8]) -> Option<&ColorRect> {
        self.objects.values().find_map(|obj| match obj {
            Object::Rectangle(rect) if self.matches(&rect.node, target, None) => Some(rect),
            _ => None,
        })
    }

    pub fn textures(&self) -> Vec<&Texture> {
        self.objects
            .values()
            .filter_map(|obj| match obj {
                Object::Texture(tex) => Some(tex),
                _ => None,
            })
            .collect()
    }

    pub fn texture(&self, target: &[u8]) -> Option<&Texture> {
        self.objects.values().find_map(|obj| match obj {
            Object::Texture(tex) if self.matches(&tex.node, target, None) => Some(tex),
            _ => None,
        })
    }

    pub fn movie(&self, target: &[u8]) -> Option<&Movie> {
        self.objects.values().find_map(|obj| match obj {
            Object::Movie(movie) if self.matches(&movie.node, target, None) => Some(movie.as_ref()),
            _ => None,
        })
    }

    pub fn fonts(&self) -> Vec<&Font> {
        self.objects
            .values()
            .filter_map(|obj| match obj {
                Object::Font(font) => Some(font),
                _ => None,
            })
            .collect()
    }

    pub fn font(&self, target: &[u8]) -> Option<&Font> {
        self.objects.values().find_map(|obj| match obj {
            Object::Font(font) if self.matches(&font.node, target, None) => Some(font),
            _ => None,
        })
    }

    pub fn node(&self, id: ObjectId) -> Option<&Node> {
        self.objects.get(&id).map(Object::node)
    }

    pub fn process_function(&self, id: ObjectId) -> Option<&[u8]> {
        match self.objects.get(&id) {
            Some(Object::Process { function, .. }) => Some(function.as_slice()),
            _ => None,
        }
    }

    pub(crate) fn sound_in(&self, manager: u64, target: &[u8]) -> Option<&Sound> {
        if !target.starts_with(b"@") && !target.contains(&b'*') {
            return match self
                .id_at(manager, target)
                .and_then(|id| self.objects.get(&id))
            {
                Some(Object::Sound(sound)) => Some(sound),
                _ => None,
            };
        }
        self.objects.values().find_map(|obj| match obj {
            Object::Sound(sound) if self.matches(&sound.node, target, Some(manager)) => Some(sound),
            _ => None,
        })
    }

    fn id_at(&self, manager: u64, name: &[u8]) -> Option<ObjectId> {
        self.managers
            .get(&manager)
            .and_then(|index| index.by_path.get(name).copied())
    }

    fn node_at(&self, manager: u64, name: &[u8]) -> Option<&Node> {
        self.id_at(manager, name).and_then(|id| self.node(id))
    }

    fn node_mut(&mut self, id: ObjectId) -> Option<&mut Node> {
        self.objects.get_mut(&id).map(Object::node_mut)
    }

    fn object_dimensions(obj: &Object) -> Option<(i32, i32)> {
        match obj {
            Object::Texture(t) => Some((t.surface.width, t.surface.height)),
            Object::Movie(m) => Some((m.surface().width, m.surface().height)),
            Object::Rectangle(r) => Some((r.surface.width, r.surface.height)),
            Object::Image { image, .. } | Object::Mask { image, .. } => {
                Some((image.surface.width, image.surface.height))
            }
            _ => None,
        }
    }

    fn dimensions(&self, node: &Node) -> (i32, i32) {
        self.objects
            .get(&node.id)
            .and_then(Self::object_dimensions)
            .unwrap_or((0, 0))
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
        // An @alias can stand for a parent path. Walk parent links to resolve descendants.
        if let Some(token) = target.strip_prefix(b"@") {
            if let Some(slash) = token.iter().position(|&b| b == b'/') {
                let alias_pat = &token[..slash];
                let rest_pat = &token[slash + 1..];
                let mut cursor = n.parent;
                while let Some(pid) = cursor {
                    let Some(a) = self.node(pid) else {
                        break;
                    };
                    if segment_matches(a.alias.as_deref().unwrap_or_default(), alias_pat)
                        && n.name
                            .strip_prefix(a.name.as_slice())
                            .and_then(|suffix| suffix.strip_prefix(b"/"))
                            .is_some_and(|suffix| path_matches(suffix, rest_pat))
                    {
                        return true;
                    }
                    cursor = a.parent;
                }
            }
        }
        false
    }

    fn selected(&self, manager: u64, target: &[u8]) -> Vec<ObjectId> {
        if !target.starts_with(b"@") && !target.contains(&b'*') {
            return self.id_at(manager, target).into_iter().collect();
        }
        let mut matches: Vec<_> = self
            .objects
            .values()
            .map(Object::node)
            .filter(|n| self.matches(n, target, Some(manager)))
            .collect();
        matches.sort_unstable_by_key(|n| (n.priority, n.id));
        matches.into_iter().map(|node| node.id).collect()
    }

    fn can_create(&self, manager: u64, name: &[u8]) -> bool {
        !name.is_empty()
            && !self.node_at(manager, name).is_some_and(|n| n.locked)
            && parent(name).is_none_or(|p| self.id_at(manager, p).is_some())
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_object(
        &mut self,
        manager: u64,
        name: &[u8],
        kind: Kind,
        priority: i32,
        x: i32,
        y: i32,
        audio: &mut dyn AudioBackend,
        build: impl FnOnce(Node) -> Object,
    ) -> ObjectId {
        self.remove_at(manager, name, audio);
        let parent_id = parent(name).and_then(|p| self.id_at(manager, p));
        self.last_order += 1;
        let id = ObjectId(self.last_order);
        let mut node = Node::new(name, kind, priority, x, y);
        node.id = id;
        node.manager = manager;
        node.parent = parent_id;
        let object = build(node);
        debug_assert_eq!(object.node().id, id);
        debug_assert_eq!(object.node().kind, kind);
        if let Some(pid) = parent_id {
            self.objects
                .get_mut(&pid)
                .expect("parent node exists")
                .node_mut()
                .children
                .push(id);
        }
        let index = self.managers.entry(manager).or_default();
        if parent_id.is_none() {
            index.roots.push(id);
        }
        let replaced = index.by_path.insert(name.to_vec(), id);
        debug_assert!(replaced.is_none());
        self.objects.insert(id, object);
        id
    }

    fn remove_at(&mut self, manager: u64, name: &[u8], audio: &mut dyn AudioBackend) {
        if let Some(id) = self.id_at(manager, name) {
            self.remove_subtree(id, audio);
        }
    }

    fn remove_subtree(&mut self, root: ObjectId, audio: &mut dyn AudioBackend) {
        let Some((manager, parent_id)) = self.node(root).map(|n| (n.manager, n.parent)) else {
            return;
        };
        if let Some(pid) = parent_id {
            if let Some(parent_obj) = self.objects.get_mut(&pid) {
                parent_obj
                    .node_mut()
                    .children
                    .retain(|&child| child != root);
            }
        } else if let Some(index) = self.managers.get_mut(&manager) {
            index.roots.retain(|&r| r != root);
        }
        let mut removed = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            removed.push(id);
            if let Some(obj) = self.objects.get(&id) {
                stack.extend_from_slice(&obj.node().children);
            }
        }
        removed.sort_unstable();
        self.finalize_removals(&removed, Some(manager), audio);
    }

    pub(crate) fn drop_manager(&mut self, manager: u64, audio: &mut dyn AudioBackend) {
        let Some(index) = self.managers.remove(&manager) else {
            return;
        };
        let mut removed = Vec::with_capacity(index.by_path.len());
        let mut stack = index.roots;
        while let Some(id) = stack.pop() {
            removed.push(id);
            if let Some(obj) = self.objects.get(&id) {
                stack.extend_from_slice(&obj.node().children);
            }
        }
        debug_assert_eq!(removed.len(), index.by_path.len());
        removed.sort_unstable();
        self.finalize_removals(&removed, None, audio);
    }

    fn finalize_removals(
        &mut self,
        removed: &[ObjectId],
        manager_index: Option<u64>,
        audio: &mut dyn AudioBackend,
    ) {
        for &id in removed {
            let Some(obj) = self.objects.remove(&id) else {
                continue;
            };
            if let Some(manager) = manager_index {
                if let Some(index) = self.managers.get_mut(&manager) {
                    index.by_path.remove(&obj.node().name);
                }
            }
            match obj {
                Object::Process { .. } => self.events.push(ProcessEvent::Delete { id }),
                Object::Sound(sound) => audio.remove(sound.sound_id()),
                _ => {}
            }
            self.transitions.remove(&id);
        }
        if let Some(manager) = manager_index {
            if self
                .managers
                .get(&manager)
                .is_some_and(|index| index.by_path.is_empty())
            {
                self.managers.remove(&manager);
            }
        }
        if removed.len() == 1 {
            let gone = removed[0];
            self.links
                .retain(|(from, _), to| *from != gone && *to != gone);
            if self.focus == Some(gone) {
                self.focus = None;
            }
        } else if !removed.is_empty() {
            let gone: HashSet<ObjectId> = removed.iter().copied().collect();
            self.links
                .retain(|(from, _), to| !gone.contains(from) && !gone.contains(to));
            if self.focus.is_some_and(|id| gone.contains(&id)) {
                self.focus = None;
            }
        }
    }

    pub(crate) fn create_sound(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        category: &[u8],
        path: &[u8],
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        if name.is_empty() || path.is_empty() {
            return Ok(());
        }
        exact_target(name)?;
        ensure!(
            !name.starts_with(b"@"),
            "creating a sound by alias is pending"
        );
        let Some(category) = Category::parse(category) else {
            return Ok(());
        };
        let asset = if category == Category::Silent {
            None
        } else {
            // A failed native constructor leaves any previous object in place.
            let Some(asset) = crate::sound::find_asset(&self.vfs, path)? else {
                return Ok(());
            };
            Some(asset)
        };
        if !self.can_create(scope.manager, name) {
            return Ok(());
        }
        let next_id = ObjectId(self.last_order + 1);
        let source = SoundSource { category, asset };
        audio.create(SoundId(next_id.0), &source)?;
        let id = self.insert_object(scope.manager, name, Kind::Sound, 0, 0, 0, audio, |node| {
            Object::Sound(Sound {
                node,
                category: source.category,
                asset: source.asset,
                volume: 1000,
                loop_points_ms: None,
                playback: Playback::Stopped,
                looping: false,
                disused: false,
                volume_action: None,
            })
        });
        debug_assert_eq!(id, next_id);
        Ok(())
    }

    pub(crate) fn create_color(
        &mut self,
        scope: SceneScope<'_>,
        args: &ColorArgs,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let Some(surface) = args.surface()? else {
            return Ok(());
        };
        exact_target(&args.name)?;
        if !self.can_create(scope.manager, &args.name) {
            return Ok(());
        }
        let position = sprite_position(&args.x, &args.y, surface.width, surface.height)?;
        if let Some((x, y)) = position {
            self.insert_object(
                scope.manager,
                &args.name,
                Kind::Rectangle,
                args.priority_value(),
                x,
                y,
                audio,
                |node| Object::Rectangle(ColorRect { node, surface }),
            );
        } else {
            self.remove_at(scope.manager, &args.name, audio);
        }
        Ok(())
    }

    pub(crate) fn set_volume(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        volume: i32,
        ease: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) {
        let ids = self.selected(scope.manager, target);
        let ease = Ease::parse(ease.unwrap_or_default());
        let now = self.now;
        for id in ids {
            if let Some(Object::Sound(sound)) = self.objects.get_mut(&id) {
                if sound.set_volume(now, duration, volume, ease) {
                    audio.set_volume(sound.sound_id(), sound.volume);
                }
            }
        }
    }

    pub(crate) fn set_loop_point(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        start_ms: i32,
        end_ms: i32,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let ids = self.selected(scope.manager, target);
        ensure!(
            !ids.iter()
                .any(|&id| self.node(id).unwrap().kind != Kind::Sound),
            "SetLoopPoint requires a sound target"
        );
        for id in ids {
            if let Some(Object::Sound(sound)) = self.objects.get_mut(&id) {
                sound.loop_points_ms = Some((start_ms, end_ms));
                audio.set_loop_point(sound.sound_id(), start_ms, end_ms);
            }
        }
        Ok(())
    }

    pub(crate) fn set_alias(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        alias: Option<&[u8]>,
    ) -> Result<()> {
        if target.is_empty() {
            return Ok(());
        }
        let alias = alias.context("missing SetAlias argument 2")?;
        for obj in self.objects.values_mut() {
            let node = obj.node_mut();
            if segment_matches(node.alias.as_deref().unwrap_or_default(), alias) {
                node.alias = None;
            }
        }
        let ids = self.selected(scope.manager, target);
        for id in ids {
            if let Some(node) = self.node_mut(id) {
                node.alias = (!alias.is_empty()).then(|| alias.into());
            }
        }
        Ok(())
    }

    pub(crate) fn request(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        verb: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let ids = self.selected(scope.manager, target);
        if ids.is_empty() {
            return Ok(());
        }
        let word = verb
            .context("missing Request argument 2")?
            .split(|b| matches!(b, b' ' | b'\t' | 0))
            .next()
            .unwrap_or_default();
        let now = self.now;
        for id in ids {
            let Some(obj) = self.objects.get_mut(&id) else {
                continue;
            };
            match (word, obj) {
                (b"Lock", obj) => obj.node_mut().locked = true,
                (b"UnLock", obj) => obj.node_mut().locked = false,
                (b"NormalRender", obj) => obj.node_mut().mode = crate::render::BlendMode::Normal,
                (b"AddRender", obj) => obj.node_mut().mode = crate::render::BlendMode::Add,
                (b"SubRender", obj) => obj.node_mut().mode = crate::render::BlendMode::Subtract,
                (b"Erase", obj) if obj.node().drawable() => obj.node_mut().erased = true,
                (b"Enter", obj) if obj.node().drawable() => obj.node_mut().erased = false,
                (b"Start", Object::Process { .. }) => self.events.push(ProcessEvent::Start { id }),
                (b"Stop", Object::Process { .. }) => self.events.push(ProcessEvent::Stop { id }),
                (b"Pause", Object::Process { .. }) => self.events.push(ProcessEvent::Pause { id }),
                (b"Resume", Object::Process { .. }) => {
                    self.events.push(ProcessEvent::Resume { id })
                }
                (b"Play" | b"Stop" | b"Pause" | b"Resume", Object::Movie(movie)) => {
                    movie.request(word, now)?;
                }
                (b"Play" | b"Resume", Object::Sound(sound)) => {
                    sound.playback = Playback::Playing;
                    audio.set_playback(sound.sound_id(), Playback::Playing);
                }
                (b"Stop", Object::Sound(sound)) => {
                    sound.playback = Playback::Stopped;
                    audio.set_playback(sound.sound_id(), Playback::Stopped);
                }
                (b"Pause", Object::Sound(sound)) => {
                    sound.playback = Playback::Paused;
                    audio.set_playback(sound.sound_id(), Playback::Paused);
                }
                (b"Disused", Object::Sound(sound)) => {
                    sound.disused = true;
                }
                (b"Smoothing" | b"UnSmoothing", Object::Texture(_)) => {
                    anyhow::bail!("texture request {} is pending", display_bytes(word))
                }
                (b"CompulsorySuspend" | b"EntrustSuspend", Object::Sound(_)) => {
                    anyhow::bail!("sound request {} is pending", display_bytes(word))
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn advance_to(&mut self, ms: u64) -> Result<()> {
        self.advance_to_with(ms, &mut NullAudio)
    }

    pub fn advance_to_with(&mut self, ms: u64, audio: &mut dyn AudioBackend) -> Result<()> {
        let now = self.now.max(ms);
        if now > self.now {
            self.finish_leaves(audio);
        }
        self.now = now;
        // Each player samples the same committed guest tick, even if another file fails.
        let mut error = None;
        for obj in self.objects.values_mut() {
            let node = obj.node_mut();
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
            match obj {
                Object::Sound(sound) => {
                    if let Some([v]) = Tween::advance(&mut sound.volume_action, now) {
                        if sound.volume != v {
                            sound.volume = v;
                            audio.set_volume(sound.sound_id(), v);
                        }
                    }
                }
                Object::Movie(movie) => {
                    if let Err(cause) = movie.advance_to(now) {
                        error.get_or_insert(cause);
                    }
                }
                _ => {}
            }
        }
        // After a reveal to full opacity the native callback restores the sprite blitter.
        // Other endpoints keep the last mask lookup table until replaced.
        self.transitions
            .retain(|_, t| t.time.left(now) > 0 || t.to < 1000);
        error.map_or(Ok(()), Err)
    }

    pub fn action_left(&self, target: &[u8], command: &[u8]) -> u64 {
        self.action_left_mask(None, target, ActionMask::from_command(command))
    }

    pub fn action_left_mask(&self, manager: Option<u64>, target: &[u8], mask: ActionMask) -> u64 {
        if mask == ActionMask::NONE {
            return 0;
        }
        if let Some(mgr) = manager {
            if !target.starts_with(b"@") && !target.contains(&b'*') {
                return self
                    .id_at(mgr, target)
                    .and_then(|id| self.objects.get(&id))
                    .map_or(0, |obj| self.object_action_left(obj, mask));
            }
        }
        self.objects
            .values()
            .filter(|obj| self.matches(obj.node(), target, manager))
            .map(|obj| self.object_action_left(obj, mask))
            .max()
            .unwrap_or(0)
    }

    fn object_action_left(&self, obj: &Object, mask: ActionMask) -> u64 {
        let node = obj.node();
        let mut left = 0u64;
        if mask.intersects(ActionMask::MOVE) {
            if let Some(t) = node.movement {
                left = left.max(t.left(self.now));
            }
        }
        if mask.intersects(ActionMask::FADE) {
            if let Some(t) = node.fade {
                left = left.max(t.left(self.now));
            }
        }
        if mask.intersects(ActionMask::ZOOM) {
            if let Some(t) = node.scaling {
                left = left.max(t.left(self.now));
            }
        }
        if mask.intersects(ActionMask::TRANSITION) {
            if let Some(t) = self.transitions.get(&node.id) {
                left = left.max(t.time.left(self.now));
            }
        }
        if mask.intersects(ActionMask::MEDIA) {
            if let Object::Sound(sound) = obj {
                if let Some(t) = sound.volume_action {
                    left = left.max(t.left(self.now));
                }
            }
        }
        left
    }

    fn object_action_duration(&self, obj: &Object) -> u64 {
        let node = obj.node();
        let mut duration = 0u64;
        if let Some(t) = node.movement {
            duration = duration.max(t.duration());
        }
        if let Some(t) = node.fade {
            duration = duration.max(t.duration());
        }
        if let Some(t) = node.scaling {
            duration = duration.max(t.duration());
        }
        if let Some(t) = self.transitions.get(&node.id) {
            if t.time.left(self.now) > 0 {
                duration = duration.max(t.time.duration());
            }
        }
        if let Object::Sound(sound) = obj {
            if let Some(t) = sound.volume_action {
                duration = duration.max(t.duration());
            }
        }
        duration
    }

    pub fn remain_time(&self, scope: SceneScope<'_>, target: &[u8]) -> u64 {
        let target = qualify(scope, target);
        self.action_left_mask(Some(scope.manager), &target, ActionMask::ALL)
    }

    pub fn duration_time(&self, scope: SceneScope<'_>, target: &[u8]) -> u64 {
        let target = qualify(scope, target);
        if !target.starts_with(b"@") && !target.contains(&b'*') {
            return self
                .id_at(scope.manager, &target)
                .and_then(|id| self.objects.get(&id))
                .map_or(0, |obj| self.object_action_duration(obj));
        }
        self.objects
            .values()
            .filter(|obj| self.matches(obj.node(), &target, Some(scope.manager)))
            .map(|obj| self.object_action_duration(obj))
            .max()
            .unwrap_or(0)
    }

    pub fn image_dimensions(&self, scope: SceneScope<'_>, target: &[u8]) -> Option<(i32, i32)> {
        let target = qualify(scope, target);
        if !target.starts_with(b"@") && !target.contains(&b'*') {
            return self
                .id_at(scope.manager, &target)
                .and_then(|id| self.objects.get(&id))
                .and_then(Self::object_dimensions);
        }
        self.objects.values().find_map(|obj| {
            self.matches(obj.node(), &target, Some(scope.manager))
                .then(|| Self::object_dimensions(obj))
                .flatten()
        })
    }

    pub fn sound_id(&self, scope: SceneScope<'_>, target: &[u8]) -> Option<SoundId> {
        let target = qualify(scope, target);
        self.sound_in(scope.manager, &target).map(Sound::sound_id)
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
