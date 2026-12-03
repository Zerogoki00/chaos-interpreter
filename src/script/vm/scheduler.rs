use super::read_text::script_basename;
use super::select::Selection;
use super::{Activation, Chapter, FrameId, Value, Vm};
use crate::host::HostRequest;
use crate::scene::{
    decimal, integer_token, ActionMask, ActionWaitState, ObjectId, ProcessEvent, Scene,
    ScrollbarStep, TextEvent, TextTickParams, UiInteraction,
};
use crate::script::Kind;
use crate::sound::AudioBackend;
use anyhow::{ensure, Context, Result};
use std::rc::Rc;

/// Typed suspension condition returned by native commands that pause the calling process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaitKind {
    Time {
        ms: u64,
    },
    Key {
        timeout_ms: Option<u64>,
    },
    Action {
        manager: u64,
        target: Vec<u8>,
        mask: ActionMask,
        timeout_ms: Option<u64>,
    },
    Movie,
}

/// Typed control outcome returned by every native command execution path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandOutcome {
    Continue,
    Wait(WaitKind),
    LoadSave { slot: u32, delete_after: bool },
    Reset,
    Exit,
}

pub(crate) struct Process {
    pub(crate) object_id: Option<ObjectId>,
    /// Owning `Object::Text` when this worker executes an inline `{...}` dialogue script block.
    pub(crate) inline_owner: Option<ObjectId>,
    pub(crate) prefix: Option<Rc<[u8]>>,
    pub(crate) entry: FrameId,
    pub(crate) chapter: Chapter,
    pub(crate) stack: Vec<Activation>,
    pub(crate) paused: bool,
    pub(crate) wait: Option<Wait>,
    pub(crate) initializing: bool,
}

impl Process {
    pub fn new(
        object_id: Option<ObjectId>,
        prefix: Option<Rc<[u8]>>,
        entry: FrameId,
        pc: usize,
        chapter: Chapter,
    ) -> Self {
        Self {
            object_id,
            inline_owner: None,
            prefix: prefix.clone(),
            entry,
            chapter,
            stack: vec![Activation::new(entry, pc, chapter, prefix)],
            paused: false,
            wait: None,
            initializing: false,
        }
    }

    pub fn runnable(&self) -> bool {
        !self.paused && self.wait.is_none() && !self.stack.is_empty()
    }

    pub fn busy(&self, chapter: Chapter, frame: FrameId, end: usize) -> bool {
        !matches!(self.wait, Some(Wait::Start))
            && self
                .stack
                .iter()
                .any(|a| a.chapter == chapter && a.id == frame && a.pc < end)
    }

    pub(super) fn stop(&mut self) {
        self.stack.clear();
        self.initializing = false;
        self.paused = false;
        self.wait = None;
    }

    pub(super) fn retire_chapter(&mut self, chapter: Chapter) {
        if self.chapter == chapter {
            self.stop();
            self.object_id = None;
            self.inline_owner = None;
            self.prefix = None;
        }
    }

    pub fn qualify(&self, name: Vec<u8>) -> Vec<u8> {
        match self.stack.last().and_then(|a| a.prefix.as_deref()) {
            Some(prefix) if !name.is_empty() && name[0] != b'@' => [prefix, b"/", &name].concat(),
            _ => name,
        }
    }

    fn resume(&mut self) {
        if let Some(Wait::Call { resume, .. }) = self.wait.take() {
            self.stack.last_mut().unwrap().pc = resume;
        }
    }
}

pub(crate) enum Wait {
    Call { resume: usize, on: Wake },
    Initializer(usize),
    Start,
    Choice(Selection),
}

pub(crate) enum Wake {
    Time(u64),
    Key(Option<u64>),
    Action {
        manager: u64,
        target: Vec<u8>,
        mask: ActionMask,
        timeout: Option<u64>,
    },
    Movie,
}

impl Wake {
    fn from_wait_kind(now: u64, kind: WaitKind, play_speed_mult: f64) -> Self {
        match kind {
            WaitKind::Time { ms } => Self::Time(now.saturating_add(ms)),
            WaitKind::Key { timeout_ms } => Self::Key(timeout_ms.map(|ms| now.saturating_add(ms))),
            WaitKind::Action {
                manager,
                target,
                mask,
                timeout_ms,
            } => Self::Action {
                manager,
                target,
                mask,
                timeout: timeout_ms.map(|ms| {
                    // Native `0x439A50`: `(unsigned int)((double)elapsed * sub_466A20()) >= a4`.
                    let scaled = if (play_speed_mult - 1.0).abs() < f64::EPSILON || ms == 0 {
                        ms
                    } else {
                        ((ms as f64) / play_speed_mult.max(f64::MIN_POSITIVE)).ceil() as u64
                    };
                    now.saturating_add(scaled)
                }),
            },
            WaitKind::Movie => Self::Movie,
        }
    }

    fn ready(
        &self,
        now: u64,
        skip: bool,
        play_speed_mult: f64,
        scene: &Scene,
        audio: &dyn AudioBackend,
    ) -> bool {
        match self {
            Self::Time(end) => now >= *end,
            Self::Key(end) => skip || end.is_some_and(|limit| now >= limit),
            Self::Action {
                manager,
                target,
                mask,
                timeout,
            } => {
                timeout.is_some_and(|limit| now >= limit)
                    || matches!(
                        scene.action_wait_state_scaled(
                            Some(*manager),
                            target,
                            *mask,
                            play_speed_mult,
                            audio
                        ),
                        ActionWaitState::Idle
                    )
            }
            Self::Movie => scene
                .foreground_movie
                .as_ref()
                .is_none_or(|fg| fg.is_finished()),
        }
    }

