use super::select::Selection;
use super::{Activation, Chapter, FrameId, Vm};
use crate::host::HostRequest;
use crate::scene::{
    decimal, integer_token, ActionMask, ActionWaitState, ObjectId, ProcessEvent, Scene,
};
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
}

impl Wake {
    fn from_wait_kind(now: u64, kind: WaitKind) -> Self {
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
                timeout: timeout_ms.map(|ms| now.saturating_add(ms)),
            },
        }
    }

    fn ready(&self, now: u64, scene: &Scene, audio: &dyn AudioBackend) -> bool {
        match self {
            Self::Time(end) => now >= *end,
            Self::Key(end) => end.is_some_and(|limit| now >= limit),
            Self::Action {
                manager,
                target,
                mask,
                timeout,
            } => {
                timeout.is_some_and(|limit| now >= limit)
                    || matches!(
                        scene.action_wait_state(Some(*manager), target, *mask, audio),
                        ActionWaitState::Idle
                    )
            }
        }
    }

    fn deadline(&self, now: u64, scene: &Scene, audio: &dyn AudioBackend) -> Option<u64> {
        match self {
            Self::Time(end) => Some(*end),
            Self::Key(end) => *end,
            Self::Action {
                manager,
                target,
                mask,
                timeout,
            } => match scene.action_wait_state(Some(*manager), target, *mask, audio) {
                ActionWaitState::Idle => Some(now),
                ActionWaitState::Active { next_ms } => match (next_ms, *timeout) {
                    (Some(ms), Some(limit)) => Some(now.saturating_add(ms).min(limit)),
                    (Some(ms), None) => Some(now.saturating_add(ms)),
                    (None, Some(limit)) => Some(limit),
                    (None, None) => None,
                },
            },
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
/// timeout parser matching native `0x40CBD0`–`0x40D410` -> `0x439A50`:
/// omitted, 4-char ASCII case-insensitive `"NULL"` prefix, exact `"TRUE"`, or negative integer -> unbounded (`None`);
/// `0` (or unrecognized non-numeric string) -> immediate return; positive integer -> bounded `Some(ms)`.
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
    /// Set the monotonic host clock in milliseconds and sample active scene actions.
    pub fn advance_to(&mut self, ms: u64) -> Result<()> {
        ensure!(ms >= self.now_ms, "guest clock cannot move backwards");
        self.now_ms = ms;
        self.host.set_guest_time_ms(ms);
        if let Some(scene) = &mut self.scene {
            scene.advance_to_with(ms, self.host.audio_mut())?;
        }
        self.apply_process_events()?;
        self.wake_ready();
        Ok(())
    }

    pub fn next_deadline(&self) -> Option<u64> {
        let scene = self.scene.as_ref()?;
        let audio = self.host.audio();
        self.processes
            .iter()
            .filter(|p| !p.paused)
            .filter_map(|p| match &p.wait {
                Some(Wait::Call { on, .. }) => on.deadline(self.now_ms, scene, audio),
                _ => None,
            })
            .min()
    }

    pub(super) fn choice_managers(&self) -> Vec<u64> {
        let mut managers = Vec::new();
        for process in self.processes.iter().filter(|p| !p.paused) {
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
        self.processes
            .iter()
            .any(|p| !p.paused && matches!(p.wait, Some(Wait::Choice(_))))
    }

    pub fn pointer(&mut self, point: Option<(i32, i32)>) {
        self.pointer_position = point;
        let managers = self.choice_managers();
        if !managers.is_empty() {
            if let Some(scene) = &mut self.scene {
                scene.pointer_in(&managers, point, self.host.audio_mut());
            }
            let applied = self.apply_process_events();
            debug_assert!(applied.is_ok());
        }
    }

    pub fn navigate(&mut self, direction: &[u8]) -> Option<(i32, i32)> {
        let managers = self.choice_managers();
        let center = if !managers.is_empty() {
            let center = self
                .scene
                .as_mut()
                .and_then(|scene| scene.navigate_in(&managers, direction, self.host.audio_mut()));
            let applied = self.apply_process_events();
            debug_assert!(applied.is_ok());
            center
        } else {
            None
        };
        if let Some(point) = center {
            self.pointer_position = Some(point);
        }
        self.key_pressed();
        center
    }

    pub fn click(&mut self, point: Option<(i32, i32)>) {
        self.pointer(point);
        if point.is_some() {
            self.confirm();
        } else {
            self.key_pressed();
        }
    }

    pub fn confirm(&mut self) {
        let managers = self.choice_managers();
        if !managers.is_empty() {
            if let Some((manager, name)) = self
                .scene
                .as_mut()
                .and_then(|scene| scene.confirm_choice_in(&managers, self.host.audio_mut()))
            {
                for process in self.processes.iter_mut().filter(|p| !p.paused) {
                    let Some(Wait::Choice(selection)) = process.wait else {
                        continue;
                    };
                    let top = process.stack.last_mut().unwrap();
                    if top.chapter.instance != manager {
                        continue;
                    }
                    top.pc = selection.body + 1;
                    top.selecting = Some((selection, name.clone()));
                    process.wait = None;
                }
                let active = self.choice_managers();
                if let Some(scene) = &mut self.scene {
                    scene.clear_inactive_focus(&active);
                }
                let applied = self.apply_process_events();
                debug_assert!(applied.is_ok());
            }
        }
        self.key_pressed();
    }

    /// Deliver a press to the WaitKey calls that are already suspended.
    pub fn key_pressed(&mut self) {
        for process in self.processes.iter_mut().filter(|p| !p.paused) {
            if matches!(
                process.wait,
                Some(Wait::Call {
                    on: Wake::Key(_),
                    ..
                })
            ) {
                process.resume();
            }
        }
    }

    pub(super) fn wake_ready(&mut self) {
        let Some(scene) = &self.scene else { return };
        let audio = self.host.audio();
        for i in 0..self.processes.len() {
            if self.processes[i].paused {
                continue;
            }
            let ready = match &self.processes[i].wait {
                Some(Wait::Call { on, .. }) => on.ready(self.now_ms, scene, audio),
                Some(Wait::Initializer(worker)) => !self.processes[*worker].initializing,
                _ => false,
            };
            if ready {
                self.processes[i].resume();
            }
        }
    }

    pub(super) fn apply_outcome(&mut self, outcome: CommandOutcome, resume: usize) -> Result<()> {
        match outcome {
            CommandOutcome::Continue => {
                self.processes[self.running].stack.last_mut().unwrap().pc = resume;
            }
            CommandOutcome::Wait(kind) => {
                let on = Wake::from_wait_kind(self.now_ms, kind);
                let keep_waiting =
                    !on.ready(self.now_ms, self.scene.as_ref().unwrap(), self.host.audio());
                let process = &mut self.processes[self.running];
                if keep_waiting {
                    process.wait = Some(Wait::Call { resume, on });
                } else {
                    process.stack.last_mut().unwrap().pc = resume;
                }
            }
            CommandOutcome::LoadSave { slot, delete_after } => {
                self.load_save(slot, delete_after)?;
                self.restored_during_step = true;
            }
            CommandOutcome::Reset => {
                self.host.on_request(HostRequest::Reset);
                self.halt();
            }
            CommandOutcome::Exit => {
                self.host.on_request(HostRequest::Exit);
                self.halt();
            }
        }
        Ok(())
    }

    fn halt(&mut self) {
        for process in &mut self.processes {
            let oid = process.object_id;
            process.stop();
            if let (Some(id), Some(scene)) = (oid, &mut self.scene) {
                scene.set_process_active(id, false);
            }
        }
        if let Some(scene) = &mut self.scene {
            scene.clear_inactive_focus(&[]);
        }
    }

    pub(super) fn apply_process_events(&mut self) -> Result<()> {
        let Some(scene) = &mut self.scene else {
            return Ok(());
        };
        let mut cleared_wait = false;
        for event in scene.take_process_events() {
            match event {
                ProcessEvent::Create {
                    id,
                    manager,
                    object,
                    function,
                } => {
                    let chapter = self.processes[self.running]
                        .stack
                        .last()
                        .map_or(self.processes[self.running].chapter, |a| a.chapter);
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
                    // One native frame has one worker thread. Rebinding a function
                    // retires its previous stack and timers, even under another name.
                    for i in 1..self.processes.len() {
                        let old = &self.processes[i];
                        if old.chapter == chapter
                            && old.object_id.is_some()
                            && (old.object_id == Some(id) || old.entry == entry)
                        {
                            self.retire_worker(i);
                            cleared_wait = true;
                        }
                    }
                    let initializing = worker.initializing;
                    let i = if let Some(i) = self
                        .processes
                        .iter()
                        .enumerate()
                        .skip(1)
                        .find_map(|(i, p)| p.object_id.is_none().then_some(i))
                    {
                        self.processes[i] = worker;
                        i
                    } else {
                        self.processes.push(worker);
                        self.processes.len() - 1
                    };
                    if let Some(scene) = &mut self.scene {
                        scene.set_process_active(id, initializing);
                    }
                    if self.processes[i].initializing
                        && self.running != i
                        && !self.processes[self.running].stack.is_empty()
                    {
                        self.processes[self.running].wait = Some(Wait::Initializer(i));
                    }
                }
                ProcessEvent::Start { id } => {
                    let Some(i) = self.worker(id) else {
                        continue;
                    };
                    let p = &mut self.processes[i];
                    let frame = &self.sources.files[p.entry.slot].frames[p.entry.frame];
                    p.stack = vec![Activation::new(
                        p.entry,
                        frame.begin,
                        p.chapter,
                        p.prefix.clone(),
                    )];
                    p.initializing = false;
                    p.paused = false;
                    p.wait = None;
                    if let Some(scene) = &mut self.scene {
                        scene.set_process_active(id, true);
                    }
                    cleared_wait = true;
                }
                ProcessEvent::Stop { id } => {
                    if let Some(i) = self.worker(id) {
                        self.processes[i].stop();
                        if let Some(scene) = &mut self.scene {
                            scene.set_process_active(id, false);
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
                        self.processes[i].paused = true;
                        cleared_wait = true;
                    }
                }
                ProcessEvent::Resume { id } => {
                    if let Some(i) = self.worker(id) {
                        self.processes[i].paused = false;
                    }
                }
            }
        }
        if cleared_wait {
            let managers = self.choice_managers();
            if let Some(scene) = &mut self.scene {
                scene.clear_inactive_focus(&managers);
            }
        }
        Ok(())
    }

    fn retire_worker(&mut self, i: usize) {
        let oid = self.processes[i].object_id;
        self.processes[i].stop();
        self.processes[i].object_id = None;
        self.processes[i].prefix = None;
        if let (Some(id), Some(scene)) = (oid, &mut self.scene) {
            scene.set_process_active(id, false);
        }
        for parent in &mut self.processes {
            if matches!(parent.wait, Some(Wait::Initializer(child)) if child == i) {
                parent.wait = None;
            }
        }
    }

    fn worker(&self, id: ObjectId) -> Option<usize> {
        self.processes.iter().position(|p| p.object_id == Some(id))
    }
}
