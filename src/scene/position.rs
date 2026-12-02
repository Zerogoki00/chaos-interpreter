use super::{decimal, integer_token};
use anyhow::Result;

/// Parent geometry passed into native placement (`0x447830`).
#[derive(Clone, Copy, Debug)]
pub(super) struct ParentPlacement {
    /// Initial `(x, y)` inherited by the child before parsing placement tokens:
    /// `[parent.x, parent.y]` when `parent.inherit_position` is true, else `[0, 0]`.
    pub inherited_xy: [i32; 2],
    /// Parent node's actual `(x, y)` (used by `@n` and `Inherit`).
    pub parent_xy: [i32; 2],
    /// Reference box `[x, y, width, height]` for `In*`/`Out*`/`On*`/`Inherit` anchors.
    pub ref_box: [i32; 4],
}

impl Default for ParentPlacement {
    fn default() -> Self {
        Self {
            inherited_xy: [0, 0],
            parent_xy: [0, 0],
            ref_box: [0, 0, 800, 600],
        }
    }
}

pub(super) fn sprite_position(
    x: &[u8],
    y: &[u8],
    width: i32,
    height: i32,
    parent: ParentPlacement,
    has_sprite: bool,
) -> Result<Option<(i32, i32)>> {
    let Some(x) = coordinate(x, width, Axis::Horizontal, parent, has_sprite) else {
        return Ok(None);
    };
    Ok(coordinate(y, height, Axis::Vertical, parent, has_sprite).map(|y| (x, y)))
}

#[derive(Clone, Copy)]
enum Axis {
    Horizontal,
    Vertical,
}

impl Axis {
    const fn index(self) -> usize {
        match self {
            Self::Horizontal => 0,
            Self::Vertical => 1,
        }
    }

    const fn screen(self) -> i32 {
        match self {
            Self::Horizontal => 800,
            Self::Vertical => 600,
        }
    }
}

/// Parse an `@nP` / `@n%` / `#nP` / `#n%` suffix matching native `0x4479B0` / `0x447A4A`.
enum SuffixForm {
    Plain,
    Pixels(i32),
    Percent(i32),
    Invalid,
}

fn parse_suffixed(rest: &[u8]) -> SuffixForm {
    if rest.is_empty() || integer_token(rest).is_some() {
        return SuffixForm::Plain;
    }
    for &b in rest {
        if b.is_ascii_digit() || matches!(b, b'+' | b'-') {
            continue;
        }
        if matches!(b, b'P' | b'p') {
            return SuffixForm::Pixels(decimal(rest));
        }
        if b == b'%' {
            return SuffixForm::Percent(decimal(rest));
        }
        return SuffixForm::Invalid;
    }
    SuffixForm::Plain
}

fn coordinate(
    s: &[u8],
    size: i32,
    axis: Axis,
    parent: ParentPlacement,
    has_sprite: bool,
) -> Option<i32> {
    let ax = axis.index();
    let screen = axis.screen();
    let inherited = parent.inherited_xy[ax];
    let parent_pos = parent.parent_xy[ax];
    let ref_origin = parent.ref_box[ax];
    let ref_size = parent.ref_box[ax + 2];

    if let Some(value) = integer_token(s) {
        return Some(inherited.wrapping_add(value));
    }
    if let Some(rest) = s.strip_prefix(b"@") {
        if rest.is_empty() {
            return Some(inherited);
        }
        if let Some(value) = integer_token(rest) {
            return Some(parent_pos.wrapping_add(value));
        }
        return match parse_suffixed(rest) {
            SuffixForm::Plain => Some(inherited),
            SuffixForm::Pixels(v) => Some(inherited.wrapping_add(v)),
            SuffixForm::Percent(pct) => {
                let delta = (f64::from(pct) / 100.0 * f64::from(screen)) as i32;
                Some(inherited.wrapping_add(delta))
            }
            SuffixForm::Invalid => None,
        };
    }
    if let Some(rest) = s.strip_prefix(b"#") {
        if !has_sprite {
            return None;
        }
        return match parse_suffixed(rest) {
            SuffixForm::Plain => Some(inherited),
            SuffixForm::Pixels(v) => Some((screen / 2) - (size >> 1) + v),
            SuffixForm::Percent(pct) => {
                let delta = (f64::from(pct) / 100.0 * f64::from(screen)) as i32;
                Some(delta - (size >> 1) + (screen / 2))
            }
            SuffixForm::Invalid => None,
        };
    }
    let word = s
        .split(|b| matches!(b, b' ' | b'\t'))
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let half = size >> 1;
    let value = match (axis, word.as_slice()) {
        (Axis::Horizontal, b"CENTER") | (Axis::Vertical, b"MIDDLE") => screen / 2 - half,
        (_, b"INHERIT") => parent_pos + (ref_size >> 1) - half,
        (Axis::Horizontal, b"INLEFT") | (Axis::Vertical, b"INTOP") => ref_origin,
        (Axis::Horizontal, b"INRIGHT") | (Axis::Vertical, b"INBOTTOM") => {
            ref_origin + ref_size - size
        }
        (Axis::Horizontal, b"OUTLEFT") | (Axis::Vertical, b"OUTTOP") => ref_origin - size,
        (Axis::Horizontal, b"OUTRIGHT") | (Axis::Vertical, b"OUTBOTTOM") => ref_origin + ref_size,
        (Axis::Horizontal, b"ONLEFT") | (Axis::Vertical, b"ONTOP") => ref_origin - half,
        (Axis::Horizontal, b"ONRIGHT") | (Axis::Vertical, b"ONBOTTOM") => {
            ref_origin + ref_size - half
        }
        _ => return None,
    };
    Some(value)
}
