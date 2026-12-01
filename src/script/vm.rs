mod chapter;
mod scheduler;
mod select;

use super::call::{argument, arguments, dispatch_native, formal_value, native, unquoted};
use super::expression::{assign, test_condition, variable};
pub use super::expression::{Value, Variables};
use super::source::{closing_brace, comment, space, spaces, width};
use super::{Frame, FrameId, Kind, ScriptContext, ScriptFile};
use crate::scene::{ColorArgs, FadeArgs, FontArgs, Scene, TextureArgs};
use crate::sound::Sounds;
use crate::vfs::{display_bytes, Vfs};
use anyhow::{bail, ensure, Context, Result};
use chapter::{Chapter, Sources};
use scheduler::{Process, Wait};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

#[derive(Debug, PartialEq)]
pub enum Action {
    Assign(Vec<u8>, Value),
    Branch(bool),
    Call(FrameId),
    CallChapter(FrameId),
    CallScene(FrameId),
    Return,
    Skip,
    Command {
        name: Vec<u8>,
        args: Vec<Vec<u8>>,
    },
    Select,
    SelectedCase(Vec<u8>),
    CreateColor(ColorArgs),
    CreateTexture(TextureArgs),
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
    chapter: Chapter,
    prefix: Option<Rc<[u8]>>,
    // The native frame has one saved while condition and one closing brace.
    active_loop: Option<(usize, usize)>,
    case_exit: Option<(usize, usize)>,
    selecting: Option<(select::Selection, Vec<u8>)>,
}

impl Activation {
    fn new(id: FrameId, pc: usize, chapter: Chapter, prefix: Option<Rc<[u8]>>) -> Self {
        Self {
            id,
            pc,
            chapter,
            prefix,
            active_loop: None,
            case_exit: None,
            selecting: None,
        }
    }
}

pub struct Vm<'a> {
    sources: Sources,
    vfs: Option<&'a Vfs>,
    processes: Vec<Process>,
    locals: HashMap<(u64, FrameId), Vec<Vec<u8>>>,
    running: usize,
    next_process: usize,
    now_ms: u64,
    pointer_position: Option<(i32, i32)>,
    scene: Option<Scene<'a>>,
    pub variables: Variables,
}

impl<'a> Vm<'a> {
    /// Inspect script execution, leaving a decoded host call at its source PC.
    pub fn new(context: &'a ScriptContext) -> Self {
        let id = context.entry;
        let (sources, chapter) = Sources::new(context);
        Self {
            sources,
            vfs: None,
            processes: vec![Process::new(None, id, context.frame(id).body, chapter)],
            running: 0,
            locals: HashMap::new(),
            next_process: 0,
            now_ms: 0,
            pointer_position: None,
            scene: None,
            variables: Variables::default(),
        }
    }

