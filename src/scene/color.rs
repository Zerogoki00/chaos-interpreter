use anyhow::{bail, ensure, Result};

/// Operands after NSS argument binding. Only the object name uses string mode.
#[derive(Debug, PartialEq)]
pub struct ColorArgs {
    pub name: Vec<u8>,
    pub priority: Vec<u8>,
    pub x: Vec<u8>,
    pub y: Vec<u8>,
    pub width: Vec<u8>,
    pub height: Vec<u8>,
    pub color: Vec<u8>,
}

impl ColorArgs {
    pub fn operands(&self) -> [&[u8]; 7] {
        [
            &self.name,
            &self.priority,
            &self.x,
            &self.y,
            &self.width,
            &self.height,
            &self.color,
        ]
    }

    pub(super) fn priority_value(&self) -> i32 {
        decimal(&self.priority)
    }

    pub(super) fn surface(&self) -> Result<Option<SolidSurface>> {
        let (Some(width), Some(height)) = (integer_token(&self.width), integer_token(&self.height))
        else {
            return Ok(None);
        };
        if width <= 0 || height <= 0 || self.color.is_empty() {
            return Ok(None);
        }
        // The surface constructor rounds its visible width to four pixels and allocates two guard rows.
        let width = (i64::from(width) + 3) & !3;
        let pixels = width * (i64::from(height) + 2);
        ensure!(
            pixels <= (u32::MAX as i64 - 127) / 4,
            "CreateColor surface exceeds the native address space"
        );
        Ok(Some(SolidSurface {
            width: width as i32,
            height,
            argb: color_pixel(&self.color)?,
        }))
    }

    pub(super) fn position(&self, surface: &SolidSurface) -> Result<Option<(i32, i32)>> {
        let Some(x) = coordinate(&self.x, surface.width, Axis::Horizontal)? else {
            return Ok(None);
        };
        Ok(coordinate(&self.y, surface.height, Axis::Vertical)?.map(|y| (x, y)))
    }
}

/// Every pixel of a CreateColor surface is the same native 0xAARRGGBB word.
#[derive(Debug, PartialEq, Eq)]
pub struct SolidSurface {
    pub width: i32,
    pub height: i32,
    pub argb: u32,
}

#[derive(Debug)]
pub struct ColorRect {
    pub name: Vec<u8>,
    pub alias: Option<Vec<u8>>,
    pub locked: bool,
    pub priority: i32,
    pub x: i32,
    pub y: i32,
    pub surface: SolidSurface,
    pub opacity: u8,
}

// The x86 reader validates all bytes, then atol consumes only the signed decimal prefix.
fn integer_token(s: &[u8]) -> Option<i32> {
    (!s.is_empty()
        && s.iter()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-')))
    .then(|| decimal(s))
}

fn decimal(s: &[u8]) -> i32 {
    let s = s.trim_ascii_start();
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
            .ok_or_else(|| anyhow::anyhow!("extended relative CreateColor placement is pending"));
    }
    if let Some(rest) = s.strip_prefix(b"#") {
        if rest.is_empty() || integer_token(rest).is_some() {
            return Ok(Some(0));
        }
        bail!("extended screen-relative CreateColor placement is pending");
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

fn color_pixel(token: &[u8]) -> Result<u32> {
    let mut rgba = [0u8, 0, 0, 255];
    if let Some(hex) = token.strip_prefix(b"#") {
        let digits = match hex.len() {
            3 | 4 => 1,
            6 | 8 => 2,
            _ => return Ok(0),
        };
        for (channel, part) in rgba.iter_mut().zip(hex.chunks_exact(digits)) {
            let value = hex_value(part) as u8;
            *channel = if digits == 1 { value * 17 } else { value };
        }
    } else if token.starts_with(b"RGB(") || token.starts_with(b"RGBA(") {
        let channels = if token.starts_with(b"RGBA(") { 4 } else { 3 };
        let mut rest = &token[channels + 1..];
        for (i, channel) in rgba[..channels].iter_mut().enumerate() {
            while let Some((&first, tail)) = rest.split_first() {
                if rest.starts_with(b"\x81\x40") {
                    rest = &rest[2..];
                } else if matches!(first, b' ' | b'\t' | b'\r' | b'\n')
                    || (i > 0 && matches!(first, b',' | b')'))
                {
                    rest = tail;
                } else {
                    break;
                }
            }
            let Some((part, tail)) = rest.split_at_checked(2) else {
                bail!("incomplete CreateColor RGB component");
            };
            *channel = hex_value(part) as u8;
            rest = tail;
        }
    } else {
        let upper = token.to_ascii_uppercase();
        let name = upper
            .strip_prefix(b"0X")
            .or_else(|| upper.strip_prefix(b"\""))
            .unwrap_or(&upper);
        const COLORS: &[(&[u8], u32)] = &[
            (b"CLEAR", 0),
            (b"BLACK", 0),
            (b"GRAY", 0x808080),
            (b"SILVER", 0xc0c0c0),
            (b"WHITE", 0xffffff),
            (b"RED", 0xff0000),
            (b"LIME", 0x00ff00),
            (b"BLUE", 0x0000ff),
            (b"YELLOW", 0xffff00),
            (b"AQUA", 0x00ffff),
            (b"FUCHSIA", 0xff00ff),
            (b"MAROON", 0x800000),
            (b"GREEN", 0x008000),
            (b"NAVY", 0x000080),
            (b"OLIVE", 0x808000),
            (b"TEAL", 0x008080),
            (b"PURPLE", 0x800080),
        ];
        let rgb = COLORS
            .iter()
            .find(|(prefix, _)| name.starts_with(prefix))
            .map_or_else(|| hex_value(name), |(_, rgb)| *rgb);
        return Ok(0xff000000 | rgb);
    }
    let [r, g, b, a] = rgba;
    Ok(u32::from_be_bytes([a, r, g, b]))
}

fn hex_value(s: &[u8]) -> u32 {
    s.iter()
        .filter_map(|&c| char::from(c).to_digit(16))
        .fold(0u32, |value, digit| (value << 4) | digit)
}
