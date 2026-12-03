mod advance;
mod audio_sync;
mod color;
mod controls;
mod cube;
mod effects;
mod fade;
mod font;
mod hierarchy;
mod input;
mod layers;
mod movie;
mod node;
mod position;
mod sound;
pub(crate) mod text;
mod texture;
pub(crate) mod time;
mod tree;
mod ui;

use crate::config::SystemConfig;
use crate::font::{FontCacheStats, FontEngine, FontStyle};
use crate::image::ImageSurface;
use crate::sound::{AudioBackend, NullAudio, SoundId};
use crate::vfs::{display_bytes, Vfs};
use anyhow::{ensure, Result};
pub use color::{ColorArgs, ColorRect, SolidSurface};
pub use cube::{Camera, Cube};
pub(crate) use effects::{
    BezierMove, BlurState, DrawEffectState, FilterOp, ShakeState, SplitState, SurfaceFilter,
    WaveState,
};
pub use effects::{
    BezierSegment, LensEffect, ShadeLevel, SplitKind, SplitShard, ToneKind, WaveKind,
};
pub use fade::FadeArgs;
pub use font::{Font, FontArgs, FontGlyph};
pub(crate) use hierarchy::Transition;
pub(crate) use input::STATES as CHOICE_STATES;
pub use input::{FocusTarget, InteractiveKind, ProcessEvent};
pub(crate) use movie::MovieClock;
pub use movie::{ForegroundMovie, Movie};
pub(crate) use node::Kind;
use node::{join, parent, path_matches, segment_matches};
pub use node::{Node, ObjectId};
use position::sprite_position;
pub use sound::{Sound, Sounds};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
pub use text::{
    ActiveTextIcon, Text, TextEvent, TextSource, TextTickParams, TextVoice, ICON_FOLLOW_GLYPH,
};
pub(crate) use texture::LoadedImage;
pub use texture::{Texture, TextureArgs, TextureSource};
pub use time::ActionMask;
pub(crate) use time::{Ease, Tween};
pub(crate) use ui::bresenham_points;
pub use ui::{
    BacklogLayout, BacklogView, BacklogVoiceButton, Scrollbar, ScrollbarOrientation, ScrollbarStep,
    UiInteraction,
};

/// Callback reading a user-writable save-store file (e.g. `#SYSTEM_save_path/0001/thum.npf`).
pub type UserFileReader<'a> = &'a dyn Fn(&[u8]) -> Result<Option<Vec<u8>>>;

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
pub(crate) struct ManagerIndex {
    pub(crate) by_path: HashMap<Vec<u8>, ObjectId>,
    pub(crate) roots: Vec<ObjectId>,
}

/// Positioned dialogue/layout window created by `CreateWindow`.
#[derive(Debug)]
pub struct Window {
    pub(crate) node: Node,
    pub width: i32,
    pub height: i32,
    pub inherit_transform: bool,
}

impl std::ops::Deref for Window {
    type Target = Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}

/// Parsed absolute or `@delta` integer operand for audio/transform setters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelativeInt {
    Absolute(i32),
    Relative(i32),
}

/// Aggregate wait status for `WaitAction` / `WaitPlay` and typed action waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActionWaitState {
    Idle,
    Active { next_ms: Option<u64> },
}

pub(crate) enum Object {
    Rectangle(ColorRect),
    Texture(Texture),
    Movie(Box<Movie>),
    Sound(Sound),
    Font(Font),
    Text(Box<Text>),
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
    Window(Window),
    Group(Node),
    Process {
        node: Node,
        function: Vec<u8>,
        active: bool,
    },
    Cube(Box<Cube>),
    Camera(Camera),
    Effect(Box<LensEffect>),
    Scrollbar(Box<Scrollbar>),
    Backlog(Box<BacklogView>),
}

