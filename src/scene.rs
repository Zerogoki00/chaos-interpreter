mod color;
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

use crate::config::SystemConfig;
use crate::font::{FontEngine, FontStyle};
use crate::image::ImageSurface;
use crate::sound::{find_asset, AudioBackend, Category, NullAudio, Playback, SoundId, SoundSource};
use crate::vfs::{display_bytes, Vfs};
use anyhow::{ensure, Context, Result};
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
pub use input::ProcessEvent;
pub(crate) use input::STATES as CHOICE_STATES;
pub(crate) use movie::MovieClock;
pub use movie::{ForegroundMovie, Movie, FOREGROUND_MOVIE_SOUND_ID};
pub(crate) use node::Kind;
use node::{join, parent, path_matches, segment_matches};
pub use node::{Node, ObjectId};
use position::{sprite_position, ParentPlacement};
pub use sound::{Sound, Sounds};
use std::borrow::Cow;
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
    pub(crate) font_engine: FontEngine,
    pub(crate) active_font: FontStyle,
    pub(crate) line_icon_frames: Vec<ImageSurface>,
    pub(crate) page_icon_frames: Vec<ImageSurface>,
    pub(crate) text_icon: Option<ActiveTextIcon>,
    pub(crate) text_erase: bool,
    pub(crate) foreground_movie: Option<ForegroundMovie>,
    pub(crate) video_capture: Option<Rc<ImageSurface>>,
    pub(crate) objects: BTreeMap<ObjectId, Object>,
    pub(crate) managers: HashMap<u64, ManagerIndex>,
    pub(crate) last_order: u64,
    pub(crate) last_glyph_handle: u64,
    pub(crate) now: u64,
    pub(crate) focus: Option<ObjectId>,
    events: Vec<ProcessEvent>,
    pub(crate) links: HashMap<(ObjectId, Vec<u8>), ObjectId>,
    pub(crate) transitions: HashMap<ObjectId, Transition>,
}

impl Scene {
    pub fn new(vfs: Arc<Vfs>) -> Self {
        let config = SystemConfig::load(&vfs).unwrap_or_default();
        Self::with_config(vfs, config)
    }

