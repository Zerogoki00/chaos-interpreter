use anyhow::{bail, Result};

pub(super) fn width(s: &[u8], p: usize) -> usize {
    if matches!(s[p], 0x81..=0x9f | 0xe0..=0xfc) && p + 1 < s.len() {
        2
    } else {
        1
    }
}

pub(super) fn space(s: &[u8], p: usize) -> bool {
    matches!(s.get(p), Some(b' ' | b'\t' | b'\r' | b'\n')) || s.get(p..p + 2) == Some(b"\x81\x40")
}

pub(super) fn spaces(s: &[u8], mut p: usize) -> usize {
    while space(s, p) {
        p += width(s, p);
    }
    p
}

/// Split a quoted token into its value and the bytes after its closing delimiter.
pub(super) fn quoted_text(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let (s, escaped_delimiter) = match s.strip_prefix(b"\"") {
        Some(body) => (body, false),
        None => (s.strip_prefix(b"\\\"")?, true),
    };
    let mut p = 0;
    let mut backslash = false;
    while p < s.len() {
        if escaped_delimiter && s[p] == b'\\' {
            return Some((&s[..p], s.get(p + 2..)?));
        }
        if s[p] == b'"' && !backslash {
            return Some((&s[..p], &s[p + 1..]));
        }
        backslash = s[p] == b'\\';
        p += width(s, p);
    }
    None
}

fn line_end(s: &[u8], p: usize) -> usize {
    p + s[p..]
        .iter()
        .position(|b| matches!(b, b'\r' | b'\n'))
        .unwrap_or(s.len() - p)
}

pub(super) fn comment(s: &[u8], p: usize) -> Option<usize> {
    let rest = &s[p..];
    if rest.starts_with(b"//")
        || (rest.starts_with(b".") && p > 0 && matches!(s[p - 1], b'\r' | b'\n'))
    {
        return Some(line_end(s, p));
    }
    if !rest.starts_with(b"/*") {
        return None;
    }
    let mut depth = 1;
    let mut i = p + 2;
    while i < s.len() {
        if s[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if s[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                break;
            }
        } else {
            i += 1;
        }
    }
    Some(i)
}

/// Return the matching right brace. An ASCII backslash and the trail byte
/// of a CP932 character ending in 0x5c have different effects on quotes.
pub(super) fn closing_brace(s: &[u8], open: usize) -> Result<usize> {
    let mut depth = 0;
    let mut quoted = false;
    let mut backslash = false;
    let mut p = open;
    while p < s.len() {
        if !quoted {
            if let Some(end) = comment(s, p) {
                p = end;
                backslash = false;
                continue;
            }
        }
        match s[p] {
            b'"' if !backslash => quoted = !quoted,
            b'{' if !quoted => depth += 1,
            b'}' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return Ok(p);
                }
            }
            _ => {}
        }
        backslash = s[p] == b'\\';
        p += width(s, p);
    }
    bail!("unclosed brace at byte {open}")
}
