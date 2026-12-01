use super::time::Tween;
use crate::render::BlendMode;

/// The native display list orders equal-priority nodes by their registration ID.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ObjectId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Rectangle,
    Texture,
    Movie,
    Sound,
    Font,
    Image,
    Mask,
    Choice,
    Group,
    Process,
}

/// Shared identity and transform in the guest scene tree. Names contain the full guest path.
#[derive(Debug)]
pub struct Node {
    pub name: Vec<u8>,
    pub alias: Option<Vec<u8>>,
    pub locked: bool,
    pub priority: i32,
    pub x: i32,
    pub y: i32,
    pub opacity: u8,
    pub(crate) kind: Kind,
    pub(super) id: ObjectId,
    pub(super) manager: u64,
    pub(super) zoom: [i32; 2],
    pub(super) mode: BlendMode,
    pub(super) erased: bool,
    pub(super) fade: Option<Tween<1>>,
    pub(super) movement: Option<Tween<2>>,
    pub(super) scaling: Option<Tween<2>>,
}

impl Node {
    pub(crate) fn new(name: &[u8], kind: Kind, priority: i32, x: i32, y: i32) -> Self {
        Self {
            name: name.into(),
            alias: None,
            locked: false,
            kind,
            id: ObjectId(0),
            manager: 0,
            priority,
            x,
            y,
            opacity: 255,
            zoom: [1000, 1000],
            mode: BlendMode::Normal,
            erased: false,
            fade: None,
            movement: None,
            scaling: None,
        }
    }

    pub(super) fn drawable(&self) -> bool {
        matches!(
            self.kind,
            Kind::Rectangle | Kind::Texture | Kind::Movie | Kind::Mask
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

pub(super) fn within(name: &[u8], ancestor: &[u8]) -> bool {
    name == ancestor
        || name
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.starts_with(b"/"))
}

pub(super) fn join(parent: &[u8], child: &[u8]) -> Vec<u8> {
    [parent, b"/", child].concat()
}
