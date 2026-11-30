use super::source::{closing_brace, comment, space, spaces, width};
use super::{Formal, Frame, Kind, Label};
use anyhow::{bail, ensure, Context, Result};

const KEYWORDS: &[(&[u8], Kind)] = &[
    (b"chapter", Kind::Chapter),
    (b"scene", Kind::Scene),
    (b"cut", Kind::Cut),
    (b"function", Kind::Function),
];

fn live_bytes(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())]
}

fn find_byte(s: &[u8], p: usize, byte: u8) -> Result<usize> {
    s[p..]
        .iter()
        .position(|&b| b == byte)
        .map(|i| p + i)
        .with_context(|| format!("missing {:?} after byte {p}", char::from(byte)))
}

pub(super) fn includes(bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    let s = live_bytes(bytes);
    let mut result = Vec::new();
    let mut quoted = false;
    let mut p = 0;
    while p < s.len() {
        if !quoted {
            if let Some(end) = comment(s, p) {
                p = end;
                continue;
            }
            if s[p..].starts_with(b"#include") {
                let open = spaces(s, p + 8);
                ensure!(
                    s.get(open) == Some(&b'"'),
                    "missing include quote at byte {open}"
                );
                let close = find_byte(s, open + 1, b'"')?;
                ensure!(
                    close - open - 1 < 260,
                    "include path too long at byte {open}"
                );
                result.push(s[open + 1..close].into());
                p = close + 1;
                continue;
            }
        }
        if s[p] == b'"' {
            quoted = !quoted;
        }
        p += 1;
    }
    Ok(result)
}

fn next_declaration(s: &[u8], mut p: usize, limit: usize) -> Option<(usize, Kind, usize)> {
    let mut quoted = false;
    while p < limit {
        if !quoted {
            if let Some(end) = comment(s, p) {
                p = end;
                continue;
            }
            // The native matcher is entered from the preceding whitespace byte.
            if p > 0 && (space(s, p - 1) || (p >= 2 && s[p - 2..p] == [0x81, 0x40])) {
                for &(keyword, kind) in KEYWORDS {
                    if s[p..].starts_with(keyword) && space(s, p + keyword.len()) {
                        return Some((p, kind, p + keyword.len()));
                    }
                }
            }
        }
        if s[p] == b'"' {
            quoted = !quoted;
        }
        p += 1;
    }
    None
}

fn formals(s: &[u8], mut p: usize) -> Result<(Vec<Formal>, usize)> {
    let mut args = Vec::new();
    loop {
        p = spaces(s, p);
        if let Some(end) = comment(s, p) {
            p = end;
            continue;
        }
        if s.get(p) == Some(&b')') {
            return Ok((args, p + 1));
        }
        ensure!(
            p < s.len() && args.len() < 16,
            "invalid formal list at byte {p}"
        );
        let quoted = s[p] == b'"';
        p += usize::from(quoted);
        let start = p;
        while p < s.len() && !matches!(s[p], b')' | b',') && !(quoted && s[p] == b'"') {
            p += 1;
        }
        ensure!(p - start <= 64, "formal name too long at byte {start}");
        args.push(Formal {
            quoted,
            name: s[start..p].into(),
        });
        if quoted && s.get(p) == Some(&b'"') {
            p = spaces(s, p + 1);
        }
        match s.get(p) {
            Some(b',') => p += 1,
            Some(b')') => return Ok((args, p + 1)),
            _ => bail!("unterminated formal list at byte {p}"),
        }
    }
}

fn declaration(s: &[u8], kind: Kind, after_keyword: usize) -> Result<(Frame, usize)> {
    let start = spaces(s, after_keyword);
    let mut p = start;
    while p < s.len() && !space(s, p) && s[p] != b'{' && !(kind == Kind::Function && s[p] == b'(') {
        p += width(s, p);
    }
    ensure!(
        p > start && p - start <= 256,
        "invalid declaration name at byte {start}"
    );
    let name = s[start..p].into();
    let args = if kind == Kind::Function {
        let open = find_byte(s, p, b'(')?;
        let (args, end) = formals(s, open + 1)?;
        p = end;
        args
    } else {
        Vec::new()
    };
    let open = find_byte(s, p, b'{')?;
    let close = closing_brace(s, open)?;
    let mut frame = Frame::new(kind, open + 1, close);
    frame.name = name;
    frame.formals = args;
    // This particular native search also sees text inside comments and strings.
    if let Some(i) = s[open..close]
        .windows(6)
        .enumerate()
        .find_map(|(i, w)| (w == b"begin:" && space(s, open + i + 6)).then_some(i))
    {
        frame.begin = open + i + 6;
    }
    let mut pos = open + 1;
    while let Some((start, _, _)) = next_declaration(s, pos, close.saturating_sub(9)) {
        let end = closing_brace(s, start)?;
        ensure!(
            end < close,
            "nested declaration at byte {start} crosses its parent"
        );
        ensure!(frame.skips.len() < 1024, "skip table full at byte {start}");
        frame.skips.push((start, end));
        pos = end + 1;
    }
    Ok((frame, close))
}