impl Object {
    pub(crate) fn node(&self) -> &Node {
        match self {
            Self::Rectangle(r) => &r.node,
            Self::Texture(t) => &t.node,
            Self::Movie(m) => &m.node,
            Self::Sound(s) => &s.node,
            Self::Font(f) => &f.node,
            Self::Text(t) => &t.node,
            Self::Window(w) => &w.node,
            Self::Cube(c) => &c.node,
            Self::Camera(c) => &c.node,
            Self::Effect(e) => &e.node,
            Self::Scrollbar(s) => &s.node,
            Self::Backlog(b) => &b.node,
            Self::Image { node, .. }
            | Self::Mask { node, .. }
            | Self::Choice { node, .. }
            | Self::Group(node)
            | Self::Process { node, .. } => node,
        }
    }

    pub(crate) fn node_mut(&mut self) -> &mut Node {
        match self {
            Self::Rectangle(r) => &mut r.node,
            Self::Texture(t) => &mut t.node,
            Self::Movie(m) => &mut m.node,
            Self::Sound(s) => &mut s.node,
            Self::Font(f) => &mut f.node,
            Self::Text(t) => &mut t.node,
            Self::Window(w) => &mut w.node,
            Self::Cube(c) => &mut c.node,
            Self::Camera(c) => &mut c.node,
            Self::Effect(e) => &mut e.node,
            Self::Scrollbar(s) => &mut s.node,
            Self::Backlog(b) => &mut b.node,
            Self::Image { node, .. }
            | Self::Mask { node, .. }
            | Self::Choice { node, .. }
            | Self::Group(node)
            | Self::Process { node, .. } => node,
        }
    }
}

pub struct Scene {
    pub(crate) vfs: Arc<Vfs>,
    pub(crate) config: SystemConfig,
    pub(crate) font_engine: Rc<RefCell<FontEngine>>,
    pub(crate) active_font: FontStyle,
    pub(crate) line_icon_frames: Vec<ImageSurface>,
    pub(crate) page_icon_frames: Vec<ImageSurface>,
    pub(crate) voice_icon_frames: Vec<ImageSurface>,
    pub(crate) text_icon: Option<ActiveTextIcon>,
    pub(crate) text_erase: bool,
    pub(crate) foreground_movie: Option<ForegroundMovie>,
    pub(crate) video_capture: Option<Rc<ImageSurface>>,
    pub(crate) objects: BTreeMap<ObjectId, Object>,
    pub(crate) managers: HashMap<u64, ManagerIndex>,
    pub(crate) last_order: u64,
    pub(crate) last_glyph_handle: u64,
    /// Real-time logical clock for this scene context (frozen for gameplay while overlay runs).
    pub(crate) now: u64,
    /// `play_speed`-scaled action clock for tweens, transitions, effects, blur, and audio fades.
    pub(crate) action_now: u64,
    /// Fractional sub-millisecond remainder for `action_now`.
    pub(crate) action_frac: f64,
    pub(crate) focus: Option<ObjectId>,
    pub(crate) dragging_scrollbar: Option<ObjectId>,
    pub(crate) events: Vec<ProcessEvent>,
    pub(crate) links: HashMap<(ObjectId, Vec<u8>), ObjectId>,
    pub(crate) transitions: HashMap<ObjectId, Transition>,
}

impl Scene {
    pub fn new(vfs: Arc<Vfs>) -> Self {
        let config = SystemConfig::load(&vfs).unwrap_or_default();
        Self::with_config(vfs, config)
    }

    pub fn with_config(vfs: Arc<Vfs>, config: SystemConfig) -> Self {
        let font_engine = Rc::new(RefCell::new(FontEngine::new(Arc::clone(&vfs))));
        Self::with_config_and_fonts(vfs, config, font_engine)
    }

