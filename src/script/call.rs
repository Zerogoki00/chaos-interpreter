use super::expression::{variable, Value, Variables};
use super::source::{quoted_text, space, width};
use super::vm::Action;
use super::Frame;
use crate::scene::{ColorArgs, FadeArgs, FontArgs, TextureArgs};
use crate::vfs::display_bytes;
use anyhow::{Context, Result};

/// Unique identifier for each of the 81 native NSS command spellings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommandId {
    BezierMove,
    ClearBacklog,
    ClearScore,
    CreateAnimation,
    CreateBacklog,
    CreateCamera,
    CreateChoice,
    CreateClipTexture,
    CreateColor,
    CreateCube,
    CreateEffect,
    CreateFrame,
    CreateMask,
    CreateMovie,
    CreateName,
    CreateProcess,
    CreateScrollbar,
    CreateSound,
    CreateStencil,
    CreateText,
    CreateTexture,
    CreateWindow,
    CursorPosition,
    DateTime,
    Delete,
    DeleteSaveFile,
    Disable,
    Draw,
    DrawEffect,
    DrawTransition,
    Exit,
    Fade,
    Load,
    LoadClipImage,
    LoadColor,
    LoadFont,
    LoadImage,
    LoadNPT,
    LoadText,
    Move,
    MoveCamera,
    MoveCube,
    MoviePlay,
    Request,
    Reset,
    Rotate,
    Save,
    SetAlias,
    SetBacklog,
    SetBaseTextInterval,
    SetBlur,
    SetChip,
    SetComposite,
    SetFont,
    SetFov,
    SetFrequency,
    SetImage,
    SetLoop,
    SetLoopPoint,
    SetNextFocus,
    SetPan,
    SetScrollbar,
    SetShade,
    SetStream,
    SetTone,
    SetVertex,
    SetVolume,
    Shake,
    System,
    Wait,
    WaitAction,
    WaitFade,
    WaitKey,
    WaitMove,
    WaitPlay,
    WaitRotate,
    WaitShake,
    WaitText,
    WaitZoom,
    WriteFile,
    Zoom,
}

/// Operand tokenization and qualification mode for a native command parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgMode {
    /// Ordinary mode (`0x410E60` mode `0`): unquoted split, substitutes formals and variables.
    Ordinary,
    /// String mode (`0x410E60` mode `1`): honors quotes, substitutes formals and variables.
    String,
    /// String mode plus `process.qualify()` (`0x45DA50`) for scene object names and selectors.
    Target,
    /// Output-variable mode (`0x410E60` mode `0x90`): substitutes formals, preserves `$`/`#` names.
    OutVar,
    /// Custom `BezierMove` point-list scanner (`0x40C5A6`): toggles grouping on `()` / `{}`.
    PointList,
}

/// Implementation status of a native command spelling in the unified table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandStatus {
    Implemented,
    Pending,
}

/// Declarative specification for one native NSS command spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub id: CommandId,
    pub name: &'static [u8],
    pub args: &'static [ArgMode],
    pub status: CommandStatus,
}

use ArgMode::{Ordinary as O, OutVar as V, PointList as P, String as S, Target as T};
use CommandStatus::Implemented as Impl;