    /// Execute supported host calls against assets from the mounted game.
    pub fn with_vfs(context: &'a ScriptContext, vfs: &'a Vfs) -> Self {
        Self {
            vfs: Some(vfs),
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
        self.processes[0].stack.last().map(|a| (a.id, a.pc))
    }

    /// Resolve any source location emitted by this VM, including returned chapters.
    pub fn file(&self, id: FrameId) -> &ScriptFile {
        &self.sources.files[id.slot]
    }

    pub fn frame(&self, id: FrameId) -> &Frame {
        &self.file(id).frames[id.frame]
    }

    pub fn step(&mut self) -> Result<Option<Step>> {
        self.apply_process_events()?;
        self.wake_ready();
        let count = self.processes.len();
        let Some(running) = (0..count)
            .map(|i| (self.next_process + i) % count)
            .find(|&i| self.processes[i].runnable())
        else {
            return Ok(None);
        };
        self.running = running;
        if let Some(scene) = &mut self.scene {
            scene.use_manager(
                self.processes[running]
                    .stack
                    .last()
                    .unwrap()
                    .chapter
                    .instance,
            );
        }
        let result = self.step_current();
        if let Some(scene) = &mut self.scene {
            scene.use_manager(
                self.processes[0]
                    .stack
                    .last()
                    .map_or(0, |a| a.chapter.instance),
            );
        }
        let result = result?;
        self.apply_process_events()?;
        self.next_process = (running + 1) % self.processes.len();
        Ok(Some(result))
    }

    fn step_current(&mut self) -> Result<Step> {
        let process = &mut self.processes[self.running];
        let top = process.stack.last_mut().unwrap();
        let id = top.id;
        let file = Arc::clone(&self.sources.files[id.slot]);
        let frame = &file.frames[id.frame];
        let s = &file.bytes[..=frame.end];
        let pc = loop {
            let p = top.pc;
            if let Some((selection, _)) = &top.selecting {
                if p >= selection.close {
                    top.pc = selection.pc;
                    top.selecting = None;
                    continue;
                }
            }
            if let Some((case_end, resume)) = top.case_exit {
                if p >= case_end {
                    top.case_exit = None;
                    top.pc = resume;
                    continue;
                }
            }
            if let Some((condition, end)) = top.active_loop {
                if p >= end {
                    top.pc = condition;
                    top.active_loop = None;
                    continue;
                }
            }
            if p >= frame.end {
                self.return_frame()?;
                return Ok(Step {
                    frame: id,
                    pc: frame.end,
                    action: Action::Return,
                });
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
        let action = self.dispatch(id, frame, pc, s).with_context(|| {
            format!(
                "{} / {} at byte {pc}",
                display_bytes(&file.path),
                display_bytes(&frame.name)
            )
        })?;
        Ok(Step {
            frame: id,
            pc,
            action,
        })
    }

    fn dispatch(&mut self, id: FrameId, frame: &Frame, pc: usize, s: &[u8]) -> Result<Action> {
        let process = &mut self.processes[self.running];
        let top = process.stack.last_mut().unwrap();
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
            let (name, value) = assign(&statement, &mut self.variables)?;
            top.pc = next;
            return Ok(Action::Assign(name, value));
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
                let taken = test_condition(&expr, &mut self.variables)?;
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
            b"begin:" => {
                top.pc = end;
                if process.initializing && process.stack.len() == 1 && frame.begin == end {
                    process.initializing = false;
                    process.wait = Some(Wait::Start);
                }
                Ok(Action::Skip)
            }
            b"select" => {
                let selection = select::selection(s, pc, next)?;
                process.wait = Some(Wait::Choice(selection));
                if let (Some(point), Some(scene)) = (self.pointer_position, self.scene.as_mut()) {
                    scene.pointer(Some(point));
                }
                Ok(Action::Select)
            }
            b"case" => {
                let locals = self
                    .locals
                    .get(&(top.chapter.instance, id))
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let case = select::case(s, next, frame, process, locals, &self.variables)?;
                let top = process.stack.last_mut().unwrap();
                if top
                    .selecting
                    .as_ref()
                    .is_some_and(|(_, choice)| *choice == case.name)
                {
                    let (selection, _) = top.selecting.take().unwrap();
                    top.case_exit = Some((case.close, selection.close + 1));
                    top.pc = case.body + 1;
                    Ok(Action::SelectedCase(case.name))
                } else {
                    top.pc = case.close + 1;
                    Ok(Action::Skip)
                }
            }
            b"else" => {
                top.pc = skip_else(s, next)?;
                Ok(Action::Skip)
            }
            b"return" => {
                self.return_frame()?;
                Ok(Action::Return)
            }
            b"call_chapter" | b"call_scene" => self.enter_chapter_or_scene(name, s, next),
            b"break" => {
                let (_, end) = top
                    .active_loop
                    .take()
                    .context("break outside a supported while")?;
                top.pc = end + 1;
                Ok(Action::Branch(false))
            }
            _ if s.get(next) == Some(&b'(') => self.call(id, frame, name, s, next),
            _ => bail!("unsupported NSS statement {:?}", display_bytes(name)),
        }
    }

    fn call(
        &mut self,
        caller: FrameId,
        source: &Frame,
        name: &[u8],
        s: &[u8],
        open: usize,
    ) -> Result<Action> {
        let (mut args, end) = arguments(s, open)?;
        let process = &self.processes[self.running];
        let active = process.stack.last().unwrap();
        let chapter = active.chapter;
        let locals = self
            .locals
            .get(&(chapter.instance, caller))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut resolve =
            |string_mode, vars: &Variables| argument(&mut args, string_mode, source, locals, vars);
        let resume = end + usize::from(s.get(end) == Some(&b';'));
        if native(name) {
            let mut index = 0;
            let action = dispatch_native(name, self.scene.as_mut(), |string_mode| {
                let value = resolve(string_mode, &self.variables).map(|(value, _)| {
                    let is_target = index == 0
                        && !matches!(name, b"Wait" | b"WaitKey" | b"ClearScore")
                        || index == 1 && name == b"SetNextFocus";
                    if is_target {
                        process.qualify(value)
                    } else {
                        value
                    }
                });
                index += 1;
                value
            })?;
            if let Some(scene) = &mut self.scene {
                if let Action::Command { name, args } = &action {
                    match name.as_slice() {
                        b"ClearScore" => self.variables.clear_score(&args[0]),
                        b"Wait" | b"WaitKey" => {}
                        // The native handler advances without registering an object
                        // when it cannot find the requested cut or function.
                        b"CreateProcess"
                            if self.sources.process_frame(chapter, &args[4]).is_none() => {}
                        _ => scene.execute_command(name, args)?,
                    }
                }
                self.finish_command(&action, resume);
            }
            return Ok(action);
        }
        let target = chapter
            .slots()
            .find_map(|slot| {
                self.sources.files[slot]
                    .frames
                    .iter()
                    .enumerate()
                    .find_map(|(frame, f)| {
                        let id = FrameId { slot, frame };
                        (f.kind == Kind::Function
                            && f.name == name
                            && !self.processes.iter().any(|p| p.busy(chapter, id, f.end)))
                        .then_some(id)
                    })
            })
            .with_context(|| format!("unresolved or busy function {:?}", display_bytes(name)))?;
        let callee = &self.sources.files[target.slot].frames[target.frame];
        // Binding is sequential. Check slot capacity before any of the global
        // formals can change a value used by a later argument in this call.
        self.variables
            .check_slots(callee.formals.iter().map(|f| f.name.as_slice()))?;
        let mut bound = self
            .locals
            .get(&(chapter.instance, target))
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
        self.locals.insert((chapter.instance, target), bound);
        let process = &mut self.processes[self.running];
        let caller = process.stack.last_mut().unwrap();
        caller.pc = resume;
        let activation = Activation::new(target, callee.body, chapter, caller.prefix.clone());
        process.stack.push(activation);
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
