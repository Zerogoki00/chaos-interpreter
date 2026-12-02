use super::time::Tween;
use crate::render::BlendMode;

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
    pub opacity: u8,
    pub pivot: Option<(i32, i32)>,
    pub smoothing: bool,
    pub(crate) kind: Kind,
    pub(crate) zoom: [i32; 2],
    pub(crate) mode: BlendMode,
    pub(crate) erased: bool,
    pub(crate) fade: Option<Tween<1>>,
    pub(crate) movement: Option<Tween<2>>,
    pub(crate) scaling: Option<Tween<2>>,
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
            opacity: 255,
            pivot: None,
            smoothing: false,
            zoom: [1000, 1000],
            mode: BlendMode::Normal,
            erased: false,
            fade: None,
            movement: None,
            scaling: None,
        }
    }

    pub(crate) fn drawable(&self) -> bool {
        matches!(
            self.kind,
            Kind::Rectangle | Kind::Texture | Kind::Movie | Kind::Mask | Kind::Text
        )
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