/// All 81 native NSS command spellings, sorted strictly in ASCII byte order for binary search.
/// Operand modes and target qualifications are verified against `../nss_analysis/04_builtin_commands.md`
/// and the native `0x410E60` / `0x45DA50` call sites.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        id: CommandId::BezierMove,
        name: b"BezierMove",
        args: &[T, O, P, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::ClearBacklog,
        name: b"ClearBacklog",
        args: &[],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::ClearScore,
        name: b"ClearScore",
        args: &[O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateAnimation,
        name: b"CreateAnimation",
        args: &[T, O, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateBacklog,
        name: b"CreateBacklog",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateCamera,
        name: b"CreateCamera",
        args: &[T, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateChoice,
        name: b"CreateChoice",
        args: &[T],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateClipTexture,
        name: b"CreateClipTexture",
        args: &[T, O, O, O, O, O, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateColor,
        name: b"CreateColor",
        args: &[T, O, O, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateCube,
        name: b"CreateCube",
        args: &[T, O, S, S, S, S, S, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateEffect,
        name: b"CreateEffect",
        args: &[T, O, O, O, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateFrame,
        name: b"CreateFrame",
        args: &[T, O, O, O, S, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateMask,
        name: b"CreateMask",
        args: &[T, O, O, O, S, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateMovie,
        name: b"CreateMovie",
        args: &[T, O, O, O, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateName,
        name: b"CreateName",
        args: &[T],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateProcess,
        name: b"CreateProcess",
        args: &[T, O, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateScrollbar,
        name: b"CreateScrollbar",
        args: &[T, O, O, O, O, O, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateSound,
        name: b"CreateSound",
        args: &[T, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateStencil,
        name: b"CreateStencil",
        args: &[T, O, O, O, S, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateText,
        name: b"CreateText",
        args: &[T, O, O, O, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateTexture,
        name: b"CreateTexture",
        args: &[T, O, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CreateWindow,
        name: b"CreateWindow",
        args: &[T, O, O, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::CursorPosition,
        name: b"CursorPosition",
        args: &[V, V],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::DateTime,
        name: b"DateTime",
        args: &[V, V, V, V, V, V],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Delete,
        name: b"Delete",
        args: &[T],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::DeleteSaveFile,
        name: b"DeleteSaveFile",
        args: &[O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Disable,
        name: b"Disable",
        args: &[T],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Draw,
        name: b"Draw",
        args: &[],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::DrawEffect,
        name: b"DrawEffect",
        args: &[T, O, S, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::DrawTransition,
        name: b"DrawTransition",
        args: &[T, O, O, O, O, O, S, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Exit,
        name: b"Exit",
        args: &[],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Fade,
        name: b"Fade",
        args: &[T, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Load,
        name: b"Load",
        args: &[O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::LoadClipImage,
        name: b"LoadClipImage",
        args: &[T, O, O, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::LoadColor,
        name: b"LoadColor",
        args: &[T, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::LoadFont,
        name: b"LoadFont",
        args: &[T, S, O, O, O, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::LoadImage,
        name: b"LoadImage",
        args: &[T, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::LoadNPT,
        name: b"LoadNPT",
        args: &[S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::LoadText,
        name: b"LoadText",
        args: &[S, S, S, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Move,
        name: b"Move",
        args: &[T, O, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::MoveCamera,
        name: b"MoveCamera",
        args: &[T, O, O, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::MoveCube,
        name: b"MoveCube",
        args: &[T, O, O, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::MoviePlay,
        name: b"MoviePlay",
        args: &[S, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Request,
        name: b"Request",
        args: &[T, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Reset,
        name: b"Reset",
        args: &[],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Rotate,
        name: b"Rotate",
        args: &[T, O, O, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Save,
        name: b"Save",
        args: &[O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetAlias,
        name: b"SetAlias",
        args: &[T, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetBacklog,
        name: b"SetBacklog",
        args: &[S, S, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetBaseTextInterval,
        name: b"SetBaseTextInterval",
        args: &[O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetBlur,
        name: b"SetBlur",
        args: &[T, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetChip,
        name: b"SetChip",
        args: &[T, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetComposite,
        name: b"SetComposite",
        args: &[T, O, O, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetFont,
        name: b"SetFont",
        args: &[S, O, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetFov,
        name: b"SetFov",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetFrequency,
        name: b"SetFrequency",
        args: &[T, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetImage,
        name: b"SetImage",
        args: &[T, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetLoop,
        name: b"SetLoop",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetLoopPoint,
        name: b"SetLoopPoint",
        args: &[T, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetNextFocus,
        name: b"SetNextFocus",
        args: &[T, T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetPan,
        name: b"SetPan",
        args: &[T, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetScrollbar,
        name: b"SetScrollbar",
        args: &[T, T],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetShade,
        name: b"SetShade",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetStream,
        name: b"SetStream",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetTone,
        name: b"SetTone",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetVertex,
        name: b"SetVertex",
        args: &[T, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::SetVolume,
        name: b"SetVolume",
        args: &[T, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Shake,
        name: b"Shake",
        args: &[T, O, O, O, O, O, O, O, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::System,
        name: b"System",
        args: &[S, S, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Wait,
        name: b"Wait",
        args: &[O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::WaitAction,
        name: b"WaitAction",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::WaitFade,
        name: b"WaitFade",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::WaitKey,
        name: b"WaitKey",
        args: &[O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::WaitMove,
        name: b"WaitMove",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::WaitPlay,
        name: b"WaitPlay",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::WaitRotate,
        name: b"WaitRotate",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::WaitShake,
        name: b"WaitShake",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::WaitText,
        name: b"WaitText",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::WaitZoom,
        name: b"WaitZoom",
        args: &[T, O],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::WriteFile,
        name: b"WriteFile",
        args: &[S, S],
        status: Impl,
    },
    CommandSpec {
        id: CommandId::Zoom,
        name: b"Zoom",
        args: &[T, O, O, O, O, O],
        status: Impl,
    },
];

/// Binary-search the native command table by exact case-sensitive guest spelling.
pub fn lookup_command(name: &[u8]) -> Option<&'static CommandSpec> {
    COMMANDS
        .binary_search_by_key(&name, |spec| spec.name)
        .ok()
        .map(|index| &COMMANDS[index])
}

/// Bound positional command arguments, preserving omitted (`None`) vs empty (`Some(b"")`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundArgs {
    slots: Vec<Option<Vec<u8>>>,
}

impl BoundArgs {
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&[u8]> {
        self.slots.get(index).and_then(|slot| slot.as_deref())
    }

    pub fn get_or_empty(&self, index: usize) -> &[u8] {
        self.get(index).unwrap_or_default()
    }

    pub fn slots(&self) -> &[Option<Vec<u8>>] {
        &self.slots
    }

    pub(super) fn required(&self, command: &[u8], index: usize) -> Result<&[u8]> {
        self.get(index)
            .with_context(|| format!("missing {} argument {}", display_bytes(command), index + 1))
    }

    /// Native `sub_412060` (`0x412060`): true iff non-empty and every byte is ASCII `'0'..='9'`, `'+'`, or `'-'`.
    pub(super) fn native_digits_int(&self, index: usize) -> Option<i32> {
        let value = self.get(index)?;
        if value.is_empty()
            || !value
                .iter()
                .all(|&b| b.is_ascii_digit() || b == b'+' || b == b'-')
        {
            return None;
        }
        Some(crate::scene::decimal(value))
    }

    pub(super) fn to_vec_bytes(&self) -> Vec<Vec<u8>> {
        self.slots
            .iter()
            .map(|slot| slot.clone().unwrap_or_default())
            .collect()
    }
}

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
    // Native `sub_410D80` copied into a fixed 512-byte stack buffer (failing silently on
    // overflow), which the installed Russian translation exceeds on 548-byte `LoadFont` rosters
    // in `nss/sys_save.nss` and `nss/sys_load.nss`. Slicing directly avoids truncating or failing.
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
    argument_with_mode(cursor, string_mode, true, caller, locals, vars)
}

fn argument_with_mode(
    cursor: &mut &[u8],
    string_mode: bool,
    expand_vars: bool,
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
    if expand_vars && variable(name) {
        if let Some(value) = vars.get(name) {
            return Some((value.token(), false));
        }
    }
    Some((name.into(), quoted && local.is_none()))
}

fn point_list_argument(cursor: &mut &[u8]) -> Option<Vec<u8>> {
    let raw = std::mem::take(cursor);
    if raw.is_empty() {
        return None;
    }
    // Native BezierMove (0x40C5A6): toggle grouping on parentheses/braces before splitting on ','.
    let mut grouped = false;
    let mut p = 0;
    while p < raw.len() {
        match raw[p] {
            b'(' | b')' | b'{' | b'}' => grouped = !grouped,
            b',' if !grouped => {
                *cursor = &raw[p + 1..];
                return Some(raw[..p].trim_ascii().to_vec());
            }
            _ => {}
        }
        p += width(raw, p);
    }
    Some(raw.trim_ascii().to_vec())
}

/// Bind every declared operand of `spec` according to its `ArgMode`.
pub(super) fn bind_command(
    spec: &CommandSpec,
    cursor: &mut &[u8],
    caller: &Frame,
    locals: &[Vec<u8>],
    vars: &Variables,
    mut qualify: impl FnMut(Vec<u8>) -> Vec<u8>,
) -> BoundArgs {
    let slots = spec
        .args
        .iter()
        .map(|&mode| match mode {
            ArgMode::Ordinary => {
                argument_with_mode(cursor, false, true, caller, locals, vars).map(|(v, _)| v)
            }
            ArgMode::String => {
                argument_with_mode(cursor, true, true, caller, locals, vars).map(|(v, _)| v)
            }
            ArgMode::Target => argument_with_mode(cursor, true, true, caller, locals, vars)
                .map(|(v, _)| qualify(v)),
            ArgMode::OutVar => {
                argument_with_mode(cursor, false, false, caller, locals, vars).map(|(v, _)| v)
            }
            ArgMode::PointList => point_list_argument(cursor),
        })
        .collect();
    BoundArgs { slots }
}

/// Build the inspectable `Action` representation from bound native command arguments.
pub(super) fn build_action(spec: &CommandSpec, args: &BoundArgs) -> Result<Action> {
    let name = spec.name;
    Ok(match spec.id {
        CommandId::CreateTexture => Action::CreateTexture(TextureArgs {
            name: args.get_or_empty(0).to_vec(),
            priority: args.get_or_empty(1).to_vec(),
            x: args.get_or_empty(2).to_vec(),
            y: args.get_or_empty(3).to_vec(),
            source: args.required(name, 4)?.to_vec(),
        }),
        CommandId::LoadFont => Action::LoadFont(FontArgs {
            name: args.get_or_empty(0).to_vec(),
            face: args.get(1).map(Vec::from),
            size: args.get_or_empty(2).to_vec(),
            fill: args.get_or_empty(3).to_vec(),
            outline: args.get_or_empty(4).to_vec(),
            weight: args.get_or_empty(5).to_vec(),
            direction: args.get_or_empty(6).to_vec(),
            roster: args.get(7).map(Vec::from),
        }),
        CommandId::Fade => Action::Fade(FadeArgs {
            target: args.get_or_empty(0).to_vec(),
            duration: args.get(1).map(Vec::from),
            opacity: args.get(2).map(Vec::from),
            ease: args.get(3).map(Vec::from),
            wait: args.get(4).map(Vec::from),
        }),
        CommandId::CreateColor => Action::CreateColor(ColorArgs {
            name: args.get_or_empty(0).to_vec(),
            priority: args.get_or_empty(1).to_vec(),
            x: args.get_or_empty(2).to_vec(),
            y: args.get_or_empty(3).to_vec(),
            width: args.get_or_empty(4).to_vec(),
            height: args.get_or_empty(5).to_vec(),
            color: args.get_or_empty(6).to_vec(),
        }),
        CommandId::CreateSound => Action::CreateSound {
            name: args.get_or_empty(0).to_vec(),
            category: args.get_or_empty(1).to_vec(),
            path: args.get_or_empty(2).to_vec(),
        },
        CommandId::Request => Action::Request {
            target: args.get_or_empty(0).to_vec(),
            verb: args.get_or_empty(1).to_vec(),
        },
        CommandId::SetVolume => {
            // Native `0x40ED30`: validates arg 2 via `0x412060` (`native_digits_int`) and silently
            // skips the command if invalid (e.g. `"200&"` in `ch08_166_妄想トリガー３８■.nss:1011`).
            // Omitted arg 3 evaluates as `""` (`0`), while relative `@...` volume operands
            // (`0x460A80`) fall through to `Action::Command` for live resolution in `commands.rs`.
            let raw_vol = args.get_or_empty(2);
            if let (Some(target), Some(duration_ms)) = (args.get(0), args.native_digits_int(1)) {
                if !raw_vol.starts_with(b"@") {
                    return Ok(Action::SetVolume {
                        target: target.to_vec(),
                        duration_ms,
                        volume: crate::scene::decimal(raw_vol),
                        ease: args.get(3).map(Vec::from),
                    });
                }
            }
            Action::Command {
                name: name.to_vec(),
                args: args.to_vec_bytes(),
            }
        }
        CommandId::SetAlias => Action::SetAlias {
            target: args.get_or_empty(0).to_vec(),
            alias: args.get_or_empty(1).to_vec(),
        },
        CommandId::SetLoopPoint => {
            // Native `0x40F070`: validates args 2 and 3 via `0x412060` and silently skips if invalid.
            if let (Some(target), Some(start_ms), Some(end_ms)) = (
                args.get(0),
                args.native_digits_int(1),
                args.native_digits_int(2),
            ) {
                Action::SetLoopPoint {
                    target: target.to_vec(),
                    start_ms,
                    end_ms,
                }
            } else {
                Action::Command {
                    name: name.to_vec(),
                    args: args.to_vec_bytes(),
                }
            }
        }
        _ => Action::Command {
            name: name.to_vec(),
            args: args.to_vec_bytes(),
        },
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::{Formal, Kind};
    use std::collections::HashSet;

    fn test_frame(formals: Vec<Formal>) -> Frame {
        Frame {
            kind: Kind::Function,
            name: b"Test".to_vec(),
            body: 0,
            begin: 0,
            end: 0,
            formals,
            skips: Vec::new(),
            labels: Vec::new(),
        }
    }

    #[test]
    fn command_table_has_all_81_sorted_unique_entries() {
        assert_eq!(COMMANDS.len(), 81);
        for pair in COMMANDS.windows(2) {
            assert!(
                pair[0].name < pair[1].name,
                "COMMANDS out of order: {:?} >= {:?}",
                display_bytes(pair[0].name),
                display_bytes(pair[1].name)
            );
        }
        let ids: HashSet<_> = COMMANDS.iter().map(|spec| spec.id).collect();
        assert_eq!(ids.len(), 81);
        for spec in COMMANDS {
            assert_eq!(lookup_command(spec.name), Some(spec));
        }
        assert_eq!(lookup_command(b"NotACommand"), None);
        assert_eq!(lookup_command(b"fade"), None);
        let implemented = COMMANDS
            .iter()
            .filter(|spec| spec.status == CommandStatus::Implemented)
            .count();
        let pending = COMMANDS
            .iter()
            .filter(|spec| spec.status == CommandStatus::Pending)
            .count();
        assert_eq!((implemented, pending), (81, 0));
    }

    #[test]
    fn bind_command_handles_target_outvar_pointlist_and_omitted_vs_empty() -> Result<()> {
        let mut vars = Variables::default();
        vars.set(b"$year", Value::Number(2026.0))?;
        vars.set(b"#month", Value::Number(12.0))?;
        let frame = test_frame(vec![
            Formal {
                quoted: false,
                name: b"outY".to_vec(),
            },
            Formal {
                quoted: true,
                name: b"src".to_vec(),
            },
        ]);
        let locals = vec![b"$year".to_vec(), b"sprite".to_vec()];
        let qualify = |name: Vec<u8>| {
            if name.is_empty() || name.starts_with(b"@") {
                name
            } else {
                [b"proc/".as_slice(), &name].concat()
            }
        };

        // ArgMode::OutVar substitutes formals (`outY` -> `$year`) but preserves `$`/`#` variable names.
        let date_spec = lookup_command(b"DateTime").unwrap();
        let mut cursor = b"outY, #month, $day".as_slice();
        let bound = bind_command(date_spec, &mut cursor, &frame, &locals, &vars, qualify);
        assert_eq!(bound.get(0), Some(b"$year".as_slice()));
        assert_eq!(bound.get(1), Some(b"#month".as_slice()));
        assert_eq!(bound.get(2), Some(b"$day".as_slice()));
        assert_eq!(bound.get(3), None);
        assert_eq!(bound.get(4), None);
        assert_eq!(bound.get(5), None);

        // ArgMode::Target applies string mode + process qualification, skipping aliases and empty slots.
        let focus_spec = lookup_command(b"SetNextFocus").unwrap();
        let mut cursor = b"\"src\", \"@global\", DOWN".as_slice();
        let bound = bind_command(focus_spec, &mut cursor, &frame, &locals, &vars, qualify);
        assert_eq!(bound.get(0), Some(b"proc/sprite".as_slice()));
        assert_eq!(bound.get(1), Some(b"@global".as_slice()));
        assert_eq!(bound.get(2), Some(b"DOWN".as_slice()));

        // Omitted trailing slots (`None`) remain distinct from explicit empty holes (`Some(b"")`).
        let font_spec = lookup_command(b"LoadFont").unwrap();
        let mut cursor = b"\"f\", , 20, WHITE".as_slice();
        let bound = bind_command(font_spec, &mut cursor, &frame, &locals, &vars, qualify);
        assert_eq!(bound.get(0), Some(b"proc/f".as_slice()));
        assert_eq!(bound.get(1), Some(b"".as_slice()));
        assert_eq!(bound.get(2), Some(b"20".as_slice()));
        assert_eq!(bound.get(3), Some(b"WHITE".as_slice()));
        assert_eq!(bound.get(4), None);
        assert_eq!(bound.get(7), None);

        // ArgMode::PointList keeps grouped commas inside `()` and `{}` together.
        let bezier_spec = lookup_command(b"BezierMove").unwrap();
        let mut cursor =
            b"\"hero\", 500, (@0,@0){@0,@-50}{@0,@-20}(@0,@0), DxlAuto, true".as_slice();
        let bound = bind_command(bezier_spec, &mut cursor, &frame, &locals, &vars, qualify);
        assert_eq!(bound.get(0), Some(b"proc/hero".as_slice()));
        assert_eq!(bound.get(1), Some(b"500".as_slice()));
        assert_eq!(
            bound.get(2),
            Some(b"(@0,@0){@0,@-50}{@0,@-20}(@0,@0)".as_slice())
        );
        assert_eq!(bound.get(3), Some(b"DxlAuto".as_slice()));
        assert_eq!(bound.get(4), Some(b"true".as_slice()));
        Ok(())
    }
}