    fn deadline(
        &self,
        now: u64,
        text_params: &TextTickParams<'_>,
        scene: &Scene,
        audio: &dyn AudioBackend,
    ) -> Option<u64> {
        match self {
            Self::Time(end) => Some(*end),
            Self::Key(end) => {
                if text_params.skip != 0 {
                    Some(now)
                } else {
                    *end
                }
            }
            Self::Action {
                manager,
                target,
                mask,
                timeout,
            } => match scene.action_wait_state_scaled(
                Some(*manager),
                target,
                *mask,
                text_params.play_speed_mult,
                audio,
            ) {
                ActionWaitState::Idle => Some(now),
                ActionWaitState::Active { next_ms } => {
                    let mut best = next_ms.map(|ms| now.saturating_add(ms));
                    if mask.intersects(ActionMask::TEXT) {
                        if let Some(td) = scene.next_text_deadline(now, text_params, audio) {
                            best = Some(best.map_or(td, |cur| cur.min(td)));
                        }
                    }
                    match (best, *timeout) {
                        (Some(t), Some(limit)) => Some(t.min(limit)),
                        (Some(t), None) => Some(t),
                        (None, Some(limit)) => Some(limit),
                        (None, None) => None,
                    }
                }
            },
            Self::Movie => scene
                .foreground_movie
                .as_ref()
                .and_then(|fg| fg.next_deadline(now))
                .or(Some(now)),
        }
    }
}

pub(super) fn parse_duration(value: &[u8]) -> u64 {
    integer_token(value)
        .and_then(|ms| u64::try_from(ms).ok())
        .unwrap_or(0)
}

pub(super) fn inline_action_wait(
    manager: u64,
    target: &[u8],
    mask: ActionMask,
    wait: &[u8],
) -> CommandOutcome {
    let timeout_ms = if wait.eq_ignore_ascii_case(b"true") {
        None
    } else {
        let limit = parse_duration(wait);
        if limit == 0 {
            return CommandOutcome::Continue;
        }
        Some(limit)
    };
    CommandOutcome::Wait(WaitKind::Action {
        manager,
        target: target.to_vec(),
        mask,
        timeout_ms,
    })
}

/// Standalone `WaitAction` / `WaitPlay` / `WaitFade` / `WaitMove` / `WaitZoom` / `WaitRotate` / `WaitShake`
/// timeout parser matching native `0x40CBD0`–`0x40D410` -> `0x439A50`.
pub(super) fn standalone_action_wait(
    manager: u64,
    target: &[u8],
    mask: ActionMask,
    timeout: Option<&[u8]>,
) -> CommandOutcome {
    let unbounded = match timeout {
        None => true,
        Some(tok) => {
            tok.get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"NULL"))
                || tok.eq_ignore_ascii_case(b"TRUE")
        }
    };
    let timeout_ms = if unbounded {
        None
    } else {
        let raw = decimal(timeout.unwrap_or_default());
        if raw < 0 {
            None
        } else if raw == 0 {
            return CommandOutcome::Continue;
        } else {
            Some(raw as u64)
        }
    };
    CommandOutcome::Wait(WaitKind::Action {
        manager,
        target: target.to_vec(),
        mask,
        timeout_ms,
    })
}