    pub(crate) fn with_config_and_fonts(
        vfs: Arc<Vfs>,
        config: SystemConfig,
        font_engine: Rc<RefCell<FontEngine>>,
    ) -> Self {
        let active_font = FontStyle::from_config(&config);
        let line_icon_frames = text::load_icon_frames(&vfs, config.icon_line.as_ref());
        let page_icon_frames = text::load_icon_frames(&vfs, config.icon_page.as_ref());
        let voice_icon_frames = text::load_icon_frames(&vfs, config.icon_voice.as_ref());
        Self {
            vfs,
            config,
            font_engine,
            active_font,
            line_icon_frames,
            page_icon_frames,
            voice_icon_frames,
            text_icon: None,
            text_erase: false,
            foreground_movie: None,
            video_capture: None,
            objects: BTreeMap::new(),
            managers: HashMap::new(),
            last_order: 0,
            last_glyph_handle: 0,
            now: 0,
            action_now: 0,
            action_frac: 0.0,
            focus: None,
            dragging_scrollbar: None,
            events: Vec::new(),
            links: HashMap::new(),
            transitions: HashMap::new(),
        }
    }

    /// Capture the current composited frame into the pre-menu `VIDEO` buffer (`0x4523C0`).
    pub fn capture_video(&mut self) -> Result<()> {
        let surface = ImageSurface::capture_screen(&self.layers())?;
        self.video_capture = Some(Rc::new(surface));
        Ok(())
    }

    pub fn set_video_capture(&mut self, surface: Option<ImageSurface>) {
        self.video_capture = surface.map(Rc::new);
    }

    pub(crate) fn set_video_capture_rc(&mut self, surface: Option<Rc<ImageSurface>>) {
        self.video_capture = surface;
    }

    pub(crate) fn video_capture_rc(&self) -> Option<Rc<ImageSurface>> {
        self.video_capture.as_ref().map(Rc::clone)
    }

    pub fn has_video_capture(&self) -> bool {
        self.video_capture.is_some()
    }

    pub fn foreground_movie(&self) -> Option<&ForegroundMovie> {
        self.foreground_movie.as_ref()
    }

