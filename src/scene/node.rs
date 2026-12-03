use super::effects::{BezierMove, BlurState, DrawEffectState, ShakeState};
use super::time::Tween;
use crate::render::{BlendMode, QuadCornersMode, Rect, SpanTable};
use std::sync::OnceLock;

/// Lazily computed scanline span tables for a sprite and its motion-blur trail echoes.
#[derive(Debug, Default)]
pub(crate) struct LazySpans {
    pub main: Vec<SpanTable>,
    pub trails: Vec<Option<SpanTable>>,
}

/// The native display list orders equal-priority nodes by their registration ID.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct ObjectId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Rectangle,
    Texture,
    Movie,
    Sound,
    Font,
    Text,
    Image,
    Mask,
    Choice,
    Window,
    Group,
    Process,
    Cube,
    Camera,
    Effect,
    Scrollbar,
    Backlog,
}

/// Shared identity and transform in the guest scene tree. Names contain the full guest path.
#[derive(Debug)]
pub struct Node {
    pub id: ObjectId,
    pub manager: u64,
    pub parent: Option<ObjectId>,
    pub children: Vec<ObjectId>,
    pub name: Vec<u8>,
    pub alias: Option<Vec<u8>>,
    pub locked: bool,
    pub disused: bool,
    pub hideable: bool,
    pub priority: i32,
    pub x: i32,
    pub y: i32,
    pub z: i32,
    /// Fixed mesh Z offset (`[mesh + 0xa0]`) initialized to creation `priority` under `CreateCamera`.
    pub(crate) camera_z_offset: i32,
    pub inherit_position: bool,
    pub(crate) parent_origin: [i32; 3],
    pub opacity: u8,
    pub pivot: Option<(i32, i32)>,
    pub(crate) corners_mode: QuadCornersMode,
    pub smoothing: bool,
    pub rotation: [f64; 3],
    pub rot_int: [i32; 3],
    pub(crate) kind: Kind,
    pub(crate) zoom: [i32; 2],
    pub(crate) mode: BlendMode,
    pub(crate) erased: bool,
    pub(crate) fade: Option<Tween<1>>,
    pub(crate) movement: Option<Tween<3>>,
    pub(crate) scaling: Option<Tween<2>>,
    pub(crate) rotation_tween: Option<Tween<3>>,
    pub(crate) bezier: Option<BezierMove>,
    pub(crate) shake: Option<ShakeState>,
    pub chip: Option<Rect>,
    pub(crate) blur: Option<BlurState>,
    pub(crate) draw_effect: Option<DrawEffectState>,
    pub(crate) spans: OnceLock<LazySpans>,
}

impl Node {
    pub(crate) fn new(name: &[u8], kind: Kind, priority: i32, x: i32, y: i32) -> Self {
        Self {
            id: ObjectId(0),
            manager: 0,
            parent: None,
            children: Vec::new(),
            name: name.into(),
            alias: None,
            locked: false,
            disused: false,
            hideable: false,
            kind,
            priority,
            x,
            y,
            z: 0,
            camera_z_offset: 0,
            inherit_position: true,
            parent_origin: [0, 0, 0],
            opacity: 255,
            pivot: None,
            corners_mode: QuadCornersMode::Default,
            smoothing: false,
            rotation: [0.0; 3],
            rot_int: [0; 3],
            zoom: [1000, 1000],
            mode: BlendMode::Normal,
            erased: false,
            fade: None,
            movement: None,
            scaling: None,
            rotation_tween: None,
            bezier: None,
            shake: None,
            chip: None,
            blur: None,
            draw_effect: None,
            spans: OnceLock::new(),
        }
    }

    /// Mark cached scanline spans dirty so the next `Scene::layers()` recomputes them lazily.
    #[inline]
    pub(crate) fn invalidate_spans(&mut self) {
        let _ = self.spans.take();
    }

    pub(crate) fn drawable(&self) -> bool {
        matches!(
            self.kind,
            Kind::Rectangle
                | Kind::Texture
                | Kind::Movie
                | Kind::Mask
                | Kind::Text
                | Kind::Cube
                | Kind::Effect
                | Kind::Scrollbar
                | Kind::Backlog
        )
    }

    pub(crate) fn is_rotated(&self) -> bool {
        self.rot_int != [0, 0, 0]
            || self.rotation[0] != 0.0
            || self.rotation[1] != 0.0
            || self.rotation[2] != 0.0
    }

    pub(crate) fn shake_offset(&self) -> [i32; 2] {
        self.shake.map_or([0, 0], |s| s.offset)
    }
}

pub(super) fn segment_matches(segment: &[u8], token: &[u8]) -> bool {
    match token.iter().position(|&b| b == b'*') {
        Some(end) => segment.starts_with(&token[..end]),
        None => segment == token,
    }
}

pub(super) fn path_matches(name: &[u8], pattern: &[u8]) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let mut parts = name.split(|&b| b == b'/');
    for segment in pattern.split(|&b| b == b'/') {
        if !parts
            .next()
            .is_some_and(|part| segment_matches(part, segment))
        {
            return false;
        }
    }
    parts.next().is_none()
}

pub(super) fn parent(path: &[u8]) -> Option<&[u8]> {
    path.iter()
        .rposition(|&b| b == b'/')
        .map(|end| &path[..end])
}

pub(super) fn join(parent: &[u8], child: &[u8]) -> Vec<u8> {
    [parent, b"/", child].concat()
}
