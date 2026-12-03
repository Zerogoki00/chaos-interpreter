use super::super::call::{argument, arguments, bind_command, build_action, formal_value, unquoted};
use super::super::expression::{evaluate_statement, test_condition, variable};
use super::super::source::{closing_brace, comment, space, spaces, width};
use super::context::Activation;
use super::read_text::script_basename;
use super::scheduler::{parse_duration, Wait};
use super::select;
use super::{
    Action, CommandOutcome, CommandStatus, Frame, FrameId, Kind, Step, Value, Variables, Vm,
    VmEvalContext, WaitKind,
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
            let has_scene = self.active_ctx().scene.is_some();
            let eval = {
                let ctx_state = self.overlay.as_ref().unwrap_or(&self.gameplay);
                let top = ctx_state.processes[ctx_state.running].stack.last().unwrap();
                let ctx = VmEvalContext {
                    scene: ctx_state.scene.as_ref(),
                    host: self.host.as_ref(),
                    backlog: &self.backlog,
                    scope: SceneScope::new(top.chapter.instance, top.prefix.as_deref()),
                    file_path: &self.sources.files[id.slot].path,
                };
                evaluate_statement(&stmt, &mut self.variables, &ctx)
            };
            let (result, system_writes) = match eval {
                Ok(pair) => pair,
                // Native `sub_42D1F0` -> `sub_42E900` evaluates non-expression bare tokens inside
                // a parenthesized fallback (e.g., busy or typo calls like `BusyFn(Center, 100)`
                // or `TypoFn(@bg, 500)`) to `0.0` without aborting.
                Err(_) if has_scene && s[pc] == b'(' => (None, Vec::new()),
                Err(err) => return Err(err),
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
            b"if" => {
                let (expr, after_cond) = scan_condition_expr(s, next)?;
                let body = trivia(s, after_cond);
                let is_braced = s.get(body) == Some(&b'{');
                let after_body = if is_braced {
                    closing_brace(s, body)? + 1
                } else {
                    skip_branch_body(s, body)?
                };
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
                if taken {
                    top.pc = if is_braced { body + 1 } else { body };
                } else if let Some(other) = after_else(s, after_body) {
                    top.pc = other;
                } else {
                    top.pc = after_body;
                }
                Ok(Action::Branch(taken))
            }
            b"while" => {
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
                top.active_loop = taken.then_some((pc, close));
                if !taken
                    && top
                        .selecting
                        .as_ref()
                        .is_some_and(|(s, _)| pc < s.pc && close > s.close)
                {
                    top.selecting = None;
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
            b"call_chapter" | b"call_scene" | b"call_cut" | b"call" | b"shift_scene"
            | b"shift_cut" => self.enter_control_transfer(name, s, next),
            b"wait" => {
                let (token, resume) = keyword_token(s, next);
                let has_scene = self.active_ctx().scene.is_some();
                if has_scene && !token.is_empty() && token.iter().all(u8::is_ascii_digit) {
                    let raw = parse_duration(token);
                    let mult = self.play_speed_multiplier();
                    let mut ms = if (mult - 1.0).abs() < f64::EPSILON || raw == 0 {
                        raw
                    } else {
                        ((raw as f64) / mult).floor() as u64
                    };
                    if raw > 0 && self.active_ctx().running > 0 {
                        ms = ms.max(1);
                    }
                    self.apply_outcome(CommandOutcome::Wait(WaitKind::Time { ms }), resume)?;
                } else {
                    let ctx_state = self.active_ctx_mut();
                    ctx_state.processes[ctx_state.running]
                        .stack
                        .last_mut()
                        .unwrap()
                        .pc = resume;
                }
                Ok(Action::Command {
                    name: b"wait".to_vec(),
                    args: vec![token.to_vec()],
                })
            }
            b"debugmessage" => {
                let resume = debugmessage_end(s, next);
                let ctx_state = self.active_ctx_mut();
                ctx_state.processes[ctx_state.running]
                    .stack
                    .last_mut()
                    .unwrap()
                    .pc = resume;
                Ok(Action::Skip)
            }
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
            _ if s.get(next) == Some(&b'(') => self.call(id, frame, name, pc, s, next),
            _ if self.active_ctx().scene.is_some() => {
                // Native `sub_45C410` (`0x45C605`) advances past unrecognized tokens instead of
                // aborting (e.g., stray `>` in `ch01_006_妄想トリガー１■.nss` at byte 47330).
                let step = width(s, pc).max(1);
                let ctx_state = self.active_ctx_mut();
                ctx_state.processes[ctx_state.running]
                    .stack
                    .last_mut()
                    .unwrap()
                    .pc = (pc + step).min(s.len());
                Ok(Action::Skip)
            }
            _ => bail!("unsupported NSS statement {:?}", display_bytes(name)),
        }
    }

    fn call(
        &mut self,
        caller: FrameId,
        source: &Frame,
        name: &[u8],
        pc: usize,
        s: &[u8],
        open: usize,
    ) -> Result<Action> {
        if let Some(spec) = super::lookup_command(name) {
            let (mut args, end) = arguments(s, open)?;
            let resume = end + usize::from(s.get(end) == Some(&b';'));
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

        let (chapter, target) =
            {
                let ctx_state = self.active_ctx();
                let has_scene = ctx_state.scene.is_some();
                let process = &ctx_state.processes[ctx_state.running];
                let active = process.stack.last().unwrap();
                let chapter = active.chapter;
                let mut matched_busy = false;
                let found =
                    self.sources
                        .chapter_slots(chapter)
                        .into_iter()
                        .find_map(|slot| {
                            self.sources.files[slot].frames.iter().enumerate().find_map(
                                |(frame, f)| {
                                    if f.kind != Kind::Function || f.name != name {
                                        return None;
                                    }
                                    let id = FrameId { slot, frame };
                                    if ctx_state
                                        .processes
                                        .iter()
                                        .any(|p| p.busy(chapter, id, f.end))
                                    {
                                        matched_busy = true;
                                        return None;
                                    }
                                    Some(id)
                                },
                            )
                        });
                match found {
                    Some(target) => (chapter, target),
                    None if has_scene => {
                        // Native `sub_405120` -> `sub_4107B0` + `sub_45C410:0x45C605`:
                        // - If the function exists but is busy, advance `pc` to `(` so the parenthesized
                        //   argument expression is evaluated on the next step.
                        // - If unknown (e.g. `ch10_215_ＡＡルートグッドエンド()` -> suffix
                        //   `215_ＡＡルートグッドエンド()`, or typos `Wai`/`Wati`/`CraeteBG`),
                        //   advance `pc` by one character just like `0x45C605`.
                        let next_pc = if matched_busy {
                            open
                        } else {
                            (pc + width(s, pc).max(1)).min(s.len())
                        };
                        let ctx_mut = self.active_ctx_mut();
                        ctx_mut.processes[ctx_mut.running]
                            .stack
                            .last_mut()
                            .unwrap()
                            .pc = next_pc;
                        return Ok(Action::Skip);
                    }
                    None => bail!("unresolved or busy function {:?}", display_bytes(name)),
                }
            };

        let (mut args, end) = arguments(s, open)?;
        let resume = end + usize::from(s.get(end) == Some(&b';'));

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
    // Stop at unquoted `;`, `{`, `}`, or `\n` so braced single-statement expressions without a
    // trailing semicolon (such as `boot_第十章.nss:103..120` `{$TrueEndCount+=1}`) terminate
    // cleanly before `}` without swallowing the block terminator.
    let end = unquoted(s, start, b";{}\n");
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

fn keyword_token(s: &[u8], start: usize) -> (&[u8], usize) {
    let mut end = start;
    while end < s.len() && !space(s, end) && !matches!(s[end], b';' | b'}') {
        end += width(s, end);
    }
    let resume = end + usize::from(s.get(end) == Some(&b';'));
    (&s[start..end], spaces(s, resume))
}

fn debugmessage_end(s: &[u8], start: usize) -> usize {
    let mut cur = start;
    let mut quoted = false;
    let mut backslash = false;
    while cur < s.len() {
        if !quoted {
            match s[cur] {
                b';' | b'\n' => return spaces(s, cur + 1),
                b'}' => return cur,
                _ => {}
            }
        }
        if s[cur] == b'"' && !backslash {
            quoted = !quoted;
            backslash = false;
        } else {
            backslash = quoted && s[cur] == b'\\';
        }
        cur += width(s, cur);
    }
    cur
}

fn scan_condition_expr(s: &[u8], start: usize) -> Result<(Vec<u8>, usize)> {
    ensure!(
        s.get(start) == Some(&b'('),
        "expected a parenthesized condition"
    );
    let mut p = start;
    let mut depth = 0usize;
    let mut quoted = false;
    let mut backslash = false;
    let mut expr = Vec::new();
    let mut closed = false;
    while p < s.len() {
        let len = width(s, p);
        let b = s[p];
        if b == b'"' && !backslash {
            quoted = !quoted;
            backslash = false;
        } else {
            backslash = quoted && b == b'\\';
        }
        if !quoted {
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth -= 1;
                if depth == 0 {
                    expr.push(b')');
                    p += 1;
                    closed = true;
                    break;
                }
            }
        }
        if quoted || !space(s, p) {
            expr.extend_from_slice(&s[p..p + len]);
        }
        p += len;
    }
    ensure!(closed, "unclosed condition parenthesis");
    // Native `0x42D2B0` tolerates extra trailing `)` after a balanced condition
    // (e.g. `sys_backlog.nss:65,73,82`).
    loop {
        let after_ws = spaces(s, p);
        if s.get(after_ws) == Some(&b')') {
            expr.push(b')');
            p = after_ws + 1;
        } else {
            break;
        }
    }
    // If an unparenthesized infix operator continues the condition (e.g. `(a) && (b)` or
    // `(a) < 5`), consume the rest of the expression up to `;`, `{`, or `\n` matching `0x45DD40`,
    // while ignoring comments (`//`, `/*`) and unbraced unary statements (`++`, `--`).
    let after_ws = spaces(s, p);
    let is_infix_op = match s.get(after_ws..) {
        Some(
            [b'&', b'&', ..]
            | [b'|', b'|', ..]
            | [b'=', b'=', ..]
            | [b'!', b'=', ..]
            | [b'<', b'=', ..]
            | [b'>', b'=', ..]
            | [b'<', ..]
            | [b'>', ..]
            | [b'*', ..]
            | [b'%', ..],
        ) => true,
        Some([b'+', next_b, ..]) if *next_b != b'+' => true,
        Some([b'-', next_b, ..]) if *next_b != b'-' => true,
        Some([b'/', next_b, ..]) if *next_b != b'/' && *next_b != b'*' => true,
        _ => false,
    };
    if is_infix_op {
        let (tail, next) = statement(s, after_ws);
        expr.extend_from_slice(&tail);
        p = next;
    }
    Ok((expr, p))
}

fn condition(s: &[u8], p: usize) -> Result<(Vec<u8>, usize)> {
    let (expr, next) = scan_condition_expr(s, p)?;
    let open = trivia(s, next);
    ensure!(
        s.get(open) == Some(&b'{'),
        "expected a braced conditional or loop"
    );
    Ok((expr, open))
}

fn is_if_keyword(s: &[u8], p: usize) -> bool {
    let Some(rest) = s.get(p..).and_then(|tail| tail.strip_prefix(b"if")) else {
        return false;
    };
    rest.starts_with(b"(") || space(s, p + 2)
}

fn skip_branch_body(s: &[u8], start: usize) -> Result<usize> {
    let p = trivia(s, start);
    if s.get(p) == Some(&b'{') {
        return Ok(closing_brace(s, p)? + 1);
    }
    if is_if_keyword(s, p) {
        let (_, after_cond) = scan_condition_expr(s, trivia(s, p + 2))?;
        let end = skip_branch_body(s, after_cond)?;
        if let Some(other) = after_else(s, end) {
            return skip_else(s, other);
        }
        return Ok(end);
    }
    if s.get(p..).is_some_and(|t| {
        t.strip_prefix(b"while")
            .is_some_and(|r| r.starts_with(b"(") || space(s, p + 5))
    }) {
        let (_, open) = condition(s, trivia(s, p + 5))?;
        return Ok(closing_brace(s, open)? + 1);
    }
    if s.get(p..).is_some_and(|t| {
        t.strip_prefix(b"select")
            .is_some_and(|r| r.starts_with(b"{") || space(s, p + 6))
    }) {
        let open = trivia(s, p + 6);
        if s.get(open) == Some(&b'{') {
            return Ok(closing_brace(s, open)? + 1);
        }
    }
    // Unbraced single-statement branch: scan to unquoted `;`, `\n`, or enclosing `}`.
    let mut cur = p;
    let mut quoted = false;
    let mut backslash = false;
    while cur < s.len() {
        if !quoted {
            if let Some(after_comment) = comment(s, cur) {
                cur = after_comment;
                continue;
            }
            match s[cur] {
                b';' | b'\n' => return Ok(cur + 1),
                b'}' => return Ok(cur),
                _ => {}
            }
        }
        if s[cur] == b'"' && !backslash {
            quoted = !quoted;
            backslash = false;
        } else {
            backslash = quoted && s[cur] == b'\\';
        }
        cur += width(s, cur);
    }
    Ok(cur)
}

fn after_else(s: &[u8], p: usize) -> Option<usize> {
    let start = trivia(s, p);
    let rest = s.get(start..)?.strip_prefix(b"else")?;
    (rest.starts_with(b"{") || space(s, start + 4)).then(|| trivia(s, start + 4))
}

fn skip_else(s: &[u8], mut p: usize) -> Result<usize> {
    loop {
        p = trivia(s, p);
        if is_if_keyword(s, p) {
            let (_, after_cond) = scan_condition_expr(s, trivia(s, p + 2))?;
            let end = skip_branch_body(s, after_cond)?;
            match after_else(s, end) {
                Some(next) => p = next,
                None => return Ok(end),
            }
        } else {
            return skip_branch_body(s, p);
        }
    }
}
