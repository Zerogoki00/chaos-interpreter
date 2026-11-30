use super::expression::{variable, Value, Variables};
use super::source::{spaces, width};
use super::Frame;
use anyhow::{ensure, Context, Result};

/// Stop at an unquoted ASCII delimiter on a CP932 character boundary.
pub(super) fn unquoted(s: &[u8], mut p: usize, delimiters: &[u8]) -> usize {
    let mut quoted = false;
    let mut backslash = false;
    while p < s.len() {
        if !quoted && delimiters.contains(&s[p]) {
            break;
        }
        if s[p] == b'"' && !backslash {
            quoted = !quoted;
        }
        backslash = quoted && s[p] == b'\\';
        p += width(s, p);
    }
    p
}

pub(super) fn arguments(s: &[u8], open: usize) -> Result<(Vec<&[u8]>, usize)> {
    let start = open + 1;
    let end = unquoted(s, start, b";");
    let length = s[start..end]
        .iter()
        .rposition(|&b| b == b')')
        .context("missing call terminator")?;
    ensure!(length < 512, "call arguments exceed 511 bytes");
    let bytes = &s[start..start + length];
    let mut args = Vec::new();
    let mut p = 0;
    while p < bytes.len() {
        let next = unquoted(bytes, p, b",;");
        args.push(&bytes[p..next]);
        p = next + 1;
    }
    Ok((args, start + length + 1))
}

/// Ordinary and string parameters use separate token readers in the dispatcher.
/// Preserve the literal's quoting until a variable formal chooses its value type.
pub(super) fn argument(
    raw: Option<&[u8]>,
    string_mode: bool,
    caller: &Frame,
    locals: &[Vec<u8>],
    vars: &Variables,
) -> Option<(Vec<u8>, bool)> {
    let raw = raw?;
    let token = &raw[spaces(raw, 0)..];
    let quoted = string_mode && token.starts_with(b"\"");
    let token = if quoted {
        let tail = token.trim_ascii_end().strip_suffix(b"\"")?;
        tail.get(1..)?
    } else {
        token
    };
    if token.is_empty() {
        return None;
    }
    let local = caller
        .formals
        .iter()
        .position(|f| f.name == token)
        .and_then(|i| locals.get(i));
    let name = local.map(Vec::as_slice).unwrap_or(token);
    if variable(name) {
        if let Some(value) = vars.get(name) {
            return Some((value.token(), false));
        }
    }
    Some((name.into(), quoted && local.is_none()))
}

pub(super) fn formal_value(token: Vec<u8>, quoted: bool) -> Value {
    if token.eq_ignore_ascii_case(b"true") {
        return Value::Number(1.0);
    }
    if token.eq_ignore_ascii_case(b"false") {
        return Value::Number(0.0);
    }
    if !quoted {
        if let Some(n) = std::str::from_utf8(&token)
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
        {
            return Value::Number(n.into());
        }
    }
    Value::Text(token)
}

// Native spellings take priority over script functions, including unimplemented commands.
pub(super) fn native(name: &[u8]) -> bool {
    matches!(
        name,
        b"BezierMove"
            | b"ClearBacklog"
            | b"ClearScore"
            | b"CreateAnimation"
            | b"CreateBacklog"
            | b"CreateCamera"
            | b"CreateChoice"
            | b"CreateClipTexture"
            | b"CreateColor"
            | b"CreateCube"
            | b"CreateEffect"
            | b"CreateFrame"
            | b"CreateMask"
            | b"CreateMovie"
            | b"CreateName"
            | b"CreateProcess"
            | b"CreateScrollbar"
            | b"CreateSound"
            | b"CreateStencil"
            | b"CreateText"
            | b"CreateTexture"
            | b"CreateWindow"
            | b"CursorPosition"
            | b"DateTime"
            | b"Delete"
            | b"DeleteSaveFile"
            | b"Disable"
            | b"Draw"
            | b"DrawEffect"
            | b"DrawTransition"
            | b"Exit"
            | b"Fade"
            | b"Load"
            | b"LoadClipImage"
            | b"LoadColor"
            | b"LoadFont"
            | b"LoadImage"
            | b"LoadNPT"
            | b"LoadText"
            | b"Move"
            | b"MoveCamera"
            | b"MoveCube"
            | b"MoviePlay"
            | b"Request"
            | b"Reset"
            | b"Rotate"
            | b"Save"
            | b"SetAlias"
            | b"SetBacklog"
            | b"SetBaseTextInterval"
            | b"SetBlur"
            | b"SetChip"
            | b"SetComposite"
            | b"SetFont"
            | b"SetFov"
            | b"SetFrequency"
            | b"SetImage"
            | b"SetLoop"
            | b"SetLoopPoint"
            | b"SetNextFocus"
            | b"SetPan"
            | b"SetScrollbar"
            | b"SetShade"
            | b"SetStream"
            | b"SetTone"
            | b"SetVertex"
            | b"SetVolume"
            | b"Shake"
            | b"System"
            | b"Wait"
            | b"WaitAction"
            | b"WaitFade"
            | b"WaitKey"
            | b"WaitMove"
            | b"WaitPlay"
            | b"WaitRotate"
            | b"WaitShake"
            | b"WaitText"
            | b"WaitZoom"
            | b"WriteFile"
            | b"Zoom"
    )
}
