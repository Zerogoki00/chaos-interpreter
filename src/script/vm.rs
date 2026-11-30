use super::call::{argument, arguments, dispatch_native, formal_value, native, unquoted};
use super::expression::{evaluate, variable};
pub use super::expression::{Value, Variables};
use super::source::{closing_brace, comment, space, spaces, width};
use super::{FrameId, Kind, ScriptContext};
use crate::scene::{ColorArgs, FadeArgs, FontArgs, Scene};
use crate::sound::Sounds;
use crate::vfs::{display_bytes, Vfs};
use anyhow::{bail, ensure, Context, Result};
use std::collections::HashMap;

#[derive(Debug, PartialEq)]
pub enum Action {
    Assign(Vec<u8>, Value),
    Branch(bool),
    Call(FrameId),
    Return,
    Skip,
    CreateColor(ColorArgs),
    Fade(FadeArgs),
    LoadFont(FontArgs),
    CreateSound {
        name: Vec<u8>,
        category: Vec<u8>,
        path: Vec<u8>,
    },
    Request {
        target: Vec<u8>,
        verb: Vec<u8>,
    },
    SetVolume {
        target: Vec<u8>,
        duration_ms: i32,
        volume: i32,
        ease: Option<Vec<u8>>,
    },
    SetAlias {
        target: Vec<u8>,
        alias: Vec<u8>,
    },
    SetLoopPoint {
        target: Vec<u8>,
        start_ms: i32,
        end_ms: i32,
    },
}

#[derive(Debug)]
pub struct Step {
    pub frame: FrameId,
    pub pc: usize,
    pub action: Action,
}

struct Activation {
    id: FrameId,
    pc: usize,
    // The native frame has one saved while condition and one closing brace.
    active_loop: Option<(usize, usize)>,
}

pub struct Vm<'a> {
    context: &'a ScriptContext,
    stack: Vec<Activation>,
    locals: HashMap<FrameId, Vec<Vec<u8>>>,
    scene: Option<Scene<'a>>,
    pub variables: Variables,
}

impl<'a> Vm<'a> {
    /// Inspect script execution, leaving a decoded host call at its source PC.
    pub fn new(context: &'a ScriptContext) -> Self {
        let id = context.entry;
        let entry = Activation {
            id,
            pc: context.frame(id).body,
            active_loop: None,
        };
        Self {
            context,
            stack: vec![entry],
            locals: HashMap::new(),
            scene: None,
            variables: Variables::default(),
        }
    }

    /// Execute supported host calls against assets from the mounted game.
    pub fn with_vfs(context: &'a ScriptContext, vfs: &'a Vfs) -> Self {
        Self {
            scene: Some(Scene::new(vfs)),
            ..Self::new(context)
        }
    }