impl Vm {
    pub(crate) fn text_tick_params(&self) -> TextTickParams<'_> {
        let overlay = self.is_overlay_active();
        TextTickParams {
            play_speed_mult: self.play_speed_multiplier(),
            text_speed: self.system.text_speed,
            text_interval: self.system.text_interval,
            skip: if overlay { 0 } else { self.system.skip },
            text_auto: !overlay && self.system.text_auto,
            text_auto_lock: self.system.text_auto_lock,
            auto_wait_per_character: self.system.auto_wait_per_character,
            auto_text_break_voice: self.system.auto_text_break_voice,
            click_break_voice: self.system.click_break_voice,
            voice_enable_list: &self.system.voice_enable_list,
            voice_enable_another: self.system.voice_enable_another,
            icon_pos_x: self.system.position_x_text_icon,
            icon_pos_y: self.system.position_y_text_icon,
        }
    }

    pub(crate) fn tick_texts(&mut self) -> Result<()> {
        if self.active_ctx().scene.is_none() {
            return Ok(());
        }
        let is_overlay = self.is_overlay_active();
        let active_chapter = self
            .active_ctx()
            .processes
            .first()
            .and_then(|p| p.stack.last())
            .map(|a| (a.chapter, a.id.slot));
        let skip_absolute = self.system.skip_absolute;
        let play_speed_mult = self.play_speed_multiplier();
        let mut cancel_skip = false;
        let events = {
            let params = TextTickParams {
                play_speed_mult,
                text_speed: self.system.text_speed,
                text_interval: self.system.text_interval,
                skip: if is_overlay { 0 } else { self.system.skip },
                text_auto: !is_overlay && self.system.text_auto,
                text_auto_lock: self.system.text_auto_lock,
                auto_wait_per_character: self.system.auto_wait_per_character,
                auto_text_break_voice: self.system.auto_text_break_voice,
                click_break_voice: self.system.click_break_voice,
                voice_enable_list: &self.system.voice_enable_list,
                voice_enable_another: self.system.voice_enable_another,
                icon_pos_x: self.system.position_x_text_icon,
                icon_pos_y: self.system.position_y_text_icon,
            };
            let scene = match self.overlay.as_mut() {
                Some(ov) => ov.scene.as_mut().unwrap(),
                None => self.gameplay.scene.as_mut().unwrap(),
            };
            scene.text_erase = self.system.text_erase;
            let audio = self.host.audio_mut();
            let read_text = &mut self.read_text;
            let sources = &self.sources;
            let mut check_read = |source_file: Option<&[u8]>, file_offset: usize| -> bool {
                if is_overlay {
                    return true;
                }
                let file = source_file
                    .and_then(|wanted| {
                        sources
                            .files
                            .iter()
                            .find(|f| script_basename(&f.path) == wanted)
                    })
                    .or_else(|| active_chapter.map(|(_, slot)| &sources.files[slot]));
                let Some(file) = file else {
                    return true;
                };
                let base = script_basename(&file.path);
                let was_read = read_text.visit(base, &file.bytes, file_offset);
                if !was_read && !skip_absolute && params.skip != 0 {
                    cancel_skip = true;
                    return false;
                }
                true
            };
            scene.advance_texts(params, audio, &mut check_read)?
        };
        if cancel_skip {
            self.system.skip = 0;
            let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
        }
        for event in events {
            match event {
                TextEvent::SpawnInline {
                    text_id,
                    source_slot,
                    source_file,
                    body_offset,
                } => {
                    self.spawn_inline_worker(
                        text_id,
                        source_slot,
                        source_file.as_deref(),
                        body_offset,
                    )?;
                }
                TextEvent::BacklogVoice { path, class } => {
                    if !is_overlay {
                        self.backlog.push_voice(&path, &class);
                    }
                }
                TextEvent::BacklogChar(code) => {
                    if !is_overlay {
                        self.backlog.push_char(code);
                    }
                }
                TextEvent::BacklogNewline => {
                    if !is_overlay {
                        self.backlog.push_newline();
                    }
                }
                TextEvent::LastTextClear => {
                    self.clear_last_text();
                }
                TextEvent::LastTextChar(code) => {
                    self.push_last_text_char(code);
                }
                TextEvent::ClearTextErase => {
                    self.system.text_erase = false;
                    self.set_scene_text_erase(false);
                    let _ = self
                        .variables
                        .set(b"$SYSTEM_text_erase", Value::Number(0.0));
                }
            }
        }
        if self.backlog.dirty {
            let backlog = &mut self.backlog;
            if let Some(scene) = self.gameplay.scene.as_mut() {
                scene.sync_backlog_views(backlog);
            }
        }
        Ok(())
    }

    fn spawn_inline_worker(
        &mut self,
        text_id: ObjectId,
        source_slot: Option<usize>,
        source_file: Option<&[u8]>,
        body_offset: usize,
    ) -> Result<()> {
        let (chapter_prefix, clock_ms) = {
            let ctx = self.active_ctx();
            (
                ctx.processes
                    .first()
                    .and_then(|p| p.stack.last())
                    .map(|a| (a.chapter, a.prefix.clone())),
                ctx.clock_ms,
            )
        };
        let Some((chapter, prefix)) = chapter_prefix else {
            if let Some(scene) = self.active_ctx_mut().scene.as_mut() {
                scene.complete_text_inline(text_id, clock_ms);
            }
            return Ok(());
        };
        let find_in_slot = |slot: usize| -> Option<FrameId> {
            self.sources
                .files
                .get(slot)?
                .frames
                .iter()
                .enumerate()
                .find_map(|(frame_idx, f)| {
                    (f.kind == Kind::Inline && f.body == body_offset).then_some(FrameId {
                        slot,
                        frame: frame_idx,
                    })
                })
        };
        let found = source_slot
            .and_then(find_in_slot)
            .or_else(|| {
                let wanted = source_file?;
                self.sources
                    .chapter_slots(chapter)
                    .into_iter()
                    .find(|&slot| script_basename(&self.sources.files[slot].path) == wanted)
                    .and_then(find_in_slot)
                    .or_else(|| {
                        self.sources
                            .files
                            .iter()
                            .enumerate()
                            .find_map(|(slot, f)| {
                                (script_basename(&f.path) == wanted).then_some(slot)
                            })
                            .and_then(find_in_slot)
                    })
            })
            .or_else(|| {
                self.sources
                    .chapter_slots(chapter)
                    .into_iter()
                    .find_map(find_in_slot)
            });
        let Some(entry) = found else {
            if let Some(scene) = self.active_ctx_mut().scene.as_mut() {
                scene.complete_text_inline(text_id, clock_ms);
            }
            return Ok(());
        };
        let mut worker = Process::new(None, prefix, entry, body_offset, chapter);
        worker.inline_owner = Some(text_id);
        let ctx = self.active_ctx_mut();
        if let Some(i) = ctx.processes.iter().enumerate().skip(1).find_map(|(i, p)| {
            (p.object_id.is_none() && p.inline_owner.is_none() && p.stack.is_empty()).then_some(i)
        }) {
            ctx.processes[i] = worker;
        } else {
            ctx.processes.push(worker);
        }
        Ok(())
    }

    /// Synchronize `Backlog::enabled` whenever neither `gameplay.scene` nor `overlay.scene`
    /// contains a live `Object::Backlog` view (`0x403F80` / `0x404588`).
    pub(crate) fn sync_backlog_enabled(&mut self) {
        let has_backlog = self
            .gameplay
            .scene
            .as_ref()
            .is_some_and(Scene::has_backlog_view)
            || self
                .overlay
                .as_ref()
                .and_then(|ov| ov.scene.as_ref())
                .is_some_and(Scene::has_backlog_view);
        if !has_backlog {
            self.backlog.set_enabled(false);
        }
    }

    /// Retire any inline `{...}` workers whose owning `Text` object no longer exists in the scene,
    /// and clear stale `Backlog::enabled` if the last `BacklogView` was removed or replaced.
    pub(super) fn reconcile_inline_workers(&mut self) {
        loop {
            let doomed: Vec<usize> = {
                let ctx = self.active_ctx();
                ctx.scene.as_ref().map_or_else(Vec::new, |scene| {
                    ctx.processes
                        .iter()
                        .enumerate()
                        .skip(1)
                        .filter_map(|(i, p)| {
                            let owner = p.inline_owner?;
                            scene.node(owner).is_none().then_some(i)
                        })
                        .collect()
                })
            };
            if doomed.is_empty() {
                break;
            }
            let mut external = Vec::new();
            for i in doomed {
                for ch in self.worker_external_chapters(i) {
                    if !external.contains(&ch) {
                        external.push(ch);
                    }
                }
                let ctx = self.active_ctx_mut();
                ctx.processes[i].stop();
                ctx.processes[i].inline_owner = None;
                ctx.processes[i].prefix = None;
            }
            for chapter in external {
                self.cleanup_chapter_tree(chapter);
            }
        }
        self.sync_backlog_enabled();
    }

    /// Collect any external chapters still active on worker `i`'s call stack so they can be
    /// cleaned up after detaching or resetting that worker.
    fn worker_external_chapters(&self, i: usize) -> Vec<Chapter> {
        let ctx = self.active_ctx();
        let Some(p) = ctx.processes.get(i) else {
            return Vec::new();
        };
        let base = p.chapter;
        let mut chapters = Vec::new();
        for act in p.stack.iter().rev() {
            if act.chapter != base && !chapters.contains(&act.chapter) {
                chapters.push(act.chapter);
            }
        }
        chapters
    }

    /// Wake active `Wait(ms)` (`Wake::Time`) processes and rescale bounded `WaitAction` timeouts
    /// on skip press edge (`0x466B30:20`, `0x439A50`).
    pub(super) fn wake_time_waits_for_skip(&mut self) {
        let ctx = self.active_ctx_mut();
        let now = ctx.clock_ms;
        for process in ctx.processes.iter_mut().filter(|p| !p.paused) {
            match &mut process.wait {
                Some(Wait::Call {
                    on: Wake::Time(_), ..
                }) => {
                    process.resume();
                }
                Some(Wait::Call {
                    on:
                        Wake::Action {
                            timeout: Some(limit),
                            ..
                        },
                    ..
                }) if *limit > now => {
                    let rem = limit.saturating_sub(now);
                    *limit = now.saturating_add(((rem as f64) / 32.0).ceil() as u64);
                }
                _ => {}
            }
        }
    }

    /// Wake active `Wait::Choice` processes in the active context (`SetEvent(dword_566BF0)`),
    /// re-entering the `select` body with `selected_choice = None` so pre-case checks run.
    pub(crate) fn wake_choice_waits(&mut self) {
        let ctx = self.active_ctx_mut();
        for process in ctx.processes.iter_mut().filter(|p| !p.paused) {
            if let Some(Wait::Choice(selection)) = process.wait {
                if let Some(top) = process.stack.last_mut() {
                    top.pc = selection.body + 1;
                    top.selecting = Some((selection, None));
                    process.wait = None;
                }
            }
        }
    }

    fn finish_foreground_movie(&mut self) {
        let saved_skip = {
            let (scene, host) = self.active_scene_and_host_mut();
            if let Some(scene) = scene {
                if let Some(mut fg) = scene.foreground_movie.take() {
                    fg.stop(host.audio_mut());
                    Some(fg.saved_skip)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(skip) = saved_skip {
            if !self.system.skip_lock {
                self.system.skip = skip;
                let _ = self
                    .variables
                    .set(b"$SYSTEM_skip", Value::Number(f64::from(skip)));
            }
        }
    }

    /// Advance the monotonic host clock in milliseconds and sample only the active execution context
    /// (keeping gameplay's logical clock frozen while an overlay runs, while streaming live BGM).
    pub fn advance_to(&mut self, ms: u64) -> Result<()> {
        ensure!(ms >= self.host_time_ms, "guest clock cannot move backwards");
        let dt = ms.saturating_sub(self.host_time_ms);
        self.host_time_ms = ms;
        self.host.set_guest_time_ms(ms);
        let mult = self.play_speed_multiplier();
        let text_erase = self.system.text_erase;
        let ctx_ms = {
            let ctx = self.active_ctx_mut();
            ctx.clock_ms = ctx.clock_ms.saturating_add(dt);
            ctx.clock_ms
        };
        let advance_res = {
            let (scene, host) = self.active_scene_and_host_mut();
            if let Some(scene) = scene {
                scene.text_erase = text_erase;
                scene.advance_to_scaled(ctx_ms, mult, ms, host.audio_mut())
            } else {
                host.audio_mut().sync_clock_ms(ms);
                Ok(())
            }
        };
        self.reconcile_inline_workers();
        self.sync_backlog_enabled();
        advance_res?;
        if self
            .active_ctx()
            .scene
            .as_ref()
            .and_then(|s| s.foreground_movie.as_ref())
            .is_some_and(|fg| fg.is_finished())
        {
            self.finish_foreground_movie();
        }
        self.tick_texts()?;
        self.apply_process_events()?;
        self.wake_ready();
        Ok(())
    }

    pub fn next_deadline(&self) -> Option<u64> {
        let ctx = self.active_ctx();
        let scene = ctx.scene.as_ref()?;
        let audio = self.host.audio();
        let params = self.text_tick_params();
        let ctx_deadline = ctx
            .processes
            .iter()
            .filter(|p| !p.paused)
            .filter_map(|p| match &p.wait {
                Some(Wait::Call { on, .. }) => on.deadline(ctx.clock_ms, &params, scene, audio),
                _ => None,
            })
            .min()?;
        Some(
            self.host_time_ms
                .saturating_add(ctx_deadline.saturating_sub(ctx.clock_ms)),
        )
    }

    pub fn waiting_for_text_input(&self) -> bool {
        self.active_ctx()
            .scene
            .as_ref()
            .is_some_and(Scene::waiting_for_text_input)
    }

    pub fn waiting_for_movie(&self) -> bool {
        self.active_ctx()
            .scene
            .as_ref()
            .and_then(|s| s.foreground_movie.as_ref())
            .is_some_and(|fg| !fg.is_finished())
    }

    pub(super) fn choice_managers(&self) -> Vec<u64> {
        let ctx = self.active_ctx();
        let mut managers = Vec::new();
        for process in ctx.processes.iter().filter(|p| !p.paused) {
            if matches!(process.wait, Some(Wait::Choice(_))) {
                let manager = process.stack.last().unwrap().chapter.instance;
                if !managers.contains(&manager) {
                    managers.push(manager);
                }
            }
        }
        managers
    }

    pub fn waiting_for_choice(&self) -> bool {
        self.active_ctx()
            .processes
            .iter()
            .any(|p| !p.paused && matches!(p.wait, Some(Wait::Choice(_))))
    }

    pub(super) fn apply_ui_interaction(&mut self, ui: UiInteraction) {
        if let Some(point) = ui.warp_cursor {
            let ctx = self.active_ctx_mut();
            ctx.pointer_position = Some(point);
            ctx.last_cursor = point;
        }
        if ui.close_backlog {
            self.backlog.set_enabled(false);
            let _ = self
                .variables
                .set(b"$SYSTEM_backlog_enable", Value::Number(0.0));
            self.wake_choice_waits();
        } else if let Some((manager, name)) = ui.woke_scrollbar {
            for process in self
                .active_ctx_mut()
                .processes
                .iter_mut()
                .filter(|p| !p.paused)
            {
                let Some(Wait::Choice(selection)) = process.wait else {
                    continue;
                };
                let top = process.stack.last_mut().unwrap();
                if top.chapter.instance != manager {
                    continue;
                }
                top.pc = selection.body + 1;
                top.selecting = Some((selection, Some(name.clone())));
                process.wait = None;
            }
        }
    }

    /// Launch `SystemConfig::backlog_script` (`sys_backlog.nss`) from gameplay mode when
    /// unlocked (`0x402530(38)` + `0x466D80`).
    pub fn open_backlog_from_gameplay(&mut self) -> Result<bool> {
        let live_flag = |name: &[u8], cached: bool| match self.variables.get(name) {
            Some(Value::Number(n)) => *n != 0.0,
            Some(Value::Text(s)) => !s.is_empty(),
            None => cached,
        };
        if self.is_overlay_active()
            || live_flag(b"$SYSTEM_menu_enable", false)
            || live_flag(b"$SYSTEM_backlog_lock", self.system.backlog_lock)
            || live_flag(b"$SYSTEM_menu_lock", self.system.menu_lock)
            || self.system.skip != 0
            || self.waiting_for_movie()
            || self.config.backlog_script.is_empty()
        {
            return Ok(false);
        }
        let script = self.config.backlog_script.clone();
        self.open_overlay(&script, true)
    }

    /// Last known cursor coordinate in the active execution context (returned by `CursorPosition`).
    pub fn last_cursor(&self) -> (i32, i32) {
        self.active_ctx().last_cursor
    }

    pub fn pointer(&mut self, point: Option<(i32, i32)>) {
        {
            let ctx = self.active_ctx_mut();
            ctx.pointer_position = point;
            if let Some(pt) = point {
                ctx.last_cursor = pt;
            }
        }
        if let Some((x, y)) = point {
            let ui = {
                let backlog = &mut self.backlog;
                let scene = match self.overlay.as_mut() {
                    Some(ov) => ov.scene.as_mut(),
                    None => self.gameplay.scene.as_mut(),
                };
                scene
                    .map(|scene| scene.pointer_drag_ui(x, y, backlog))
                    .unwrap_or_default()
            };
            if ui.consumed {
                self.apply_ui_interaction(ui);
                return;
            }
        }
        {
            let backlog = &mut self.backlog;
            let scene = match self.overlay.as_mut() {
                Some(ov) => ov.scene.as_mut(),
                None => self.gameplay.scene.as_mut(),
            };
            if let Some(scene) = scene {
                scene.update_backlog_hover(point, backlog);
            }
        }
        let managers = self.choice_managers();
        if !managers.is_empty() {
            let (scene, host) = self.active_scene_and_host_mut();
            if let Some(scene) = scene {
                scene.pointer_in(&managers, point, host.audio_mut());
            }
            let applied = self.apply_process_events();
            debug_assert!(applied.is_ok());
        }
    }

    /// Handle primary mouse button press: interrupts movies, replays backlog voices, starts
    /// scrollbar drags or track steps, confirms hovered choices, or advances text/WaitKey.
    pub fn pointer_press(&mut self, point: Option<(i32, i32)>) {
        {
            let ctx = self.active_ctx_mut();
            ctx.pointer_position = point;
            if let Some(pt) = point {
                ctx.last_cursor = pt;
            }
        }
        if self.try_interrupt_foreground_movie() {
            return;
        }
        if let Some((x, y)) = point {
            let managers = self.choice_managers();
            let ui = {
                let host = &mut self.host;
                let backlog = &mut self.backlog;
                let scene = match self.overlay.as_mut() {
                    Some(ov) => ov.scene.as_mut(),
                    None => self.gameplay.scene.as_mut(),
                };
                match scene {
                    Some(scene) => scene
                        .pointer_press_ui(&managers, x, y, backlog, host.audio_mut())
                        .unwrap_or_default(),
                    None => UiInteraction::default(),
                }
            };
            if ui.consumed {
                self.apply_ui_interaction(ui);
                let applied = self.apply_process_events();
                debug_assert!(applied.is_ok());
                return;
            }
            self.pointer(Some((x, y)));
            self.confirm();
        } else {
            self.pointer(None);
            self.key_pressed();
        }
    }

    /// Handle primary mouse button release (ends scrollbar dragging and backlog voice press highlight).
    pub fn pointer_release(&mut self, point: Option<(i32, i32)>) {
        if let Some(pt) = point {
            let ctx = self.active_ctx_mut();
            ctx.pointer_position = Some(pt);
            ctx.last_cursor = pt;
        }
        let backlog = &mut self.backlog;
        let scene = match self.overlay.as_mut() {
            Some(ov) => ov.scene.as_mut(),
            None => self.gameplay.scene.as_mut(),
        };
        if let Some(scene) = scene {
            scene.pointer_release_ui(backlog);
        }
    }

    /// Handle vertical mouse wheel ticks (`delta > 0` = scroll up, `delta < 0` = scroll down),
    /// matching native `0x459C90`:
    /// 1. Cancel active skip or text-erase.
    /// 2. Wheel-up in gameplay without an enabled vertical scrollbar opens the backlog overlay.
    /// 3. Enabled vertical scrollbars step `|delta|` ticks.
    /// 4. Wheel-down in gameplay without a scrollbar advances dialogue / `WaitKey`.
    pub fn mouse_wheel(&mut self, delta: i32) -> Result<()> {
        if delta == 0 {
            return Ok(());
        }
        if self.system.skip != 0 {
            self.system.skip = 0;
            let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
            return Ok(());
        }
        if self.system.text_erase {
            self.system.text_erase = false;
            self.set_scene_text_erase(false);
            let _ = self
                .variables
                .set(b"$SYSTEM_text_erase", Value::Number(0.0));
            return Ok(());
        }
        let managers = self.choice_managers();
        let has_vbar = !managers.is_empty()
            && self
                .active_ctx()
                .scene
                .as_ref()
                .is_some_and(|scene| scene.has_enabled_vertical_scrollbar(&managers));
        if delta > 0
            && !self.is_overlay_active()
            && !has_vbar
            && self.open_backlog_from_gameplay()?
        {
            return Ok(());
        }
        if has_vbar {
            let step = if delta > 0 {
                ScrollbarStep::Decrement
            } else {
                ScrollbarStep::Increment
            };
            for _ in 0..delta.unsigned_abs() {
                let ui = {
                    let backlog = &mut self.backlog;
                    let scene = match self.overlay.as_mut() {
                        Some(ov) => ov.scene.as_mut(),
                        None => self.gameplay.scene.as_mut(),
                    };
                    scene
                        .map(|scene| scene.wheel_or_page_ui(&managers, step, true, backlog))
                        .unwrap_or_default()
                };
                let closed = ui.close_backlog;
                self.apply_ui_interaction(ui);
                if closed {
                    break;
                }
            }
            return Ok(());
        }
        if delta < 0 && !self.is_overlay_active() {
            let menu_enable = matches!(
                self.variables.get(b"$SYSTEM_menu_enable"),
                Some(Value::Number(n)) if *n != 0.0
            );
            let menu_locked = match self.variables.get(b"$SYSTEM_menu_lock") {
                Some(Value::Number(n)) => *n != 0.0,
                Some(Value::Text(s)) => !s.is_empty(),
                None => self.system.menu_lock,
            };
            if !menu_enable && !menu_locked {
                self.key_pressed();
            }
        }
        Ok(())
    }

    /// Handle `PageUp` (`Prev`), `PageDown` (`Next`), `Home`, or `End` navigation keys.
    pub fn page_key(&mut self, step: ScrollbarStep) -> Result<()> {
        let managers = self.choice_managers();
        let has_vbar = !managers.is_empty()
            && self
                .active_ctx()
                .scene
                .as_ref()
                .is_some_and(|scene| scene.has_enabled_vertical_scrollbar(&managers));
        if step == ScrollbarStep::Prev
            && !self.is_overlay_active()
            && !has_vbar
            && self.open_backlog_from_gameplay()?
        {
            return Ok(());
        }
        if !managers.is_empty() {
            let ui = {
                let backlog = &mut self.backlog;
                let scene = match self.overlay.as_mut() {
                    Some(ov) => ov.scene.as_mut(),
                    None => self.gameplay.scene.as_mut(),
                };
                scene
                    .map(|scene| scene.wheel_or_page_ui(&managers, step, false, backlog))
                    .unwrap_or_default()
            };
            self.apply_ui_interaction(ui);
        }
        Ok(())
    }

    pub fn navigate(&mut self, direction: &[u8]) -> Option<(i32, i32)> {
        if !self.is_overlay_active() && !self.waiting_for_choice() {
            if direction.eq_ignore_ascii_case(b"UP") {
                let _ = self.open_backlog_from_gameplay();
                return None;
            }
            if direction.eq_ignore_ascii_case(b"DOWN") {
                if self.system.skip != 0 {
                    self.system.skip = 0;
                    let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
                } else if self.system.text_erase {
                    self.system.text_erase = false;
                    self.set_scene_text_erase(false);
                    let _ = self
                        .variables
                        .set(b"$SYSTEM_text_erase", Value::Number(0.0));
                } else if self.system.text_auto {
                    self.system.text_auto = false;
                    let _ = self.variables.set(b"$SYSTEM_text_auto", Value::Number(0.0));
                } else {
                    self.key_pressed();
                }
                return None;
            }
        }
        let managers = self.choice_managers();
        if managers.is_empty() {
            return None;
        }
        let ui = {
            let host = &mut self.host;
            let backlog = &mut self.backlog;
            let scene = match self.overlay.as_mut() {
                Some(ov) => ov.scene.as_mut(),
                None => self.gameplay.scene.as_mut(),
            };
            scene
                .map(|scene| scene.navigate_ui(&managers, direction, backlog, host.audio_mut()))
                .unwrap_or_default()
        };
        let applied = self.apply_process_events();
        debug_assert!(applied.is_ok());
        let warp = ui.warp_cursor;
        self.apply_ui_interaction(ui);
        warp
    }

    pub fn click(&mut self, point: Option<(i32, i32)>) {
        self.pointer_press(point);
        self.pointer_release(point);
    }

    fn try_interrupt_foreground_movie(&mut self) -> bool {
        let Some(fg) = self
            .active_ctx()
            .scene
            .as_ref()
            .and_then(|s| s.foreground_movie.as_ref())
        else {
            return false;
        };
        if fg.allow_interrupt || self.system.break_play_movie {
            self.finish_foreground_movie();
            self.wake_ready();
        }
        true
    }

    pub fn confirm(&mut self) {
        if self.try_interrupt_foreground_movie() {
            return;
        }
        let managers = self.choice_managers();
        if !managers.is_empty() {
            let confirmed = {
                let (scene, host) = self.active_scene_and_host_mut();
                scene.and_then(|scene| scene.confirm_choice_in(&managers, host.audio_mut()))
            };
            if let Some((manager, name)) = confirmed {
                for process in self
                    .active_ctx_mut()
                    .processes
                    .iter_mut()
                    .filter(|p| !p.paused)
                {
                    let Some(Wait::Choice(selection)) = process.wait else {
                        continue;
                    };
                    let top = process.stack.last_mut().unwrap();
                    if top.chapter.instance != manager {
                        continue;
                    }
                    top.pc = selection.body + 1;
                    top.selecting = Some((selection, Some(name.clone())));
                    process.wait = None;
                }
                let active = self.choice_managers();
                if let Some(scene) = self.active_ctx_mut().scene.as_mut() {
                    scene.clear_inactive_focus(&active);
                }
                let applied = self.apply_process_events();
                debug_assert!(applied.is_ok());
                return;
            }
        }
        self.key_pressed();
    }

    /// Hold/release fast-skip (`Ctrl`), respecting `$SYSTEM_skip_lock`, `$SYSTEM_menu_lock`,
    /// active overlay mode, and fullscreen `MoviePlay`.
    pub fn set_skip(&mut self, active: bool) {
        if active
            && (self.system.skip_lock
                || self.system.menu_lock
                || self.is_overlay_active()
                || self.waiting_for_movie())
        {
            return;
        }
        let val = i32::from(active);
        if self.system.skip != val {
            self.system.skip = val;
            let _ = self
                .variables
                .set(b"$SYSTEM_skip", Value::Number(f64::from(val)));
            if active {
                self.wake_time_waits_for_skip();
                let _ = self.tick_texts();
                self.wake_ready();
            }
        }
    }

    /// Toggle dialogue auto-advance mode, respecting `$SYSTEM_text_auto_lock`.
    pub fn toggle_auto(&mut self) {
        if self.system.text_auto_lock {
            return;
        }
        self.system.text_auto = !self.system.text_auto;
        let _ = self.variables.set(
            b"$SYSTEM_text_auto",
            Value::Number(if self.system.text_auto { 1.0 } else { 0.0 }),
        );
        let _ = self.tick_texts();
        self.wake_ready();
    }

    /// Toggle hiding `Hideable` dialogue layers (`$SYSTEM_text_erase`), respecting
    /// `$SYSTEM_text_erase_lock` (`0x459000` -> `0x466CC0`).
    pub fn toggle_text_erase(&mut self) {
        if self.system.text_erase_lock {
            return;
        }
        self.system.text_erase = !self.system.text_erase;
        self.set_scene_text_erase(self.system.text_erase);
        let _ = self.variables.set(
            b"$SYSTEM_text_erase",
            Value::Number(if self.system.text_erase { 1.0 } else { 0.0 }),
        );
    }

    /// Toggle fullscreen mode (`WM_COMMAND 0x8010` -> `0x458C16` -> `0x4744E0`/`0x4746B0`),
    /// updating both `SystemState::window_full` and `#SYSTEM_window_full` and emitting
    /// `HostRequest::SetFullscreen(next)`. Like native `0x4744E0`/`0x4746B0`, this does not
    /// signal choice/select waits.
    pub fn toggle_fullscreen(&mut self) {
        let next = !self.system.window_full;
        self.system.window_full = next;
        let _ = self.variables.set(
            b"#SYSTEM_window_full",
            Value::Number(if next { 1.0 } else { 0.0 }),
        );
        self.host.on_request(HostRequest::SetFullscreen(next));
    }

    /// Synchronize engine fullscreen state after an external window-manager transition without
    /// emitting a redundant `HostRequest::SetFullscreen` or disturbing active `select` waits.
    pub fn sync_fullscreen_state(&mut self, fullscreen: bool) {
        if self.system.window_full != fullscreen {
            self.system.window_full = fullscreen;
            let _ = self.variables.set(
                b"#SYSTEM_window_full",
                Value::Number(if fullscreen { 1.0 } else { 0.0 }),
            );
        }
    }

    /// Deliver a press to WaitKey calls, active dialogue prompts, or interruptible MoviePlay.
    pub fn key_pressed(&mut self) {
        if self.try_interrupt_foreground_movie() {
            return;
        }
        if self.system.text_erase {
            self.system.text_erase = false;
            self.set_scene_text_erase(false);
            let _ = self
                .variables
                .set(b"$SYSTEM_text_erase", Value::Number(0.0));
            return;
        }
        let mut woke_key = false;
        for process in self
            .active_ctx_mut()
            .processes
            .iter_mut()
            .filter(|p| !p.paused)
        {
            if matches!(
                process.wait,
                Some(Wait::Call {
                    on: Wake::Key(_),
                    ..
                })
            ) {
                process.resume();
                woke_key = true;
            }
        }
        if !woke_key {
            let consumed = self
                .active_ctx_mut()
                .scene
                .as_mut()
                .is_some_and(Scene::handle_text_click);
            if consumed {
                let _ = self.tick_texts();
                self.wake_ready();
            }
        }
    }

    pub(super) fn wake_ready(&mut self) {
        let skip = !self.is_overlay_active() && self.system.skip != 0;
        let mult = self.play_speed_multiplier();
        let audio = self.host.audio();
        let ctx = match self.overlay.as_mut() {
            Some(ov) => ov,
            None => &mut self.gameplay,
        };
        let Some(scene) = &ctx.scene else { return };
        for i in 0..ctx.processes.len() {
            if ctx.processes[i].paused {
                continue;
            }
            let ready = match &ctx.processes[i].wait {
                Some(Wait::Call { on, .. }) => on.ready(ctx.clock_ms, skip, mult, scene, audio),
                Some(Wait::Initializer(worker)) => !ctx.processes[*worker].initializing,
                _ => false,
            };
            if ready {
                ctx.processes[i].resume();
            }
        }
    }

    pub(super) fn apply_outcome(&mut self, outcome: CommandOutcome, resume: usize) -> Result<()> {
        match outcome {
            CommandOutcome::Continue => {
                let ctx = self.active_ctx_mut();
                if let Some(top) = ctx.processes[ctx.running].stack.last_mut() {
                    top.pc = resume;
                }
            }
            CommandOutcome::Wait(kind) => {
                let skip = !self.is_overlay_active() && self.system.skip != 0;
                let mult = self.play_speed_multiplier();
                let audio = self.host.audio();
                let ctx = match self.overlay.as_mut() {
                    Some(ov) => ov,
                    None => &mut self.gameplay,
                };
                if ctx.processes[ctx.running].stack.is_empty() {
                    return Ok(());
                }
                let on = Wake::from_wait_kind(ctx.clock_ms, kind, mult);
                let keep_waiting =
                    !on.ready(ctx.clock_ms, skip, mult, ctx.scene.as_ref().unwrap(), audio);
                let process = &mut ctx.processes[ctx.running];
                if keep_waiting {
                    process.wait = Some(Wait::Call { resume, on });
                } else if let Some(top) = process.stack.last_mut() {
                    top.pc = resume;
                }
            }
            CommandOutcome::LoadSave { slot, delete_after } => {
                self.load_save(slot, delete_after)?;
                self.restored_during_step = true;
            }
            CommandOutcome::Reset => {
                // Native `0x410320` -> `0x4546D0` -> `0x451070`: persist common + ReadTextMap,
                // clear backlog and both execution contexts/audio, reload common + re-seed
                // `#SYSTEM_*`, and preserve `$` scenario variables (including `$Logo = 1`).
                let _ = self.save_common();
                self.backlog.clear();
                self.video_capture = None;
                self.last_text_buf.clear();
                self.teardown_all_contexts();
                let _ = self.load_common_into_vars();
                self.seed_system_common_variables();
                self.rebuild_system_state_after_reset();
                self.host.on_request(HostRequest::Reset);
                self.restored_during_step = true;
            }
            CommandOutcome::Exit => {
                let _ = self.save_common();
                self.teardown_all_contexts();
                self.host.on_request(HostRequest::Exit);
                self.restored_during_step = true;
            }
        }
        Ok(())
    }

    pub(crate) fn teardown_all_contexts(&mut self) {
        if let Some(mut overlay) = self.overlay.take() {
            for process in &overlay.processes {
                self.sources.remove_extra_slots(process.chapter.instance);
                for act in &process.stack {
                    self.sources.remove_extra_slots(act.chapter.instance);
                }
            }
            if let Some(scene) = overlay.scene.as_mut() {
                if let Some(mut fg) = scene.foreground_movie.take() {
                    fg.stop(self.host.audio_mut());
                }
                scene.clear_all_audio(self.host.audio_mut());
                scene.clear_inactive_focus(&[]);
            }
            for process in &mut overlay.processes {
                process.stop();
                process.inline_owner = None;
            }
        }
        for process in &self.gameplay.processes {
            self.sources.remove_extra_slots(process.chapter.instance);
            for act in &process.stack {
                self.sources.remove_extra_slots(act.chapter.instance);
            }
        }
        let _ = self.variables.set(b"$SYSTEM_intrude", Value::Number(0.0));
        if let Some(scene) = self.gameplay.scene.as_mut() {
            if let Some(mut fg) = scene.foreground_movie.take() {
                fg.stop(self.host.audio_mut());
            }
            scene.clear_all_audio(self.host.audio_mut());
            scene.clear_inactive_focus(&[]);
        }
        for process in &mut self.gameplay.processes {
            let oid = process.object_id;
            process.stop();
            process.inline_owner = None;
            if let (Some(id), Some(scene)) = (oid, &mut self.gameplay.scene) {
                scene.set_process_active(id, false);
            }
        }
        self.sync_backlog_enabled();
    }

    pub(super) fn apply_process_events(&mut self) -> Result<()> {
        let events = {
            let Some(scene) = self.active_ctx_mut().scene.as_mut() else {
                return Ok(());
            };
            scene.take_process_events()
        };
        if events.is_empty() {
            return Ok(());
        }
        let mut cleared_wait = false;
        for event in events {
            match event {
                ProcessEvent::Create {
                    id,
                    manager,
                    object,
                    function,
                } => {
                    let chapter = {
                        let ctx = self.active_ctx();
                        ctx.processes[ctx.running]
                            .stack
                            .last()
                            .map_or(ctx.processes[ctx.running].chapter, |a| a.chapter)
                    };
                    debug_assert_eq!(chapter.instance, manager);
                    let entry = self
                        .sources
                        .process_frame(chapter, &function)
                        .context("missing registered process entry")?;
                    let frame = &self.sources.files[entry.slot].frames[entry.frame];
                    let mut worker =
                        Process::new(Some(id), Some(Rc::from(object)), entry, frame.body, chapter);
                    worker.initializing = frame.begin != frame.body;
                    if !worker.initializing {
                        worker.wait = Some(Wait::Start);
                    }
                    let count = self.active_ctx().processes.len();
                    for i in 1..count {
                        let should_retire = {
                            let old = &self.active_ctx().processes[i];
                            old.chapter == chapter
                                && old.object_id.is_some()
                                && (old.object_id == Some(id) || old.entry == entry)
                        };
                        if should_retire {
                            self.retire_worker(i);
                            cleared_wait = true;
                        }
                    }
                    let initializing = worker.initializing;
                    let ctx = self.active_ctx_mut();
                    let i = if let Some(i) =
                        ctx.processes.iter().enumerate().skip(1).find_map(|(i, p)| {
                            (p.object_id.is_none() && p.inline_owner.is_none()).then_some(i)
                        }) {
                        ctx.processes[i] = worker;
                        i
                    } else {
                        ctx.processes.push(worker);
                        ctx.processes.len() - 1
                    };
                    if let Some(scene) = &mut ctx.scene {
                        scene.set_process_active(id, initializing);
                    }
                    let running = ctx.running;
                    if ctx.processes[i].initializing
                        && running != i
                        && !ctx.processes[running].stack.is_empty()
                    {
                        ctx.processes[running].wait = Some(Wait::Initializer(i));
                    }
                }
                ProcessEvent::Start { id } => {
                    let Some(i) = self.worker(id) else {
                        continue;
                    };
                    let external = self.worker_external_chapters(i);
                    let entry = self.active_ctx().processes[i].entry;
                    let begin = self.sources.files[entry.slot].frames[entry.frame].begin;
                    let ctx = self.active_ctx_mut();
                    let p = &mut ctx.processes[i];
                    p.stack = vec![Activation::new(p.entry, begin, p.chapter, p.prefix.clone())];
                    p.initializing = false;
                    p.paused = false;
                    p.wait = None;
                    if let Some(scene) = &mut ctx.scene {
                        scene.set_process_active(id, true);
                    }
                    for chapter in external {
                        self.cleanup_chapter_tree(chapter);
                    }
                    cleared_wait = true;
                }
                ProcessEvent::Stop { id } => {
                    if let Some(i) = self.worker(id) {
                        let external = self.worker_external_chapters(i);
                        let ctx = self.active_ctx_mut();
                        ctx.processes[i].stop();
                        if let Some(scene) = &mut ctx.scene {
                            scene.set_process_active(id, false);
                        }
                        for chapter in external {
                            self.cleanup_chapter_tree(chapter);
                        }
                        cleared_wait = true;
                    }
                }
                ProcessEvent::Delete { id } => {
                    if let Some(i) = self.worker(id) {
                        self.retire_worker(i);
                        cleared_wait = true;
                    }
                }
                ProcessEvent::Pause { id } => {
                    if let Some(i) = self.worker(id) {
                        self.active_ctx_mut().processes[i].paused = true;
                        cleared_wait = true;
                    }
                }
                ProcessEvent::Resume { id } => {
                    if let Some(i) = self.worker(id) {
                        self.active_ctx_mut().processes[i].paused = false;
                    }
                }
            }
        }
        if cleared_wait {
            let managers = self.choice_managers();
            if let Some(scene) = self.active_ctx_mut().scene.as_mut() {
                scene.clear_inactive_focus(&managers);
            }
        }
        Ok(())
    }

    fn retire_worker(&mut self, i: usize) {
        let external = self.worker_external_chapters(i);
        let ctx = self.active_ctx_mut();
        let oid = ctx.processes[i].object_id;
        let inline_owner = ctx.processes[i].inline_owner.take();
        let clock_ms = ctx.clock_ms;
        ctx.processes[i].stop();
        ctx.processes[i].object_id = None;
        ctx.processes[i].prefix = None;
        if let (Some(id), Some(scene)) = (oid, &mut ctx.scene) {
            scene.set_process_active(id, false);
        }
        if let (Some(text_id), Some(scene)) = (inline_owner, &mut ctx.scene) {
            scene.complete_text_inline(text_id, clock_ms);
        }
        for parent in &mut ctx.processes {
            if matches!(parent.wait, Some(Wait::Initializer(child)) if child == i) {
                parent.wait = None;
            }
        }
        for chapter in external {
            self.cleanup_chapter_tree(chapter);
        }
    }

    fn worker(&self, id: ObjectId) -> Option<usize> {
        self.active_ctx()
            .processes
            .iter()
            .position(|p| p.object_id == Some(id))
    }
}
