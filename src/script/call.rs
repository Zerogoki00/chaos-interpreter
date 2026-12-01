use super::expression::{variable, Value, Variables};
use super::source::{quoted_text, space, width};
use super::vm::Action;
use super::Frame;
use crate::scene::{ColorArgs, FadeArgs, FontArgs, Scene, TextureArgs};
use crate::vfs::display_bytes;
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
        backslash = s[p] == b'\\';
        p += width(s, p);
    }
    p
}

pub(super) fn arguments(s: &[u8], open: usize) -> Result<(&[u8], usize)> {
    let start = open + 1;
    let end = unquoted(s, start, b";");
    let length = s[start..end]
        .iter()
        .rposition(|&b| b == b')')
        .context("missing call terminator")?;
    ensure!(length < 512, "call arguments exceed 511 bytes");
    let bytes = &s[start..start + length];
    Ok((bytes, start + length + 1))
}

/// Ordinary and string parameters use separate token readers in the dispatcher.
/// Preserve the literal's quoting until a variable formal chooses its value type.
pub(super) fn argument(
    cursor: &mut &[u8],
    string_mode: bool,
    caller: &Frame,
    locals: &[Vec<u8>],
    vars: &Variables,
) -> Option<(Vec<u8>, bool)> {
    let raw = std::mem::take(cursor);
    if raw.is_empty() {
        return None;
    }
    // The command reader advances one byte even for a leading CP932 full-width space.
    let mut start = 0;
    while space(raw, start) {
        start += 1;
    }
    let token = &raw[start..];
    let quoted = string_mode && (token.starts_with(b"\"") || token.starts_with(b"\\\""));
    let null_quote = quoted
        && token
            .strip_prefix(b"\\")
            .unwrap_or(token)
            .starts_with(b"\"\"");
    let (token, rest) = if quoted {
        let (value, tail) = quoted_text(token)?;
        (value, &tail[unquoted(tail, 0, b",;")..])
    } else {
        token.split_at(unquoted(token, 0, b",;"))
    };
    *cursor = rest.get(1..).unwrap_or_default();
    if token.is_empty() {
        // An unquoted hole and an empty backslash-delimited string both supply a value.
        return (!null_quote).then_some((Vec::new(), quoted));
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

pub(super) fn dispatch_native(
    name: &[u8],
    scene: Option<&mut Scene<'_>>,
    mut token: impl FnMut(bool) -> Option<Vec<u8>>,
) -> Result<Action> {
    let required = |i: usize, value: Option<Vec<u8>>| {
        value.with_context(|| format!("missing {} argument {}", display_bytes(name), i + 1))
    };
    let integer = |i, value| -> Result<i32> {
        let value = required(i, value)?;
        std::str::from_utf8(&value)
            .ok()
            .and_then(|s| s.parse().ok())
            .with_context(|| {
                format!(
                    "{} argument {} requires an absolute integer, got {:?}",
                    display_bytes(name),
                    i + 1,
                    display_bytes(&value)
                )
            })
    };
    match name {
        b"CreateTexture" => {
            let args = TextureArgs {
                name: token(true).unwrap_or_default(),
                priority: token(false).unwrap_or_default(),
                x: token(false).unwrap_or_default(),
                y: token(false).unwrap_or_default(),
                source: required(4, token(true))?,
            };
            if let Some(scene) = scene {
                scene.create_texture(&args)?;
            }
            Ok(Action::CreateTexture(args))
        }
        b"LoadFont" => {
            let args = FontArgs {
                name: token(true).unwrap_or_default(),
                face: token(true),
                size: token(false).unwrap_or_default(),
                fill: token(false).unwrap_or_default(),
                outline: token(false).unwrap_or_default(),
                weight: token(false).unwrap_or_default(),
                direction: token(false).unwrap_or_default(),
                roster: token(true),
            };
            if let Some(scene) = scene {
                scene.load_font(&args)?;
            }
            Ok(Action::LoadFont(args))
        }
        b"Fade" => {
            let args = FadeArgs {
                target: token(true).unwrap_or_default(),
                duration: token(false),
                opacity: token(false),
                ease: token(false),
                wait: token(false),
            };
            if let Some(scene) = scene {
                scene.fade(&args)?;
            }
            Ok(Action::Fade(args))
        }
        b"CreateColor" => {
            let args = ColorArgs {
                name: token(true).unwrap_or_default(),
                priority: token(false).unwrap_or_default(),
                x: token(false).unwrap_or_default(),
                y: token(false).unwrap_or_default(),
                width: token(false).unwrap_or_default(),
                height: token(false).unwrap_or_default(),
                color: token(false).unwrap_or_default(),
            };
            if let Some(scene) = scene {
                scene.create_color(&args)?;
            }
            Ok(Action::CreateColor(args))
        }
        b"CreateSound" => {
            let name = token(true).unwrap_or_default();
            let category = token(false).unwrap_or_default();
            let path = token(true).unwrap_or_default();
            if let Some(scene) = scene {
                scene.create_sound(&name, &category, &path)?;
            }
            Ok(Action::CreateSound {
                name,
                category,
                path,
            })
        }
        b"Request" => {
            let target = token(true).unwrap_or_default();
            let verb = token(true);
            if let Some(scene) = scene {
                scene.request(&target, verb.as_deref())?;
            }
            Ok(Action::Request {
                target,
                verb: verb.unwrap_or_default(),
            })
        }
        b"SetVolume" => {
            let target = required(0, token(true))?;
            let duration_ms = integer(1, token(false))?;
            let volume = integer(2, token(false))?;
            let ease = token(false);
            if let Some(scene) = scene {
                scene.set_volume(&target, duration_ms, volume, ease.as_deref());
            }
            Ok(Action::SetVolume {
                target,
                duration_ms,
                volume,
                ease,
            })
        }
        b"SetAlias" => {
            let target = token(true).unwrap_or_default();
            let alias = token(true);
            if let Some(scene) = scene {
                scene.set_alias(&target, alias.as_deref())?;
            }
            Ok(Action::SetAlias {
                target,
                alias: alias.unwrap_or_default(),
            })
        }
        b"SetLoopPoint" => {
            let target = required(0, token(true))?;
            let start_ms = integer(1, token(false))?;
            let end_ms = integer(2, token(false))?;
            if let Some(scene) = scene {
                scene.set_loop_point(&target, start_ms, end_ms)?;
            }
            Ok(Action::SetLoopPoint {
                target,
                start_ms,
                end_ms,
            })
        }
        _ => {
            let modes = command_modes(name)
                .with_context(|| format!("native handler {} is pending", display_bytes(name)))?;
            let args = modes
                .iter()
                .map(|&mode| token(mode).unwrap_or_default())
                .collect();
            Ok(Action::Command {
                name: name.into(),
                args,
            })
        }
    }
}

// True selects the native string reader for this operand.
fn command_modes(name: &[u8]) -> Option<&'static [bool]> {
    Some(match name {
        b"Move" | b"Zoom" => &[true, false, false, false, false, false],
        b"DrawTransition" => &[true, false, false, false, false, false, true, false],
        b"LoadImage" => &[true, true],
        b"CreateMovie" => &[true, false, false, false, false, false, true],
        b"CreateMask" => &[true, false, false, false, true, false],
        b"CreateChoice" | b"CreateName" | b"Delete" => &[true],
        b"CreateProcess" => &[true, false, false, false, true],
        b"SetNextFocus" => &[true, true, false],
        b"SetLoop" => &[true, false],
        b"ClearScore" | b"Wait" | b"WaitKey" => &[false],
        _ => return None,
    })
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