    pub fn text_icon(&self) -> Option<ActiveTextIcon> {
        self.text_icon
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

    pub fn windows(&self) -> Vec<&Window> {
        self.objects
            .values()
            .filter_map(|obj| match obj {
                Object::Window(window) => Some(window),
                _ => None,
            })
            .collect()
    }

    pub fn window(&self, target: &[u8]) -> Option<&Window> {
        self.objects.values().find_map(|obj| match obj {
            Object::Window(window) if self.matches(&window.node, target, None) => Some(window),
            _ => None,
        })
    }

    pub fn cubes(&self) -> Vec<&Cube> {
        self.objects
            .values()
            .filter_map(|obj| match obj {
                Object::Cube(cube) => Some(cube.as_ref()),
                _ => None,
            })
            .collect()
    }

    pub fn cube(&self, target: &[u8]) -> Option<&Cube> {
        self.objects.values().find_map(|obj| match obj {
            Object::Cube(cube) if self.matches(&cube.node, target, None) => Some(cube.as_ref()),
            _ => None,
        })
    }

    pub fn cameras(&self) -> Vec<&Camera> {
        self.objects
            .values()
            .filter_map(|obj| match obj {
                Object::Camera(camera) => Some(camera),
                _ => None,
            })
            .collect()
    }

    pub fn camera(&self, target: &[u8]) -> Option<&Camera> {
        self.objects.values().find_map(|obj| match obj {
            Object::Camera(camera) if self.matches(&camera.node, target, None) => Some(camera),
            _ => None,
        })
    }

    pub fn effects(&self) -> Vec<&LensEffect> {
        self.objects
            .values()
            .filter_map(|obj| match obj {
                Object::Effect(effect) => Some(effect.as_ref()),
                _ => None,
            })
            .collect()
    }

    pub fn effect(&self, target: &[u8]) -> Option<&LensEffect> {
        self.objects.values().find_map(|obj| match obj {
            Object::Effect(effect) if self.matches(&effect.node, target, None) => {
                Some(effect.as_ref())
            }
            _ => None,
        })
    }

    /// Logical destination rectangle after placement, `SetVertex`, and `Zoom`.
    pub fn sprite_rect(&self, target: &[u8]) -> Option<crate::render::Rect> {
        self.objects.values().find_map(|obj| {
            let node = obj.node();
            if !self.matches(node, target, None) {
                return None;
            }
            let (w, h) = Self::object_dimensions(obj)?;
            Some(layers::placement(node, w, h))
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

    pub(crate) fn set_process_active(&mut self, id: ObjectId, is_active: bool) {
        if let Some(Object::Process { active, .. }) = self.objects.get_mut(&id) {
            *active = is_active;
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

    pub(crate) fn id_at(&self, manager: u64, name: &[u8]) -> Option<ObjectId> {
        self.managers
            .get(&manager)
            .and_then(|index| index.by_path.get(name).copied())
    }

    pub(crate) fn node_at(&self, manager: u64, name: &[u8]) -> Option<&Node> {
        self.id_at(manager, name).and_then(|id| self.node(id))
    }

    pub(crate) fn node_mut(&mut self, id: ObjectId) -> Option<&mut Node> {
        self.objects.get_mut(&id).map(Object::node_mut)
    }

    pub(crate) fn raw_surface_dimensions(obj: &Object) -> Option<(i32, i32)> {
        match obj {
            Object::Texture(t) => Some((t.surface.width, t.surface.height)),
            Object::Movie(m) => Some((m.surface().width, m.surface().height)),
            Object::Text(t) => Some((t.surface.width, t.surface.height)),
            Object::Rectangle(r) => Some((r.surface.width, r.surface.height)),
            Object::Image { image, .. } | Object::Mask { image, .. } => {
                Some((image.surface.width, image.surface.height))
            }
            Object::Scrollbar(bar) => Some((bar.surface.width, bar.surface.height)),
            Object::Backlog(bv) => Some((bv.surface.width, bv.surface.height)),
            _ => None,
        }
    }

    pub(crate) fn object_dimensions(obj: &Object) -> Option<(i32, i32)> {
        if let Some(chip) = obj.node().chip {
            return Some((chip.width as i32, chip.height as i32));
        }
        match obj {
            Object::Texture(t) => Some((t.surface.width, t.surface.height)),
            Object::Movie(m) => Some((m.surface().width, m.surface().height)),
            Object::Text(t) => Some((t.surface.width, t.surface.height)),
            Object::Rectangle(r) => Some((r.surface.width, r.surface.height)),
            Object::Image { image, .. } | Object::Mask { image, .. } => {
                Some((image.surface.width, image.surface.height))
            }
            Object::Scrollbar(bar) => Some((bar.surface.width, bar.surface.height)),
            Object::Backlog(bv) => Some((bv.surface.width, bv.surface.height)),
            Object::Window(w) => Some((w.width, w.height)),
            Object::Cube(_) => Some((
                crate::render::FRAME_WIDTH as i32,
                crate::render::FRAME_HEIGHT as i32,
            )),
            Object::Effect(e) => Some((e.width as i32, e.height as i32)),
            _ => None,
        }
    }

    pub(crate) fn dimensions(&self, node: &Node) -> (i32, i32) {
        self.objects
            .get(&node.id)
            .and_then(Self::object_dimensions)
            .unwrap_or((0, 0))
    }

    // Ordinary guest paths start at their manager root. Aliases start in the
    // global display list. Host inspection can see names across all managers.
    pub(crate) fn matches(&self, n: &Node, target: &[u8], manager: Option<u64>) -> bool {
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

    pub(crate) fn selected(&self, manager: u64, target: &[u8]) -> Vec<ObjectId> {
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

    /// Native action selector (`0x43D860`): selects direct matches and recursively walks children
    /// of any matched node whose `inherit_position` (`+972`) is true.
    pub(super) fn selected_recursive(&self, manager: u64, target: &[u8]) -> Vec<ObjectId> {
        let initial = self.selected(manager, target);
        if initial.is_empty() {
            return initial;
        }
        let mut out = Vec::with_capacity(initial.len());
        let mut seen = HashSet::with_capacity(initial.len());
        let mut stack = Vec::new();
        for id in initial {
            if seen.insert(id) {
                out.push(id);
                if let Some(node) = self.node(id) {
                    if node.inherit_position && !node.children.is_empty() {
                        stack.extend(node.children.iter().rev().copied());
                        while let Some(cid) = stack.pop() {
                            if seen.insert(cid) {
                                out.push(cid);
                                if let Some(child) = self.node(cid) {
                                    if child.inherit_position && !child.children.is_empty() {
                                        stack.extend(child.children.iter().rev().copied());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }

    pub(super) fn has_camera_ancestor(&self, manager: u64, name: &[u8]) -> bool {
        let mut cur = parent(name);
        while let Some(p) = cur {
            if let Some(id) = self.id_at(manager, p) {
                if matches!(self.objects.get(&id), Some(Object::Camera(_))) {
                    return true;
                }
            }
            cur = parent(p);
        }
        false
    }

    pub(super) fn has_mask_ancestor(&self, id: ObjectId) -> bool {
        let mut cur = self.node(id).and_then(|n| n.parent);
        while let Some(pid) = cur {
            if matches!(self.objects.get(&pid), Some(Object::Mask { .. })) {
                return true;
            }
            cur = self.node(pid).and_then(|n| n.parent);
        }
        false
    }

    pub fn remain_time(&self, scope: SceneScope<'_>, target: &[u8]) -> u64 {
        self.remain_time_with(scope, target, &NullAudio)
    }

    pub fn remain_time_with(
        &self,
        scope: SceneScope<'_>,
        target: &[u8],
        audio: &dyn AudioBackend,
    ) -> u64 {
        let target = qualify(scope, target);
        if !target.starts_with(b"@") && !target.contains(&b'*') {
            return self
                .id_at(scope.manager, &target)
                .and_then(|id| self.objects.get(&id))
                .map_or(0, |obj| self.object_remain_time(obj, audio));
        }
        self.objects
            .values()
            .filter(|obj| self.matches(obj.node(), &target, Some(scope.manager)))
            .map(|obj| self.object_remain_time(obj, audio))
            .max()
            .unwrap_or(0)
    }

    pub fn duration_time(&self, scope: SceneScope<'_>, target: &[u8]) -> u64 {
        self.duration_time_with(scope, target, &NullAudio)
    }

    pub fn duration_time_with(
        &self,
        scope: SceneScope<'_>,
        target: &[u8],
        audio: &dyn AudioBackend,
    ) -> u64 {
        let target = qualify(scope, target);
        if !target.starts_with(b"@") && !target.contains(&b'*') {
            return self
                .id_at(scope.manager, &target)
                .and_then(|id| self.objects.get(&id))
                .map_or(0, |obj| self.object_duration_time(obj, audio));
        }
        self.objects
            .values()
            .filter(|obj| self.matches(obj.node(), &target, Some(scope.manager)))
            .map(|obj| self.object_duration_time(obj, audio))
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

    /// Snapshot current `FontEngine` glyph/face cache occupancy.
    pub fn font_cache_stats(&self) -> FontCacheStats {
        self.font_engine.borrow().cache_stats()
    }

    /// Diagnostic object/resource counts for this scene context.
    pub fn resource_counts(&self) -> SceneResourceCounts {
        let mut counts = SceneResourceCounts {
            objects: self.objects.len(),
            managers: self.managers.len(),
            transitions: self.transitions.len(),
            links: self.links.len(),
            ..SceneResourceCounts::default()
        };
        for obj in self.objects.values() {
            match obj {
                Object::Texture(_) => counts.textures += 1,
                Object::Movie(_) => counts.movies += 1,
                Object::Sound(_) => counts.sounds += 1,
                Object::Text(_) => counts.texts += 1,
                Object::Cube(_) => counts.cubes += 1,
                Object::Image { .. } => counts.images += 1,
                Object::Mask { .. } => counts.masks += 1,
                _ => {}
            }
        }
        counts
    }
}

/// Diagnostic resource counts for a single [`Scene`] context.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SceneResourceCounts {
    pub objects: usize,
    pub textures: usize,
    pub movies: usize,
    pub sounds: usize,
    pub texts: usize,
    pub cubes: usize,
    pub images: usize,
    pub masks: usize,
    pub managers: usize,
    pub transitions: usize,
    pub links: usize,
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