    pub fn scene(&self) -> Option<&Scene<'a>> {
        self.scene.as_ref()
    }

    pub fn sounds(&self) -> Option<&Sounds<'a>> {
        self.scene().map(Scene::sounds)
    }

    pub fn position(&self) -> Option<(FrameId, usize)> {
        self.stack.last().map(|a| (a.id, a.pc))
    }

    pub fn step(&mut self) -> Result<Option<Step>> {
        let Some(top) = self.stack.last_mut() else {
            return Ok(None);
        };
        let id = top.id;
        let file = &self.context.files[id.slot];
        let frame = &file.frames[id.frame];
        let s = &file.bytes[..=frame.end];
        let pc = loop {
            let p = top.pc;
            if let Some((condition, end)) = top.active_loop {
                if p >= end {
                    top.pc = condition;
                    top.active_loop = None;
                    continue;
                }
            }
            if p >= frame.end {
                self.stack.pop();
                return Ok(Some(Step {
                    frame: id,
                    pc: frame.end,
                    action: Action::Return,
                }));
            }
            let next = spaces(s, p);
            if next != p {
                top.pc = next;
                continue;
            }
            if let Some(end) = comment(s, p) {
                top.pc = end;
                continue;
            }
            if matches!(s[p], b'{' | b'}' | b';') {
                top.pc += 1;
                continue;
            }
            break p;
        };
        let action = self.dispatch(id, pc, s).with_context(|| {
            format!(
                "{} / {} at byte {pc}",
                display_bytes(&file.path),
                display_bytes(&frame.name)
            )
        })?;
        Ok(Some(Step {
            frame: id,
            pc,
            action,
        }))
    }

    fn dispatch(&mut self, id: FrameId, pc: usize, s: &[u8]) -> Result<Action> {
        let frame = self.context.frame(id);
        let top = self.stack.last_mut().unwrap();
        if let Some(&(start, end)) = frame.skips.iter().find(|(start, _)| *start == pc) {
            ensure!(
                !s[start..].starts_with(b"<"),
                "dialogue selection needs a text handler"
            );
            top.pc = end;
            return Ok(Action::Skip);
        }
        if variable(&s[pc..]) {
            let (statement, next) = statement(s, pc);
            let pos = statement
                .iter()
                .position(|&b| b == b'=')
                .context("expected a variable assignment")?;
            let name = &statement[..pos];
            ensure!(
                name.len() > 1 && !name.iter().any(|c| b"=<>()+-*/%.!".contains(c)),
                "unsupported assignment {:?}",
                display_bytes(&statement)
            );
            let value = evaluate(&statement[pos + 1..], &self.variables)?;
            self.variables.set(name, value.clone())?;
            top.pc = next;
            return Ok(Action::Assign(name.into(), value));
        }
        let mut end = pc;
        while end < s.len() && !space(s, end) && !b"();{}".contains(&s[end]) {
            end += width(s, end);
        }
        let name = &s[pc..end];
        let next = spaces(s, end);
        match name {
            b"if" | b"while" => {
                let (expr, body) = condition(s, next)?;
                let close = closing_brace(s, body)?;
                let taken = evaluate(&expr, &self.variables)?.number()? as i32 != 0;
                top.pc = if taken { body + 1 } else { close + 1 };
                if name == b"while" {
                    top.active_loop = taken.then_some((pc, close));
                } else if !taken {
                    if let Some(other) = after_else(s, close + 1) {
                        top.pc = other;
                    }
                }
                Ok(Action::Branch(taken))
            }
            b"else" => {
                top.pc = skip_else(s, next)?;
                Ok(Action::Skip)
            }
            b"return" => {
                self.stack.pop();
                Ok(Action::Return)
            }
            b"break" => {
                let (_, end) = top
                    .active_loop
                    .take()
                    .context("break outside a supported while")?;
                top.pc = end + 1;
                Ok(Action::Branch(false))
            }
            _ if s.get(next) == Some(&b'(') => self.call(id, name, s, next),
            _ => bail!("unsupported NSS statement {:?}", display_bytes(name)),
        }
    }

    fn call(&mut self, caller: FrameId, name: &[u8], s: &[u8], open: usize) -> Result<Action> {
        let (mut args, end) = arguments(s, open)?;
        let source = self.context.frame(caller);
        let locals = self
            .locals
            .get(&caller)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut resolve =
            |string_mode, vars: &Variables| argument(&mut args, string_mode, source, locals, vars);
        let resume = end + usize::from(s.get(end) == Some(&b';'));
        if native(name) {
            let action = dispatch_native(name, self.scene.as_mut(), |string_mode| {
                resolve(string_mode, &self.variables).map(|(value, _)| value)
            })?;
            if self.scene.is_some() {
                self.stack.last_mut().unwrap().pc = resume;
            }
            return Ok(action);
        }
        let target = self
            .context
            .files
            .iter()
            .enumerate()
            .find_map(|(slot, file)| {
                file.frames.iter().enumerate().find_map(|(frame, f)| {
                    let id = FrameId { slot, frame };
                    (f.kind == Kind::Function
                        && f.name == name
                        && !self.stack.iter().any(|a| a.id == id))
                    .then_some(id)
                })
            })
            .with_context(|| format!("unresolved or busy function {:?}", display_bytes(name)))?;
        let callee = self.context.frame(target);
        // Binding is sequential. Check slot capacity before any of the global
        // formals can change a value used by a later argument in this call.
        self.variables.check_formal_slots(&callee.formals)?;
        let mut bound = self
            .locals
            .get(&target)
            .cloned()
            .unwrap_or_else(|| vec![Vec::new(); callee.formals.len()]);
        for (i, formal) in callee.formals.iter().enumerate() {
            let global = variable(&formal.name);
            let token = resolve(formal.quoted || global, &self.variables);
            if global {
                let value = if let Some((token, quoted)) = token {
                    bound[i] = formal.name.clone();
                    formal_value(token, quoted)
                } else {
                    Value::Text(Vec::new())
                };
                self.variables.set(&formal.name, value)?;
            } else if let Some((token, _)) = token {
                bound[i] = token;
            }
        }
        self.locals.insert(target, bound);
        self.stack.last_mut().unwrap().pc = resume;
        self.stack.push(Activation {
            id: target,
            pc: callee.body,
            active_loop: None,
        });
        Ok(Action::Call(target))
    }
}

fn statement(s: &[u8], start: usize) -> (Vec<u8>, usize) {
    let end = unquoted(s, start, b";{\n");
    let mut bytes = Vec::new();
    let mut quoted = false;
    let mut backslash = false;
    let mut p = start;
    while p < end {
        let len = width(s, p);
        if s[p] == b'"' && !backslash {
            quoted = !quoted;
        }
        if quoted || !space(s, p) {
            bytes.extend_from_slice(&s[p..p + len]);
        }
        backslash = quoted && s[p] == b'\\';
        p += len;
    }
    (
        bytes,
        end + usize::from(matches!(s.get(end), Some(b';' | b'\n'))),
    )
}

fn trivia(s: &[u8], mut p: usize) -> usize {
    loop {
        p = spaces(s, p);
        match comment(s, p) {
            Some(end) => p = end,
            None => return p,
        }
    }
}

fn condition(s: &[u8], p: usize) -> Result<(Vec<u8>, usize)> {
    ensure!(
        s.get(p) == Some(&b'('),
        "expected a parenthesized condition"
    );
    let (expr, next) = statement(s, p);
    let open = trivia(s, next);
    ensure!(
        s.get(open) == Some(&b'{'),
        "expected a braced conditional or loop"
    );
    Ok((expr, open))
}

fn after_else(s: &[u8], p: usize) -> Option<usize> {
    let start = trivia(s, p);
    let rest = s.get(start..)?.strip_prefix(b"else")?;
    (rest.starts_with(b"{") || space(s, start + 4)).then(|| trivia(s, start + 4))
}

fn skip_else(s: &[u8], mut p: usize) -> Result<usize> {
    loop {
        let open = if s[p..].starts_with(b"if") {
            condition(s, spaces(s, p + 2))?.1
        } else {
            p
        };
        ensure!(s.get(open) == Some(&b'{'), "expected a braced else");
        let end = closing_brace(s, open)? + 1;
        match after_else(s, end) {
            Some(next) => p = next,
            None => return Ok(end),
        }
    }
}
