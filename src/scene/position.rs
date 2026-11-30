use super::integer_token;
use anyhow::{bail, Result};

pub(super) fn sprite_position(
    x: &[u8],
    y: &[u8],
    width: i32,
    height: i32,
) -> Result<Option<(i32, i32)>> {
    let Some(x) = coordinate(x, width, Axis::Horizontal)? else {
        return Ok(None);
    };
    Ok(coordinate(y, height, Axis::Vertical)?.map(|y| (x, y)))
}

#[derive(Clone, Copy)]
enum Axis {
    Horizontal,
    Vertical,
}

fn coordinate(s: &[u8], size: i32, axis: Axis) -> Result<Option<i32>> {
    if let Some(value) = integer_token(s) {
        return Ok(Some(value));
    }
    if let Some(rest) = s.strip_prefix(b"@") {
        if rest.is_empty() {
            return Ok(Some(0));
        }
        return integer_token(rest)
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("extended relative sprite placement is pending"));
    }
    if let Some(rest) = s.strip_prefix(b"#") {
        if rest.is_empty() || integer_token(rest).is_some() {
            return Ok(Some(0));
        }
        bail!("extended screen-relative sprite placement is pending");
    }
    let word = s
        .split(|b| matches!(b, b' ' | b'\t'))
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let screen = match axis {
        Axis::Horizontal => 800,
        Axis::Vertical => 600,
    };
    let half = size / 2;
    let value = match (axis, word.as_slice()) {
        (_, b"INHERIT") | (Axis::Horizontal, b"CENTER") | (Axis::Vertical, b"MIDDLE") => {
            screen / 2 - half
        }
        (Axis::Horizontal, b"INLEFT") | (Axis::Vertical, b"INTOP") => 0,
        (Axis::Horizontal, b"INRIGHT") | (Axis::Vertical, b"INBOTTOM") => screen - size,
        (Axis::Horizontal, b"OUTLEFT") | (Axis::Vertical, b"OUTTOP") => -size,
        (Axis::Horizontal, b"OUTRIGHT") | (Axis::Vertical, b"OUTBOTTOM") => screen,
        (Axis::Horizontal, b"ONLEFT") | (Axis::Vertical, b"ONTOP") => -half,
        (Axis::Horizontal, b"ONRIGHT") | (Axis::Vertical, b"ONBOTTOM") => screen - half,
        _ => return Ok(None),
    };
    Ok(Some(value))
}
