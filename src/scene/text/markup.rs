use super::super::color::read_color;
use super::super::font;
use super::super::integer_token;
use crate::font::FontStyle;
use crate::script::source::{closing_brace, comment};
use crate::vfs::guest_char_width;
use anyhow::Result;

/// Active font setter (`SetFont`, native `0x40F5B0`).
pub(crate) fn parse_set_font(
    current: &FontStyle,
    face: Option<&[u8]>,
    size: Option<&[u8]>,
    fill: Option<&[u8]>,
    outline: Option<&[u8]>,
    weight: Option<&[u8]>,
    direction: Option<&[u8]>,
) -> Result<FontStyle> {
    let mut style = current.clone();
    if let Some(face) = face.filter(|f| !f.is_empty()) {
        style.face = face.to_vec();
    }
    if let Some(sz) = size.and_then(integer_token) {
        if sz > 0 {
            style.size = sz;
        }
    }
    if let Some(fill) = fill.filter(|f| !f.is_empty()) {
        let (rgb, _) = read_color(fill, false)?;
        style.fill_rgb = rgb;
    }
    if let Some(outline) = outline.filter(|o| !o.is_empty()) {
        let (rgb, _) = read_color(outline, false)?;
        style.outline_rgb = rgb;
    }
    if let Some(w) = weight.filter(|w| !w.is_empty()) {
        style.weight = font::parse_weight(w);
    }
    if let Some(d) = direction {
        style.direction = font::parse_direction(d);
    }
    style.italic = false;
    style.underline = false;
    style.strikeout = false;
    Ok(style)
}

/// Resolve `<VALUE name="var">` tags against the current VM variable table without altering
/// byte offsets in `raw`, returning `(tag_offset_in_raw, resolved_bytes)` pairs.
pub(crate) fn resolve_value_tags(
    raw: &[u8],
    is_load_text: bool,
    resolve_var: &dyn Fn(&[u8]) -> Option<Vec<u8>>,
) -> Vec<(usize, Vec<u8>)> {
    let mut out = Vec::new();
    let mut p = 0;
    let mut literal_pre = false;
    while p < raw.len() {
        if is_load_text && !literal_pre && raw[p] == b'/' {
            if let Some(end) = comment(raw, p) {
                p = skip_one_newline(raw, end);
                continue;
            }
        }
        if is_load_text && !literal_pre && raw[p] == b'{' {
            let close = closing_brace(raw, p).unwrap_or(raw.len().saturating_sub(1));
            p = (close + 1).min(raw.len());
            continue;
        }
        if raw[p] == b'<' {
            if let Some(close_rel) = raw[p..].iter().position(|&b| b == b'>') {
                let tag = raw[p + 1..p + close_rel].trim_ascii();
                if tag.eq_ignore_ascii_case(b"PRE") {
                    literal_pre = true;
                    p += close_rel + 1;
                    continue;
                }
                if tag.eq_ignore_ascii_case(b"/PRE") {
                    literal_pre = false;
                    p += close_rel + 1;
                    continue;
                }
                if !literal_pre && tag.len() >= 5 && tag[..5].eq_ignore_ascii_case(b"VALUE") {
                    let val = parse_tag_attr(&tag[5..], b"name")
                        .and_then(|var_name| resolve_var(&var_name))
                        .unwrap_or_default();
                    out.push((p, val));
                    p += close_rel + 1;
                    continue;
                }
            }
        }
        p += guest_char_width(raw, p);
    }
    out
}

pub(super) fn bytes_to_code(bytes: &[u8]) -> u16 {
    match bytes {
        [hi, lo] => u16::from_be_bytes([*hi, *lo]),
        [single] => u16::from(*single),
        _ => 0,
    }
}

pub(super) fn skip_one_newline(raw: &[u8], p: usize) -> usize {
    match raw.get(p) {
        Some(b'\r') if raw.get(p + 1) == Some(&b'\n') => p + 2,
        Some(b'\r' | b'\n') => p + 1,
        _ => p,
    }
}

pub(super) fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

pub(super) fn parse_tag_attr(attrs: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    let mut p = 0;
    while p < attrs.len() {
        if attrs[p] == b'"' {
            p += 1;
            while p < attrs.len() && attrs[p] != b'"' {
                p += guest_char_width(attrs, p);
            }
            if p < attrs.len() {
                p += 1;
            }
            continue;
        }
        // Match key case-insensitively on a word boundary (or immediately after tag name).
        let boundary = p == 0 || !attrs[p - 1].is_ascii_alphanumeric();
        if boundary
            && p + key.len() <= attrs.len()
            && attrs[p..p + key.len()].eq_ignore_ascii_case(key)
        {
            let mut q = p + key.len();
            while q < attrs.len() && attrs[q].is_ascii_whitespace() {
                q += 1;
            }
            if attrs.get(q) == Some(&b'=') {
                q += 1;
                while q < attrs.len() && attrs[q].is_ascii_whitespace() {
                    q += 1;
                }
                if attrs.get(q) == Some(&b'"') {
                    q += 1;
                    let start = q;
                    while q < attrs.len() && attrs[q] != b'"' {
                        q += guest_char_width(attrs, q);
                    }
                    return Some(attrs[start..q].to_vec());
                } else {
                    let start = q;
                    while q < attrs.len()
                        && !attrs[q].is_ascii_whitespace()
                        && attrs[q] != b','
                        && attrs[q] != b'>'
                    {
                        q += guest_char_width(attrs, q);
                    }
                    return Some(attrs[start..q].to_vec());
                }
            }
        }
        p += guest_char_width(attrs, p);
    }
    None
}

pub(super) fn parse_tag_color(raw: &[u8]) -> Option<u32> {
    if let Ok((rgb, _)) = read_color(raw, false) {
        return Some(rgb);
    }
    let s = std::str::from_utf8(raw.trim_ascii()).ok()?;
    let hex = s
        .strip_prefix('#')
        .or_else(|| s.strip_prefix("0x"))
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    u32::from_str_radix(hex, 16).ok().map(|v| v & 0x00FF_FFFF)
}