    pub fn with_config(vfs: Arc<Vfs>, config: SystemConfig) -> Self {
        let active_font = FontStyle::from_config(&config);
        let line_icon_frames = text::load_icon_frames(&vfs, config.icon_line.as_ref());
        let page_icon_frames = text::load_icon_frames(&vfs, config.icon_page.as_ref());
        let font_engine = FontEngine::new(Arc::clone(&vfs));
        Self {
            vfs,
            config,
            font_engine,
            active_font,
            line_icon_frames,
            page_icon_frames,
            text_icon: None,
            text_erase: false,
            foreground_movie: None,
            video_capture: None,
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

    /// Capture the current composited frame into the pre-menu `VIDEO` buffer (`0x4523C0`).
    pub fn capture_video(&mut self) -> Result<()> {
        let surface = ImageSurface::capture_screen(&self.layers())?;
        self.video_capture = Some(Rc::new(surface));
        Ok(())
    }

    pub fn set_video_capture(&mut self, surface: Option<ImageSurface>) {
        self.video_capture = surface.map(Rc::new);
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

    pub(crate) fn snapshot_audio_positions(&mut self, audio: &dyn AudioBackend) {
        for obj in self.objects.values_mut() {
            match obj {
                Object::Sound(sound) => {
                    let id = sound.sound_id();
                    let (playing, pos) = audio.playback_state(id);
                    if sound.playback == Playback::Playing
                        && (sound.backend_playing || audio.tracks_playback())
                        && !playing
                    {
                        sound.playback = Playback::Stopped;
                        sound.backend_playing = false;
                        sound.restored_position_ms = 0;
                    } else {
                        sound.restored_position_ms = pos;
                    }
                }
                Object::Text(text) if text.voice_audio_active => {
                    let (playing, pos) = audio.playback_state(text.sound_id());
                    text.restored_voice_playing = playing;
                    text.restored_voice_pos_ms = pos;
                }
                _ => {}
            }
        }
    }

    pub(crate) fn clear_all_audio(&self, audio: &mut dyn AudioBackend) {
        for obj in self.objects.values() {
            match obj {
                Object::Sound(sound) => audio.remove(sound.sound_id()),
                Object::Text(text) if text.voice_audio_active => audio.remove(text.sound_id()),
                Object::Movie(movie) if movie.has_audio => audio.remove(movie.sound_id()),
                _ => {}
            }
        }
        if self.foreground_movie.is_some() {
            audio.remove(FOREGROUND_MOVIE_SOUND_ID);
        }
    }

    pub(crate) fn sync_all_audio(&mut self, audio: &mut dyn AudioBackend) -> Result<()> {
        // Phase 1: open/probe all audio tracks before starting playback or mutating scene state so
        // a failure rolls back cleanly without emitting a brief audio blip on real-time backends.
        let mut created = Vec::new();
        for obj in self.objects.values() {
            match obj {
                Object::Sound(sound) => {
                    let id = sound.sound_id();
                    let source = SoundSource {
                        category: sound.category,
                        asset: sound.asset.clone(),
                    };
                    if let Err(err) = audio.create(id, &source) {
                        for prev in created {
                            audio.remove(prev);
                        }
                        return Err(err);
                    }
                    created.push(id);
                }
                Object::Text(text) if text.restored_voice_playing => {
                    if let Some(voice) = &text.active_voice {
                        if let Some(asset) = find_asset(&self.vfs, &voice.src)? {
                            let id = text.sound_id();
                            let source = SoundSource {
                                category: Category::Voice,
                                asset: Some(asset),
                            };
                            if let Err(err) = audio.create(id, &source) {
                                for prev in created {
                                    audio.remove(prev);
                                }
                                return Err(err);
                            }
                            created.push(id);
                        }
                    }
                }
                Object::Movie(movie) => {
                    let id = movie.sound_id();
                    match audio.create_movie_audio(id, movie.path()) {
                        Ok(true) => created.push(id),
                        Ok(false) => {}
                        Err(err) => {
                            for prev in created {
                                audio.remove(prev);
                            }
                            return Err(err);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(fg) = &self.foreground_movie {
            if !fg.is_finished() {
                match audio.create_movie_audio(FOREGROUND_MOVIE_SOUND_ID, fg.path()) {
                    Ok(true) => created.push(FOREGROUND_MOVIE_SOUND_ID),
                    Ok(false) => {}
                    Err(err) => {
                        for prev in created {
                            audio.remove(prev);
                        }
                        return Err(err);
                    }
                }
            }
        }

        // Phase 2 (infallible): sync headless clock and configure parameters/positions/playback.
        audio.sync_clock_ms(self.now);
        let now = self.now;
        for obj in self.objects.values_mut() {
            match obj {
                Object::Sound(sound) => {
                    let id = sound.sound_id();
                    audio.set_volume(id, sound.volume);
                    audio.set_pan(id, sound.pan);
                    audio.set_frequency(id, sound.frequency);
                    audio.set_loop(id, sound.looping);
                    if let Some((start_ms, end_ms)) = sound.loop_points_ms {
                        audio.set_loop_point(id, start_ms, end_ms);
                    }
                    let pos = sound.restored_position_ms;
                    let duration = audio.duration_ms(id);
                    match sound.playback {
                        Playback::Playing => {
                            if !sound.looping && duration > 0 && pos >= duration {
                                sound.playback = Playback::Stopped;
                                audio.set_playback(id, Playback::Stopped);
                            } else {
                                if pos > 0 {
                                    audio.seek_ms(id, pos);
                                }
                                audio.set_playback(id, Playback::Playing);
                            }
                        }
                        Playback::Paused => {
                            if !sound.looping && duration > 0 && pos >= duration {
                                sound.playback = Playback::Stopped;
                                audio.set_playback(id, Playback::Stopped);
                            } else {
                                if pos > 0 {
                                    audio.seek_ms(id, pos);
                                }
                                audio.set_playback(id, Playback::Paused);
                            }
                        }
                        Playback::Stopped => {
                            audio.set_playback(id, Playback::Stopped);
                            if pos > 0 && (duration == 0 || pos < duration) {
                                audio.seek_ms(id, pos);
                            }
                        }
                    }
                    sound.restored_position_ms = 0;
                    sound.backend_playing =
                        sound.playback == Playback::Playing && audio.is_playing(id);
                    if sound.playback == Playback::Playing
                        && audio.tracks_playback()
                        && !sound.backend_playing
                    {
                        sound.playback = Playback::Stopped;
                    }
                }
                Object::Text(text) => {
                    if text.restored_voice_playing && created.contains(&text.sound_id()) {
                        let id = text.sound_id();
                        let pos = text.restored_voice_pos_ms;
                        let dur = audio.duration_ms(id);
                        audio.set_volume(id, 1000);
                        audio.set_loop(id, false);
                        if dur == 0 || pos < dur {
                            if pos > 0 {
                                audio.seek_ms(id, pos);
                            }
                            audio.set_playback(id, Playback::Playing);
                            text.voice_audio_active = true;
                        } else {
                            text.voice_audio_active = false;
                        }
                    } else {
                        text.voice_audio_active = false;
                    }
                    text.restored_voice_playing = false;
                    text.restored_voice_pos_ms = 0;
                }
                Object::Movie(movie) => {
                    let id = movie.sound_id();
                    movie.has_audio = created.contains(&id);
                    if movie.has_audio {
                        audio.set_loop(id, movie.looping);
                        let pos = movie.position_ms(now);
                        if pos > 0 {
                            audio.seek_ms(id, pos);
                        }
                        match movie.clock {
                            MovieClock::Playing { .. } => audio.set_playback(id, Playback::Playing),
                            MovieClock::Paused { .. } => audio.set_playback(id, Playback::Paused),
                            MovieClock::Stopped => audio.set_playback(id, Playback::Stopped),
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(fg) = &mut self.foreground_movie {
            let has_audio = created.contains(&FOREGROUND_MOVIE_SOUND_ID);
            fg.set_has_audio(has_audio);
            if has_audio && !fg.is_finished() {
                let elapsed = fg.elapsed_ms(now);
                audio.set_loop(FOREGROUND_MOVIE_SOUND_ID, false);
                if elapsed > 0 {
                    audio.seek_ms(FOREGROUND_MOVIE_SOUND_ID, elapsed);
                }
                audio.set_playback(FOREGROUND_MOVIE_SOUND_ID, Playback::Playing);
            }
        }
        Ok(())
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

    fn raw_surface_dimensions(obj: &Object) -> Option<(i32, i32)> {
        match obj {
            Object::Texture(t) => Some((t.surface.width, t.surface.height)),
            Object::Movie(m) => Some((m.surface().width, m.surface().height)),
            Object::Text(t) => Some((t.surface.width, t.surface.height)),
            Object::Rectangle(r) => Some((r.surface.width, r.surface.height)),
            Object::Image { image, .. } | Object::Mask { image, .. } => {
                Some((image.surface.width, image.surface.height))
            }
            _ => None,
        }
    }

    fn object_dimensions(obj: &Object) -> Option<(i32, i32)> {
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
            Object::Window(w) => Some((w.width, w.height)),
            Object::Cube(_) => Some((
                crate::render::FRAME_WIDTH as i32,
                crate::render::FRAME_HEIGHT as i32,
            )),
            Object::Effect(e) => Some((e.width as i32, e.height as i32)),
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

    fn parent_placement(&self, manager: u64, name: &[u8]) -> ParentPlacement {
        let Some(parent_path) = parent(name) else {
            return ParentPlacement::default();
        };
        let Some(pid) = self.id_at(manager, parent_path) else {
            return ParentPlacement::default();
        };
        let Some(obj) = self.objects.get(&pid) else {
            return ParentPlacement::default();
        };
        let node = obj.node();
        let parent_xy = [node.x, node.y];
        let inherited_xy = if node.inherit_position {
            [node.x, node.y]
        } else {
            [0, 0]
        };
        // Native `0x447830:447896..447906` chooses the reference box from the parent's sprite
        // first, then its window when `inherit_position` is set, else the 800×600 screen.
        let ref_box = if node.drawable() {
            let (pw, ph) = Self::object_dimensions(obj).unwrap_or((800, 600));
            [node.x, node.y, pw, ph]
        } else if let Object::Window(win) = obj {
            if node.inherit_position {
                [node.x, node.y, win.width, win.height]
            } else {
                [0, 0, 800, 600]
            }
        } else {
            [0, 0, 800, 600]
        };
        ParentPlacement {
            inherited_xy,
            parent_xy,
            ref_box,
        }
    }

    fn can_create(&self, manager: u64, name: &[u8]) -> bool {
        !name.is_empty()
            && !self.node_at(manager, name).is_some_and(|n| n.locked)
            && parent(name).is_none_or(|p| self.id_at(manager, p).is_some())
    }

    /// Resolve a scene creation name (supporting native `0x43C540:77-81` `@alias/child` parent
    /// lookup) into `(target_manager, canonical_path)`. Returns `Ok(None)` if `@alias` is missing.
    pub(crate) fn resolve_creation_target(
        &self,
        manager: u64,
        name: &[u8],
    ) -> Result<Option<(u64, Vec<u8>)>> {
        if let Some(rest) = name.strip_prefix(b"@") {
            if let Some(slash) = rest.iter().rposition(|&b| b == b'/') {
                let alias_part = &rest[..slash];
                let child = &rest[slash + 1..];
                if alias_part.is_empty() || child.is_empty() {
                    return Ok(None);
                }
                ensure!(
                    !alias_part.contains(&b'*') && !child.contains(&b'*'),
                    "invalid scene creation name {:?}",
                    display_bytes(name)
                );
                let Some(parent_node) = self
                    .objects
                    .values()
                    .map(Object::node)
                    .find(|n| n.alias.as_deref() == Some(alias_part))
                else {
                    return Ok(None);
                };
                return Ok(Some((parent_node.manager, join(&parent_node.name, child))));
            }
        }
        exact_target(name)?;
        Ok(Some((manager, name.to_vec())))
    }

    /// Parent priority and inherited initial origin matching native `0x43CF90:66-76`
    /// (`CreateWindow::inherit_transform` / `Mask::inherit_position`).
    pub(crate) fn parent_inheritance(&self, manager: u64, parent_path: &[u8]) -> (i32, i32, i32) {
        let Some(id) = self.id_at(manager, parent_path) else {
            return (0, 0, 0);
        };
        let Some(obj) = self.objects.get(&id) else {
            return (0, 0, 0);
        };
        let node = obj.node();
        if node.inherit_position {
            (node.priority, node.x, node.y)
        } else {
            (node.priority, 0, 0)
        }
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
        let parent_origin = parent_id
            .and_then(|pid| self.node(pid))
            .filter(|p| p.inherit_position)
            .map_or([0, 0, 0], |p| [p.x, p.y, p.z]);
        self.last_order += 1;
        let id = ObjectId(self.last_order);
        let mut node = Node::new(name, kind, priority, x, y);
        node.id = id;
        node.manager = manager;
        node.parent = parent_id;
        node.parent_origin = parent_origin;
        // Native `0x434330` / `0x4346AD` / `0x434DA2` / `0x436400`: sprites created under an
        // ancestor `CreateCamera` bind `[mesh+0xa0] = priority` and add `cam.orig_z` to priority.
        if matches!(
            kind,
            Kind::Texture | Kind::Movie | Kind::Text | Kind::Rectangle
        ) {
            let mut cursor = parent_id;
            while let Some(pid) = cursor {
                let Some(obj) = self.objects.get(&pid) else {
                    break;
                };
                if let Object::Camera(cam) = obj {
                    node.camera_z_offset = priority;
                    node.priority = priority.saturating_add(cam.orig_z);
                    break;
                }
                cursor = obj.node().parent;
            }
        }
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
                Object::Text(text) => {
                    if text.voice_audio_active {
                        audio.remove(text.sound_id());
                    }
                    if self.text_icon.is_some_and(|ic| ic.owner == id) {
                        self.text_icon = None;
                    }
                }
                Object::Movie(movie) if movie.has_audio => audio.remove(movie.sound_id()),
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
                guest_path: path.to_vec(),
                asset: source.asset,
                volume: 1000,
                pan: 0,
                frequency: 1000,
                loop_points_ms: None,
                playback: Playback::Stopped,
                backend_playing: false,
                looping: false,
                compulsory_suspend: false,
                restored_position_ms: 0,
                volume_action: None,
                pan_action: None,
                frequency_action: None,
            })
        });
        debug_assert_eq!(id, next_id);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_window(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
        w_tok: &[u8],
        h_tok: &[u8],
        flag_tok: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        // Native CreateWindow (0x409C70 -> 0x4347A0): validates width/height as integer tokens.
        let (Some(width), Some(height)) = (integer_token(w_tok), integer_token(h_tok)) else {
            return Ok(());
        };
        if width < 0 || height < 0 || name.is_empty() {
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
        let inherit_transform = flag_tok.is_some_and(|v| v.eq_ignore_ascii_case(b"true"));
        let parent = self.parent_placement(target_manager, &canonical_name);
        if let Some((x, y)) = sprite_position(x_tok, y_tok, width, height, parent, false)? {
            self.insert_object(
                target_manager,
                &canonical_name,
                Kind::Window,
                decimal(priority),
                x,
                y,
                audio,
                |mut node| {
                    node.inherit_position = inherit_transform;
                    Object::Window(Window {
                        node,
                        width,
                        height,
                        inherit_transform,
                    })
                },
            );
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
        }
        Ok(())
    }

    pub(crate) fn set_vertex(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
    ) {
        // Native 0x470B20 rejects missing or >= 16-byte tokens.
        if x_tok.is_empty() || y_tok.is_empty() || x_tok.len() >= 16 || y_tok.len() >= 16 {
            return;
        }
        let ids = self.selected_recursive(scope.manager, target);
        for id in ids {
            let Some(obj) = self.objects.get_mut(&id) else {
                continue;
            };
            let Some((w, h)) = Self::object_dimensions(obj) else {
                continue;
            };
            let node = obj.node_mut();
            let (cur_x, cur_y) = node.pivot.unwrap_or((w >> 1, h >> 1));
            let px = if x_tok.eq_ignore_ascii_case(b"left") {
                0
            } else if x_tok.eq_ignore_ascii_case(b"right") {
                w
            } else if x_tok.eq_ignore_ascii_case(b"center") {
                w >> 1
            } else {
                let v = decimal(x_tok);
                if (0..=w).contains(&v) {
                    v
                } else {
                    cur_x
                }
            };
            let py = if y_tok.eq_ignore_ascii_case(b"top") {
                0
            } else if y_tok.eq_ignore_ascii_case(b"bottom") {
                h
            } else if y_tok.eq_ignore_ascii_case(b"middle") {
                h >> 1
            } else {
                let v = decimal(y_tok);
                if (0..=h).contains(&v) {
                    v
                } else {
                    cur_y
                }
            };
            node.pivot = Some((px, py));
            node.corners_mode = crate::render::QuadCornersMode::Vertex;
        }
        self.refresh_spans();
    }

    pub(crate) fn set_pan(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        value: RelativeInt,
        ease: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) {
        let ids = self.selected(scope.manager, target);
        let ease = Ease::parse(ease.unwrap_or_default());
        let now = self.now;
        for id in ids {
            if let Some(Object::Sound(sound)) = self.objects.get_mut(&id) {
                let pan = match value {
                    RelativeInt::Absolute(v) => v,
                    RelativeInt::Relative(delta) => sound.pan.saturating_add(delta),
                };
                if sound.set_pan(now, duration, pan, ease) {
                    audio.set_pan(sound.sound_id(), sound.pan);
                }
            }
        }
    }

    pub(crate) fn set_frequency(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        value: RelativeInt,
        ease: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) {
        let ids = self.selected(scope.manager, target);
        let ease = Ease::parse(ease.unwrap_or_default());
        let now = self.now;
        for id in ids {
            if let Some(Object::Sound(sound)) = self.objects.get_mut(&id) {
                let freq = match value {
                    RelativeInt::Absolute(v) => v,
                    RelativeInt::Relative(delta) => sound.frequency.saturating_add(delta),
                };
                if sound.set_frequency(now, duration, freq, ease) {
                    audio.set_frequency(sound.sound_id(), sound.frequency);
                }
            }
        }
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
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, &args.name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }
        let parent = self.parent_placement(target_manager, &canonical_name);
        let position = sprite_position(
            &args.x,
            &args.y,
            surface.width,
            surface.height,
            parent,
            true,
        )?;
        if let Some((x, y)) = position {
            self.insert_object(
                target_manager,
                &canonical_name,
                Kind::Rectangle,
                args.priority_value(),
                x,
                y,
                audio,
                |node| {
                    Object::Rectangle(ColorRect {
                        node,
                        surface,
                        original_argb: None,
                        tone: None,
                    })
                },
            );
            self.refresh_spans();
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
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
                    // Native `0x460C11`: setting volume to 0 stops any Playing or Paused sound
                    // (`(sound->state & 0x10) != 0`).
                    if sound.volume == 0 && sound.playback != Playback::Stopped {
                        sound.playback = Playback::Stopped;
                        sound.backend_playing = false;
                        audio.set_playback(sound.sound_id(), Playback::Stopped);
                    }
                }
            }
        }
    }

    pub(crate) fn set_stream(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        ms: i32,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        if ms < 0 {
            return Ok(());
        }
        let ms = ms as u64;
        let now = self.now;
        for id in self.selected(scope.manager, target) {
            match self.objects.get_mut(&id) {
                Some(Object::Sound(sound)) => {
                    let duration = audio.duration_ms(sound.sound_id());
                    // Native `0x4432FE` ignores seeks at or beyond `duration_ms`.
                    // Non-tracking backends (e.g. `NullAudio`) report `duration == 0`, so still
                    // forward `seek_ms` there.
                    if !audio.tracks_playback() || ms < duration {
                        audio.seek_ms(sound.sound_id(), ms);
                    }
                }
                Some(Object::Movie(movie)) => {
                    movie.seek_ms(ms, now, audio)?;
                }
                _ => {}
            }
        }
        Ok(())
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
        // Native `0x43D860` recurses on `Request` only for `@alias` targets (`0x43DAD2`),
        // skipping recursion in the non-`@` path (`0x43DE2C`).
        let ids = if target.starts_with(b"@") {
            self.selected_recursive(scope.manager, target)
        } else {
            self.selected(scope.manager, target)
        };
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
                (b"Disused", obj) => obj.node_mut().disused = true,
                (b"Hideable", obj) => obj.node_mut().hideable = true,
                (b"NormalRender", obj) => obj.node_mut().mode = crate::render::BlendMode::Normal,
                (b"AddRender", obj) => {
                    let node = obj.node_mut();
                    node.mode = crate::render::BlendMode::Add;
                    node.smoothing = false;
                }
                (b"SubRender", obj) => {
                    let node = obj.node_mut();
                    node.mode = crate::render::BlendMode::Subtract;
                    node.smoothing = false;
                }
                (b"Smoothing", Object::Texture(texture)) => {
                    if texture.node.mode == crate::render::BlendMode::Normal {
                        texture.node.smoothing = true;
                    }
                }
                (b"Smoothing", Object::Movie(movie)) => {
                    if movie.node.mode == crate::render::BlendMode::Normal {
                        movie.node.smoothing = true;
                    }
                }
                (b"Smoothing", Object::Text(text)) => {
                    if text.node.mode == crate::render::BlendMode::Normal {
                        text.node.smoothing = true;
                    }
                }
                (b"Smoothing", Object::Cube(cube)) => {
                    if cube.node.mode == crate::render::BlendMode::Normal {
                        cube.node.smoothing = true;
                    }
                }
                (b"UnSmoothing", Object::Texture(texture)) => {
                    texture.node.smoothing = false;
                }
                (b"UnSmoothing", Object::Movie(movie)) => {
                    movie.node.smoothing = false;
                }
                (b"UnSmoothing", Object::Text(text)) => {
                    text.node.smoothing = false;
                }
                (b"UnSmoothing", Object::Cube(cube)) => {
                    cube.node.smoothing = false;
                }
                (b"NoLog", Object::Text(text)) => {
                    text.log_enabled = false;
                }
                (b"NoIcon", Object::Text(text)) => {
                    text.icon_enabled = false;
                    if self.text_icon.is_some_and(|ic| ic.owner == id) {
                        self.text_icon = None;
                    }
                }
                (b"PushText", Object::Text(text)) => {
                    text.push_text = true;
                }
                (b"Erase", Object::Text(text)) => {
                    text.node.erased = true;
                    if self.text_icon.is_some_and(|ic| ic.owner == id) {
                        self.text_icon = None;
                    }
                }
                (b"Enter", Object::Text(text)) => {
                    text.node.erased = false;
                    text.last_tick_ms = now;
                }
                (b"Erase", obj) if obj.node().drawable() => obj.node_mut().erased = true,
                (b"Enter", obj) if obj.node().drawable() => obj.node_mut().erased = false,
                (b"Start", Object::Process { .. }) => self.events.push(ProcessEvent::Start { id }),
                (b"Stop", Object::Process { .. }) => self.events.push(ProcessEvent::Stop { id }),
                (b"Pause", Object::Process { .. }) => self.events.push(ProcessEvent::Pause { id }),
                (b"Resume", Object::Process { .. }) => {
                    self.events.push(ProcessEvent::Resume { id })
                }
                (b"Play" | b"Stop" | b"Pause" | b"Resume", Object::Movie(movie)) => {
                    movie.request(word, now, audio)?;
                }
                (b"Play", Object::Sound(sound)) => {
                    // Native `0x4609D0` only starts a stopped/fresh sound; Play on an already-
                    // Playing or Paused sound is a no-op (Paused sounds require `Resume`,
                    // `0x444E6B`). On real-time backends (e.g. `SdlAudio`), treat a track that
                    // reached EOF since the last `advance_to_with` tick as stopped.
                    let stopped = sound.playback == Playback::Stopped
                        || (sound.playback == Playback::Playing
                            && (sound.backend_playing || audio.tracks_playback())
                            && !audio.is_playing(sound.sound_id()));
                    if stopped {
                        sound.playback = Playback::Playing;
                        audio.set_playback(sound.sound_id(), Playback::Playing);
                        sound.backend_playing = audio.is_playing(sound.sound_id());
                        if audio.tracks_playback() && !sound.backend_playing {
                            sound.playback = Playback::Stopped;
                        }
                    }
                }
                (b"Resume", Object::Sound(sound)) => {
                    if sound.playback == Playback::Paused {
                        sound.playback = Playback::Playing;
                        audio.set_playback(sound.sound_id(), Playback::Playing);
                        sound.backend_playing = audio.is_playing(sound.sound_id());
                        if audio.tracks_playback() && !sound.backend_playing {
                            sound.playback = Playback::Stopped;
                        }
                    }
                }
                (b"Stop", Object::Sound(sound)) => {
                    sound.playback = Playback::Stopped;
                    sound.backend_playing = false;
                    audio.set_playback(sound.sound_id(), Playback::Stopped);
                }
                (b"Pause", Object::Sound(sound)) => {
                    if sound.playback == Playback::Playing {
                        let id = sound.sound_id();
                        if sound.backend_playing
                            && !audio.tracks_playback()
                            && !audio.is_playing(id)
                        {
                            sound.playback = Playback::Stopped;
                            sound.backend_playing = false;
                        } else if audio.pause_if_playing(id) {
                            sound.playback = Playback::Paused;
                            sound.backend_playing = false;
                        } else {
                            sound.playback = Playback::Stopped;
                            sound.backend_playing = false;
                        }
                    }
                }
                (b"CompulsorySuspend", Object::Sound(sound)) => {
                    sound.compulsory_suspend = true;
                }
                (b"EntrustSuspend", Object::Sound(sound)) => {
                    sound.compulsory_suspend = false;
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
            if let Some([x, y, z]) = Tween::advance(&mut node.movement, now) {
                node.x = x;
                node.y = y;
                node.z = z;
            }
            if let Some(zoom) = Tween::advance(&mut node.scaling, now) {
                node.zoom = zoom;
            }
            if let Some(tween) = node.rotation_tween {
                node.rotation = tween.value_f64(now);
                node.rot_int = tween.value(now);
                if tween.left(now) == 0 {
                    node.rotation_tween = None;
                }
            }
            if let Some(bezier) = &node.bezier {
                let [bx, by] = bezier.sample(now);
                node.x = bx;
                node.y = by;
                if bezier.left(now) == 0 {
                    node.bezier = None;
                }
            }
            if let Some(shake) = &mut node.shake {
                if !shake.advance(now) {
                    node.shake = None;
                }
            }
            if let Some(effect) = &mut node.draw_effect {
                match effect {
                    DrawEffectState::Wave(wave) => {
                        if !wave.advance(now) {
                            node.draw_effect = None;
                        }
                    }
                    DrawEffectState::Split(split) => {
                        let (new_y, active) = split.advance(now);
                        node.y = new_y;
                        if !active && new_y >= crate::render::FRAME_HEIGHT as i32 {
                            // Native `0x426AB9..0x426D09`: `end_y >= 600` cleans up shards and
                            // erases the sprite; `end_y < 600` leaves the shattered shards frozen.
                            node.erased = true;
                            node.draw_effect = None;
                        }
                    }
                }
            }
            match obj {
                Object::Sound(sound) => {
                    if let Some([v]) = Tween::advance(&mut sound.volume_action, now) {
                        if sound.volume != v {
                            sound.volume = v;
                            audio.set_volume(sound.sound_id(), v);
                        }
                        // Native `0x462C17`: when a volume fade completes at 0 while Playing or
                        // Paused (`(sound->state & 0x10) != 0`), stop playback.
                        if sound.volume_action.is_none()
                            && sound.volume == 0
                            && sound.playback != Playback::Stopped
                        {
                            sound.playback = Playback::Stopped;
                            sound.backend_playing = false;
                            audio.set_playback(sound.sound_id(), Playback::Stopped);
                        }
                    }
                    if let Some([p]) = Tween::advance(&mut sound.pan_action, now) {
                        let p = p.clamp(-1000, 1000);
                        if sound.pan != p {
                            sound.pan = p;
                            audio.set_pan(sound.sound_id(), p);
                        }
                    }
                    if let Some([f]) = Tween::advance(&mut sound.frequency_action, now) {
                        let f = f.max(1);
                        if sound.frequency != f {
                            sound.frequency = f;
                            audio.set_frequency(sound.sound_id(), f);
                        }
                    }
                }
                Object::Movie(movie) => {
                    if let Err(cause) = movie.advance_to(now, audio) {
                        error.get_or_insert(cause);
                    }
                }
                _ => {}
            }
        }
        if let Some(fg) = &mut self.foreground_movie {
            if let Err(cause) = fg.advance_to(now, audio) {
                error.get_or_insert(cause);
            }
        }
        audio.advance_to(now);
        for obj in self.objects.values_mut() {
            if let Object::Sound(sound) = obj {
                if sound.playback == Playback::Playing {
                    if audio.is_playing(sound.sound_id()) {
                        sound.backend_playing = true;
                    } else if sound.backend_playing || audio.tracks_playback() {
                        sound.backend_playing = false;
                        sound.playback = Playback::Stopped;
                    }
                }
            }
        }
        // After a reveal to full opacity the native callback restores the sprite blitter.
        // Other endpoints keep the last mask lookup table until replaced.
        self.transitions
            .retain(|_, t| t.time.left(now) > 0 || t.to < 1000);
        self.prune_disused(audio);
        self.refresh_spans();
        error.map_or(Ok(()), Err)
    }

    fn is_object_idle_for_disused(&self, obj: &Object, audio: &dyn AudioBackend) -> bool {
        let node = obj.node();
        if node.fade.is_some()
            || node.movement.is_some()
            || node.scaling.is_some()
            || node.rotation_tween.is_some()
            || node.bezier.is_some()
            || node.shake.is_some()
            || node
                .draw_effect
                .as_ref()
                .is_some_and(|e| e.left(self.now) > 0)
            || node
                .blur
                .as_ref()
                .is_some_and(|b| b.is_trailing(node, self.now))
        {
            return false;
        }
        if self
            .transitions
            .get(&node.id)
            .is_some_and(|t| t.time.left(self.now) > 0)
        {
            return false;
        }
        match obj {
            Object::Sound(sound) => {
                sound.playback == Playback::Stopped
                    && !audio.is_playing(sound.sound_id())
                    && sound.volume_action.is_none()
                    && sound.pan_action.is_none()
                    && sound.frequency_action.is_none()
            }
            Object::Movie(movie) => matches!(movie.clock, MovieClock::Stopped),
            Object::Text(text) => !text.is_busy(),
            Object::Process { active, .. } => !*active,
            _ => true,
        }
    }

    fn prune_disused(&mut self, audio: &mut dyn AudioBackend) {
        let disused: Vec<ObjectId> = self
            .objects
            .values()
            .filter_map(|obj| {
                let node = obj.node();
                (node.disused && !node.locked && self.is_object_idle_for_disused(obj, audio))
                    .then_some(node.id)
            })
            .collect();
        for id in disused {
            if self.node(id).is_some_and(|n| n.disused && !n.locked) {
                self.remove_subtree(id, audio);
            }
        }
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

    /// Evaluate wait readiness and optional finite wake delta for `WaitAction` / `WaitPlay` / typed waits.
    pub(crate) fn action_wait_state(
        &self,
        manager: Option<u64>,
        target: &[u8],
        mask: ActionMask,
        audio: &dyn AudioBackend,
    ) -> ActionWaitState {
        if mask == ActionMask::NONE {
            return ActionWaitState::Idle;
        }
        if let Some(mgr) = manager {
            if !target.starts_with(b"@") && !target.contains(&b'*') {
                return self
                    .id_at(mgr, target)
                    .and_then(|id| self.objects.get(&id))
                    .map_or(ActionWaitState::Idle, |obj| {
                        self.object_action_wait_state(obj, mask, audio)
                    });
            }
        }
        let mut active = false;
        let mut next_ms: Option<u64> = None;
        for obj in self
            .objects
            .values()
            .filter(|obj| self.matches(obj.node(), target, manager))
        {
            if let ActionWaitState::Active { next_ms: obj_next } =
                self.object_action_wait_state(obj, mask, audio)
            {
                active = true;
                if let Some(ms) = obj_next {
                    next_ms = Some(next_ms.map_or(ms, |cur| cur.max(ms)));
                }
            }
        }
        if active {
            ActionWaitState::Active { next_ms }
        } else {
            ActionWaitState::Idle
        }
    }

    fn object_action_wait_state(
        &self,
        obj: &Object,
        mask: ActionMask,
        audio: &dyn AudioBackend,
    ) -> ActionWaitState {
        let left = self.object_action_left(obj, mask);
        let mut active = left > 0;
        let mut next_ms = (left > 0).then_some(left);
        if mask.intersects(ActionMask::TEXT) {
            if let Object::Text(text) = obj {
                if text.is_busy() {
                    active = true;
                }
            }
        }
        if mask.intersects(ActionMask::MEDIA) {
            match obj {
                Object::Sound(sound) if audio.is_playing(sound.sound_id()) => {
                    active = true;
                    if let Some(eof_ms) = audio.time_until_eof_ms(sound.sound_id()) {
                        next_ms = Some(match next_ms {
                            Some(cur)
                                if sound.frequency_action.is_some()
                                    || sound.volume_action.is_some() =>
                            {
                                cur.min(eof_ms)
                            }
                            Some(cur) => cur.max(eof_ms),
                            None => eof_ms,
                        });
                    }
                }
                Object::Process { active: true, .. } if mask == ActionMask::ALL => {
                    active = true;
                }
                _ => {}
            }
        }
        if active {
            ActionWaitState::Active { next_ms }
        } else {
            ActionWaitState::Idle
        }
    }

    fn object_action_left(&self, obj: &Object, mask: ActionMask) -> u64 {
        let node = obj.node();
        let mut left = 0u64;
        if mask.intersects(ActionMask::MOVE) {
            if let Some(t) = node.movement {
                left = left.max(t.left(self.now));
            }
            if let Some(b) = &node.bezier {
                left = left.max(b.left(self.now));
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
        if mask.intersects(ActionMask::ROTATE) {
            if let Some(t) = node.rotation_tween {
                left = left.max(t.left(self.now));
            }
        }
        if mask.intersects(ActionMask::SHAKE) {
            if let Some(s) = node.shake {
                left = left.max(s.left(self.now));
            }
        }
        if mask.intersects(ActionMask::EFFECT) {
            if let Some(e) = &node.draw_effect {
                left = left.max(e.left(self.now));
            }
        }
        if mask.intersects(ActionMask::TRANSITION) {
            if let Some(t) = self.transitions.get(&node.id) {
                left = left.max(t.time.left(self.now));
            }
        }
        if mask.intersects(ActionMask::MEDIA) {
            match obj {
                Object::Sound(sound) => {
                    if let Some(t) = sound.volume_action {
                        left = left.max(t.left(self.now));
                    }
                    if let Some(t) = sound.pan_action {
                        left = left.max(t.left(self.now));
                    }
                    if let Some(t) = sound.frequency_action {
                        left = left.max(t.left(self.now));
                    }
                }
                Object::Movie(movie) => {
                    if let Some(rem) = movie.remaining_ms(self.now) {
                        left = left.max(rem);
                    }
                }
                _ => {}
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
        if let Some(b) = &node.bezier {
            duration = duration.max(b.duration());
        }
        if let Some(t) = node.fade {
            duration = duration.max(t.duration());
        }
        if let Some(t) = node.scaling {
            duration = duration.max(t.duration());
        }
        if let Some(t) = node.rotation_tween {
            duration = duration.max(t.duration());
        }
        if let Some(s) = node.shake {
            duration = duration.max(s.duration());
        }
        if let Some(e) = &node.draw_effect {
            if e.left(self.now) > 0 {
                duration = duration.max(e.duration());
            }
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
            if let Some(t) = sound.pan_action {
                duration = duration.max(t.duration());
            }
            if let Some(t) = sound.frequency_action {
                duration = duration.max(t.duration());
            }
        }
        duration
    }

    fn object_remain_time(&self, obj: &Object, audio: &dyn AudioBackend) -> u64 {
        match obj {
            Object::Sound(sound) => {
                // Native `0x43B7B8` -> `0x461230`: for decoded streams, `RemainTime` reflects live
                // stream remaining ms (`0` when stopped). When the backend reports no stream
                // duration (e.g. `NullAudio` or `SILENT`), fall back to active sound tweens.
                if audio.duration_ms(sound.sound_id()) > 0 {
                    return audio.remain_ms(sound.sound_id());
                }
            }
            Object::Movie(movie) => {
                // Native `0x43B7CC`: `RemainTime` returns `duration_ms - position_ms` when known.
                if let Some(dur) = movie.duration_ms() {
                    return dur.saturating_sub(movie.position_ms(self.now));
                }
            }
            _ => {}
        }
        self.object_action_left(obj, ActionMask::ALL)
    }

    fn object_duration_time(&self, obj: &Object, audio: &dyn AudioBackend) -> u64 {
        match obj {
            Object::Sound(sound) => {
                // Native `0x43B98E`: `DurationTime` returns the stream duration unconditionally,
                // even while Stopped.
                let dur = audio.duration_ms(sound.sound_id());
                if dur > 0 {
                    return dur;
                }
            }
            Object::Movie(movie) => {
                // Native `0x43B9A3`: `DurationTime` returns the movie's stream duration in ms.
                if let Some(dur) = movie.duration_ms() {
                    return dur;
                }
            }
            _ => {}
        }
        self.object_action_duration(obj)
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