/// Build a fresh slot in native allocation order. The original re-enters the
/// file scanner at each nested declaration, including the remaining file suffix.
pub fn index_file(bytes: &[u8], root_slot: bool) -> Result<Vec<Frame>> {
    enum Work {
        Declarations(usize),
        Dialogue(usize),
    }
    let s = live_bytes(bytes);
    let mut frames = Vec::new();
    let mut work = vec![Work::Declarations(0)];
    while let Some(job) = work.pop() {
        match job {
            Work::Declarations(from) => {
                let Some((_, kind, after)) = next_declaration(s, from, s.len()) else {
                    continue;
                };
                if kind == Kind::Chapter && !root_slot {
                    work.push(Work::Declarations(after));
                    continue;
                }
                let (frame, close) = declaration(s, kind, after)?;
                work.push(Work::Declarations(close + 1));
                work.push(Work::Dialogue(frames.len()));
                work.extend(
                    frame
                        .skips
                        .iter()
                        .rev()
                        .map(|&(start, _)| Work::Declarations(start)),
                );
                frames.push(frame);
            }
            Work::Dialogue(id) => dialogue(s, &mut frames, id)?,
        }
    }
    Ok(frames)
}

fn tag(s: &[u8], p: usize, name: &[u8]) -> bool {
    s.get(p..p + name.len())
        .is_some_and(|b| b.eq_ignore_ascii_case(name))
}

fn inline(s: &[u8], start: usize, frames: &mut Vec<Frame>) -> Result<usize> {
    let mut open = start;
    loop {
        let close = closing_brace(s, open)?;
        let mut next = close + 1;
        while matches!(s.get(next), Some(b'\r' | b'\n')) {
            next += 1;
        }
        if s.get(next) != Some(&b'{') {
            frames.push(Frame::new(Kind::Inline, start + 1, close));
            return Ok(close + 1);
        }
        open = next;
    }
}

fn token_end(s: &[u8], mut p: usize, delim: u8) -> usize {
    while p < s.len() && s[p] != delim && !space(s, p) {
        p += 1;
    }
    p
}

fn pre(s: &[u8], frames: &mut Vec<Frame>, id: usize, start: usize, close: usize) -> Result<usize> {
    let box_start = spaces(s, start + 4);
    let mut p = token_end(s, box_start, b'>');
    let box_name = &s[box_start..p];
    let skip = frames[id].skips.len();
    ensure!(skip < 1024, "skip table full at byte {start}");
    let mut nested_tag = false;
    while p < close {
        if tag(s, p, b"/pre>") {
            p += 5;
            frames[id].skips.push((start, p));
            return Ok(p);
        }
        if s[p] != b'[' {
            p = comment(s, p).unwrap_or_else(|| p + width(s, p));
            continue;
        }
        let name = spaces(s, p + 1);
        p = token_end(s, name, b']');
        let text_id = &s[name..p];
        if s.get(p) == Some(&b']') {
            p += 1;
        }
        // A full-width space belongs to the displayed text at this boundary.
        while matches!(s.get(p), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            p += 1;
        }
        let body = p;
        while p < close && s[p] != b'[' {
            if tag(s, p, b"/pre>") {
                if !nested_tag {
                    break;
                }
                nested_tag = false;
                p += 5;
            } else if tag(s, p, b"<pre") {
                nested_tag = !nested_tag;
                p = spaces(s, p + 4);
            } else if s[p] == b'{' {
                p = inline(s, p, frames)?;
            } else {
                p += width(s, p);
            }
        }
        frames[id].labels.push(Label {
            skip,
            box_name: box_name.into(),
            text_id: text_id.into(),
            start: body,
            end: p - 1,
        });
    }
    bail!("unclosed PRE at byte {start}")
}

fn dialogue(s: &[u8], frames: &mut Vec<Frame>, id: usize) -> Result<()> {
    let close = frames[id].end + 1;
    let mut p = frames[id].body;
    let nested = frames[id].skips.len();
    let mut next = 0;
    let mut quoted = false;
    while p < close.saturating_sub(4) {
        if next < nested && p == frames[id].skips[next].0 {
            p = frames[id].skips[next].1;
            next += 1;
        }
        if s[p] == b'"' {
            quoted = !quoted;
        }
        // PRE markup also occurs inside quoted strings in sys_config.nss.
        if tag(s, p, b"<pre") {
            p = pre(s, frames, id, p, close)?;
        } else if !quoted {
            p = comment(s, p).unwrap_or(p + 1);
        } else {
            p += 1;
        }
    }
    Ok(())
}
