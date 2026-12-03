use super::super::call::{argument, arguments, bind_command, build_action, formal_value, unquoted};
use super::super::expression::{evaluate_statement, test_condition, variable};
use super::super::source::{closing_brace, comment, space, spaces, width};
use super::context::Activation;
use super::read_text::script_basename;
use super::scheduler::Wait;
use super::select;
use super::{
    Action, CommandStatus, Frame, FrameId, Kind, Step, Value, Variables, Vm, VmEvalContext,
};
use crate::scene::SceneScope;
use crate::vfs::display_bytes;
use anyhow::{bail, ensure, Context, Result};
use std::sync::Arc;

impl Vm {
    pub(super) fn step_current(&mut self) -> Result<Step> {
        let sync_frame_id = {
            let ctx = self.active_ctx_mut();
            if ctx.scene.is_some()
                && !ctx.is_overlay
                && ctx.running == 0
                && ctx.needs_present_process_sync
            {
                ctx.needs_present_process_sync = false;
                ctx.processes[0].stack.last().map(|top| top.id)
            } else {
                None
            }
        };
        if let Some(top_id) = sync_frame_id {
            let frame = &self.sources.files[top_id.slot].frames[top_id.frame];
            if frame.kind != Kind::Inline {
                let _ = self
                    .variables
                    .set(b"$SYSTEM_present_process", Value::Text(frame.name.clone()));
            }
        }
        let (id, file, is_overlay, running) = {
            let ctx = self.active_ctx();
            let top = ctx.processes[ctx.running].stack.last().unwrap();
            (
                top.id,
                Arc::clone(&self.sources.files[top.id.slot]),
                ctx.is_overlay,
                ctx.running,
            )
        };
        let frame = &file.frames[id.frame];
        let s = &file.bytes[..=frame.end];
        let pc = loop {
            let p = {
                let ctx = self.active_ctx_mut();
                let top = ctx.processes[ctx.running].stack.last_mut().unwrap();
                let p = top.pc;
                if let Some((selection, _)) = &top.selecting {
                    if p >= selection.close {
                        let sel = *selection;
                        top.pc = sel.pc;
                        top.selecting = Some((sel, None));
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
                p
            };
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
                let ctx = self.active_ctx_mut();
                ctx.processes[ctx.running].stack.last_mut().unwrap().pc = next;
                continue;
            }
            if let Some(end) = comment(s, p) {
                let ctx = self.active_ctx_mut();
                ctx.processes[ctx.running].stack.last_mut().unwrap().pc = end;
                continue;
            }
            if matches!(s[p], b'{' | b'}' | b';') {
                let ctx = self.active_ctx_mut();
                ctx.processes[ctx.running].stack.last_mut().unwrap().pc += 1;
                continue;
            }
            break p;
        };
        // Track foreground read progress per script file (`0x45C410:64` -> `0x45DB10`) in normal
        // gameplay mode and cancel skip on unread lines unless `$SYSTEM_skip_absolute` is set.
        if !is_overlay
            && running == 0
            && matches!(frame.kind, Kind::Chapter | Kind::Scene | Kind::Function)
        {
            let base = script_basename(&file.path);
            let was_read = self.read_text.visit(base, &file.bytes, pc);
            if !was_read && self.system.skip != 0 && !self.system.skip_absolute {
                self.system.skip = 0;
                let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
            }
        }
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
        if let Some((skip_idx, &(start, end))) = frame
            .skips
            .iter()
            .enumerate()
            .find(|(_, (start, _))| *start == pc)
        {
            if s[start..].starts_with(b"<") {
                if let Some(label) = frame.labels.iter().find(|l| l.skip == skip_idx) {
                    let _ = self.variables.set(
                        b"$SYSTEM_present_preprocess",
                        Value::Text(label.box_name.clone()),
                    );
                    let mut text_ref = Vec::with_capacity(1 + label.text_id.len());
                    text_ref.push(b'@');
                    text_ref.extend_from_slice(&label.text_id);
                    let _ = self
                        .variables
                        .set(b"$SYSTEM_present_text", Value::Text(text_ref));
                }
            }
            let ctx = self.active_ctx_mut();
            ctx.processes[ctx.running].stack.last_mut().unwrap().pc = end;
            return Ok(Action::Skip);
        }
        // Native `0x45C410` triggers the expression/assignment evaluator on `$`, `#`, `(`, `+`, `-`.
        if matches!(s.get(pc), Some(b'$' | b'#' | b'(' | b'+' | b'-')) {
            let (stmt, next) = statement(s, pc);
            let (result, system_writes) = {
                let ctx_state = self.overlay.as_ref().unwrap_or(&self.gameplay);
                let top = ctx_state.processes[ctx_state.running].stack.last().unwrap();
                let ctx = VmEvalContext {
                    scene: ctx_state.scene.as_ref(),
                    host: self.host.as_ref(),
                    backlog: &self.backlog,
                    scope: SceneScope::new(top.chapter.instance, top.prefix.as_deref()),
                    file_path: &self.sources.files[id.slot].path,
                };
                evaluate_statement(&stmt, &mut self.variables, &ctx)?
            };
            self.apply_system_hooks(&system_writes);
            let ctx_state = self.active_ctx_mut();
            ctx_state.processes[ctx_state.running]
                .stack
                .last_mut()
                .unwrap()
                .pc = next;
            return Ok(match result {
                Some((name, value)) => Action::Assign(name, value),
                None => Action::Skip,
            });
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
                let (taken, system_writes) = {
                    let ctx_state = self.overlay.as_ref().unwrap_or(&self.gameplay);
                    let top = ctx_state.processes[ctx_state.running].stack.last().unwrap();
                    let ctx = VmEvalContext {
                        scene: ctx_state.scene.as_ref(),
                        host: self.host.as_ref(),
                        backlog: &self.backlog,
                        scope: SceneScope::new(top.chapter.instance, top.prefix.as_deref()),
                        file_path: &self.sources.files[id.slot].path,
                    };
                    test_condition(&expr, &mut self.variables, &ctx)?
                };
                self.apply_system_hooks(&system_writes);
                let ctx_state = self.active_ctx_mut();
                let top = ctx_state.processes[ctx_state.running]
                    .stack
                    .last_mut()
                    .unwrap();
                top.pc = if taken { body + 1 } else { close + 1 };
                if name == b"while" {
                    top.active_loop = taken.then_some((pc, close));
                    if !taken
                        && top
                            .selecting
                            .as_ref()
                            .is_some_and(|(s, _)| pc < s.pc && close > s.close)
                    {
                        top.selecting = None;
                    }
                } else if !taken {
                    if let Some(other) = after_else(s, close + 1) {
                        top.pc = other;
                    }
                }
                Ok(Action::Branch(taken))
            }
            b"begin:" => {
                let ctx_state = self.active_ctx_mut();
                let process = &mut ctx_state.processes[ctx_state.running];
                process.stack.last_mut().unwrap().pc = end;
                if process.initializing && process.stack.len() == 1 && frame.begin == end {
                    process.initializing = false;
                    process.wait = Some(Wait::Start);
                    let oid = process.object_id;
                    if let (Some(oid), Some(scene)) = (oid, &mut ctx_state.scene) {
                        scene.set_process_active(oid, false);
                    }
                }
                Ok(Action::Skip)
            }
            b"select" => {
                let selection = select::selection(s, pc, next)?;
                let already_entered = {
                    let ctx_state = self.active_ctx();
                    let top = ctx_state.processes[ctx_state.running].stack.last().unwrap();
                    top.selecting.as_ref().is_some_and(|(sel, _)| sel.pc == pc)
                };
                if !already_entered {
                    // Native `0x464FE0:116-147`: first entry records the select span and enters
                    // the body immediately without blocking so pre-case code executes first.
                    let ctx_state = self.active_ctx_mut();
                    let top = ctx_state.processes[ctx_state.running]
                        .stack
                        .last_mut()
                        .unwrap();
                    top.selecting = Some((selection, None));
                    top.pc = selection.body + 1;
                    return Ok(Action::Select);
                }
                // Re-entry after looping at `}` (`0x464FE0:149-181`): block waiting for choice
                // confirmation or a `$SYSTEM_*`/input wake event.
                {
                    let ctx_state = self.active_ctx_mut();
                    ctx_state.processes[ctx_state.running].wait = Some(Wait::Choice(selection));
                }
                let managers = self.choice_managers();
                let pointer = self.active_ctx().pointer_position;
                let (scene, host) = self.active_scene_and_host_mut();
                if let Some(scene) = scene {
                    if let Some(point) = pointer {
                        scene.pointer_in(&managers, Some(point), host.audio_mut());
                    } else {
                        scene.clear_inactive_focus(&managers);
                    }
                }
                Ok(Action::Select)
            }
            b"case" => {
                let (case, matched) = {
                    let ctx_state = self.active_ctx();
                    let process = &ctx_state.processes[ctx_state.running];
                    let top = process.stack.last().unwrap();
                    let manager = top.chapter.instance;
                    let locals = ctx_state
                        .locals
                        .get(&(manager, id))
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let case = select::case(s, next, frame, process, locals, &self.variables)?;
                    let matched = top
                        .selecting
                        .as_ref()
                        .and_then(|(_, choice)| choice.as_deref())
                        .is_some_and(|choice| match ctx_state.scene.as_ref() {
                            Some(scene) => scene.target_matches_choice(manager, choice, &case.name),
                            None => choice == case.name.as_slice(),
                        });
                    (case, matched)
                };
                let ctx_state = self.active_ctx_mut();
                let top = ctx_state.processes[ctx_state.running]
                    .stack
                    .last_mut()
                    .unwrap();
                if matched {
                    // Native `0x4657B0`: matching a case clears the active select and enters its
                    // body; subsequent cases skip while trailing statements inside select run.
                    top.selecting = None;
                    top.pc = case.body + 1;
                    Ok(Action::SelectedCase(case.name))
                } else {
                    top.pc = case.close + 1;
                    Ok(Action::Skip)
                }
            }
            b"else" => {
                let target = skip_else(s, next)?;
                let ctx_state = self.active_ctx_mut();
                ctx_state.processes[ctx_state.running]
                    .stack
                    .last_mut()
                    .unwrap()
                    .pc = target;
                Ok(Action::Skip)
            }
            b"return" => {
                self.return_frame()?;
                Ok(Action::Return)
            }
            b"call_chapter" | b"call_scene" => self.enter_chapter_or_scene(name, s, next),
            b"break" => {
                let ctx_state = self.active_ctx_mut();
                let top = ctx_state.processes[ctx_state.running]
                    .stack
                    .last_mut()
                    .unwrap();
                // Native `0x464BF0` exits whichever active while/select starts later,
                // and advances past `break` as a no-op when neither is active (`sys_close.nss:78`).
                let select_span = top.selecting.as_ref().map(|(s, _)| (s.pc, s.close));
                let close = match (select_span, top.active_loop) {
                    (Some((select_pc, select_close)), Some((loop_pc, _)))
                        if select_pc > loop_pc =>
                    {
                        top.selecting = None;
                        Some(select_close)
                    }
                    (Some((_, select_close)), None) => {
                        top.selecting = None;
                        Some(select_close)
                    }
                    (_, Some((_, loop_end))) => {
                        top.active_loop = None;
                        Some(loop_end)
                    }
                    (None, None) => None,
                };
                top.pc = close.map_or(end, |c| c + 1);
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
        let resume = end + usize::from(s.get(end) == Some(&b';'));
        if let Some(spec) = super::lookup_command(name) {
            ensure!(
                spec.status == CommandStatus::Implemented,
                "native handler {} is pending",
                display_bytes(spec.name)
            );
            let (bound, chapter, prefix, has_scene) = {
                let ctx_state = self.active_ctx();
                let process = &ctx_state.processes[ctx_state.running];
                let active = process.stack.last().unwrap();
                let chapter = active.chapter;
                let locals = ctx_state
                    .locals
                    .get(&(chapter.instance, caller))
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let bound =
                    bind_command(spec, &mut args, source, locals, &self.variables, |value| {
                        process.qualify(value)
                    });
                (
                    bound,
                    chapter,
                    active.prefix.clone(),
                    ctx_state.scene.is_some(),
                )
            };
            let action = build_action(spec, &bound)?;
            if has_scene {
                let scope = SceneScope::new(chapter.instance, prefix.as_deref());
                let outcome =
                    self.execute_command(spec, &action, &bound, chapter, scope, resume)?;
                self.apply_outcome(outcome, resume)?;
            }
            return Ok(action);
        }

        let (chapter, target) = {
            let ctx_state = self.active_ctx();
            let process = &ctx_state.processes[ctx_state.running];
            let active = process.stack.last().unwrap();
            let chapter = active.chapter;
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
                                && !ctx_state
                                    .processes
                                    .iter()
                                    .any(|p| p.busy(chapter, id, f.end)))
                            .then_some(id)
                        })
                })
                .with_context(|| {
                    format!("unresolved or busy function {:?}", display_bytes(name))
                })?;
            (chapter, target)
        };

        let callee_formals = self.sources.files[target.slot].frames[target.frame]
            .formals
            .clone();
        let callee_body = self.sources.files[target.slot].frames[target.frame].body;
        self.variables
            .check_slots(callee_formals.iter().map(|f| f.name.as_slice()))?;

        let caller_locals = self
            .active_ctx()
            .locals
            .get(&(chapter.instance, caller))
            .cloned()
            .unwrap_or_default();
        let mut bound = self
            .active_ctx()
            .locals
            .get(&(chapter.instance, target))
            .cloned()
            .unwrap_or_else(|| vec![Vec::new(); callee_formals.len()]);
        let mut resolve = |string_mode, vars: &Variables| {
            argument(&mut args, string_mode, source, &caller_locals, vars)
        };
        let mut system_writes = Vec::new();
        for (i, formal) in callee_formals.iter().enumerate() {
            let global = variable(&formal.name);
            let token = resolve(formal.quoted || global, &self.variables);
            if global {
                let value = if let Some((token, quoted)) = token {
                    bound[i] = formal.name.clone();
                    formal_value(token, quoted)
                } else {
                    Value::Text(Vec::new())
                };
                self.variables.set(&formal.name, value.clone())?;
                if formal
                    .name
                    .get(1..)
                    .is_some_and(|p| p.starts_with(b"SYSTEM_"))
                {
                    system_writes.push((formal.name.clone(), value));
                }
            } else if let Some((token, _)) = token {
                bound[i] = token;
            }
        }
        if !system_writes.is_empty() {
            self.apply_system_hooks(&system_writes);
        }
        let ctx_state = self.active_ctx_mut();
        ctx_state.locals.insert((chapter.instance, target), bound);
        let running = ctx_state.running;
        let process = &mut ctx_state.processes[running];
        let caller_act = process.stack.last_mut().unwrap();
        caller_act.pc = resume;
        let activation = Activation::new(target, callee_body, chapter, caller_act.prefix.clone());
        process.stack.push(activation);
        if running == 0 {
            ctx_state.needs_present_process_sync = true;
        }
        Ok(Action::Call(target))
    }
}

pub(super) fn statement(s: &[u8], start: usize) -> (Vec<u8>, usize) {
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

pub(super) fn trivia(s: &[u8], mut p: usize) -> usize {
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
