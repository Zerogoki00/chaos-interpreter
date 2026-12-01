use super::select::Selection;
use super::{Action, Activation, Chapter, FrameId, Vm};
use crate::scene::{integer_token, ProcessEvent, Scene};
use anyhow::{ensure, Context, Result};

pub(super) struct Process {
    object: Option<Vec<u8>>,
    entry: FrameId,
    chapter: Chapter,
    pub stack: Vec<Activation>,
    paused: bool,
    pub wait: Option<Wait>,
    pub initializing: bool,
}

impl Process {
    pub fn new(object: Option<Vec<u8>>, entry: FrameId, pc: usize, chapter: Chapter) -> Self {
        let prefix = object.as_deref().map(Into::into);
        Self {
            object,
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

    fn stop(&mut self) {
        self.stack.clear();
        self.initializing = false;
        self.paused = false;
        self.wait = None;
    }

    pub(super) fn retire_chapter(&mut self, chapter: Chapter) {
        if self.chapter == chapter {
            self.stop();
            self.object = None;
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

pub(super) enum Wait {
    Call { resume: usize, on: Wake },
    Initializer(usize),
    Start,
    Choice(Selection),
}

pub(super) enum Wake {
    Time(u64),
    Key(Option<u64>),
    Action {
        manager: u64,
        target: Vec<u8>,
        command: Vec<u8>,
        timeout: Option<u64>,
    },
}

impl Wake {
    fn deadline(&self, now: u64, scene: &Scene<'_>) -> Option<u64> {
        match self {
            Self::Time(end) => Some(*end),
            Self::Key(end) => *end,
            Self::Action {
                manager,
                target,
                command,
                timeout,
            } => {
                let end = now.saturating_add(scene.action_left_in(*manager, target, command));
                Some(timeout.map_or(end, |limit| limit.min(end)))
            }
        }
    }
}

fn duration(value: &[u8]) -> u64 {
    integer_token(value)
        .and_then(|ms| u64::try_from(ms).ok())
        .unwrap_or(0)
}

impl Vm<'_> {
    /// Set the monotonic host clock in milliseconds and sample active scene actions.
    pub fn advance_to(&mut self, ms: u64) -> Result<()> {
        ensure!(ms >= self.now_ms, "guest clock cannot move backwards");
        self.now_ms = ms;
        if let Some(scene) = &mut self.scene {
            scene.advance_to(ms)?;
        }
        self.wake_ready();
        Ok(())
    }

    pub fn next_deadline(&self) -> Option<u64> {
        let scene = self.scene.as_ref()?;
        self.processes
            .iter()
            .filter(|p| !p.paused)
            .filter_map(|p| match &p.wait {
                Some(Wait::Call { on, .. }) => on.deadline(self.now_ms, scene),
                _ => None,
            })
            .min()
    }

    pub fn waiting_for_choice(&self) -> bool {
        self.processes
            .iter()
            .any(|p| !p.paused && matches!(p.wait, Some(Wait::Choice(_))))
    }

    pub fn pointer(&mut self, point: Option<(i32, i32)>) {
        self.pointer_position = point;
        if self.waiting_for_choice() {
            if let Some(scene) = &mut self.scene {
                scene.pointer(point);
            }
        }
    }

    pub fn navigate(&mut self, direction: &[u8]) -> Option<(i32, i32)> {
        let center = if self.waiting_for_choice() {
            self.scene
                .as_mut()
                .and_then(|scene| scene.navigate(direction))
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
        if self.waiting_for_choice() {
            if let Some((manager, name)) = self.scene.as_mut().and_then(Scene::confirm_owned_choice)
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
        for i in 0..self.processes.len() {
            if self.processes[i].paused {
                continue;
            }
            let ready = match &self.processes[i].wait {
                Some(Wait::Call { on, .. }) => on
                    .deadline(self.now_ms, scene)
                    .is_some_and(|end| end <= self.now_ms),
                Some(Wait::Initializer(worker)) => !self.processes[*worker].initializing,
                _ => false,
            };
            if ready {
                self.processes[i].resume();
            }
        }
    }

    pub(super) fn finish_command(&mut self, action: &Action, resume: usize) {
        let on = match action {
            Action::Command { name, args } if name == b"Wait" => {
                Some(Wake::Time(self.now_ms.saturating_add(duration(&args[0]))))
            }
            Action::Command { name, args } if name == b"WaitKey" => {
                // A numeric zero polls immediately; an omitted or nonnumeric
                // operand passes INFINITE to the original Win32 key wait.
                let end = integer_token(&args[0])
                    .filter(|&n| n != -1)
                    .map(|n| self.now_ms.saturating_add(u64::from(n as u32)));
                Some(Wake::Key(end))
            }
            Action::Command { name, args }
                if matches!(name.as_slice(), b"Move" | b"Zoom" | b"DrawTransition") =>
            {
                self.action_wait(&args[0], name, args.last().unwrap())
            }
            Action::Fade(args) => self.action_wait(
                &args.target,
                b"Fade",
                args.wait.as_deref().unwrap_or_default(),
            ),
            _ => None,
        };
        let process = &mut self.processes[self.running];
        if let Some(on) = on.filter(|w| {
            w.deadline(self.now_ms, self.scene.as_ref().unwrap())
                .is_none_or(|t| t > self.now_ms)
        }) {
            process.wait = Some(Wait::Call { resume, on });
        } else {
            process.stack.last_mut().unwrap().pc = resume;
        }
    }

    fn action_wait(&self, target: &[u8], command: &[u8], wait: &[u8]) -> Option<Wake> {
        let timeout = if wait.eq_ignore_ascii_case(b"true") {
            None
        } else {
            let limit = duration(wait);
            if limit == 0 {
                return None;
            }
            Some(self.now_ms.saturating_add(limit))
        };
        Some(Wake::Action {
            manager: self.processes[self.running]
                .stack
                .last()
                .unwrap()
                .chapter
                .instance,
            target: target.into(),
            command: command.into(),
            timeout,
        })
    }

    pub(super) fn apply_process_events(&mut self) -> Result<()> {
        let Some(scene) = &mut self.scene else {
            return Ok(());
        };
        for (manager, event) in scene.take_owned_events() {
            match event {
                ProcessEvent::Create { object, function } => {
                    let chapter = self.processes[self.running].stack.last().unwrap().chapter;
                    let id = self
                        .sources
                        .process_frame(chapter, &function)
                        .context("missing registered process entry")?;
                    let frame = &self.sources.files[id.slot].frames[id.frame];
                    let mut worker = Process::new(Some(object.clone()), id, frame.body, chapter);
                    worker.initializing = frame.begin != frame.body;
                    if !worker.initializing {
                        worker.wait = Some(Wait::Start);
                    }
                    // One native frame has one worker thread. Rebinding a function
                    // retires its previous stack and timers, even under another name.
                    for i in 1..self.processes.len() {
                        let old = &mut self.processes[i];
                        if old.chapter == chapter
                            && old.object.is_some()
                            && (old.object.as_deref() == Some(&object) || old.entry == id)
                        {
                            old.stop();
                            old.object = None;
                            for parent in &mut self.processes {
                                if matches!(parent.wait, Some(Wait::Initializer(child)) if child == i)
                                {
                                    parent.wait = None;
                                }
                            }
                        }
                    }
                    let i = if let Some(i) = self
                        .processes
                        .iter()
                        .enumerate()
                        .skip(1)
                        .find_map(|(i, p)| p.object.is_none().then_some(i))
                    {
                        self.processes[i] = worker;
                        i
                    } else {
                        self.processes.push(worker);
                        self.processes.len() - 1
                    };
                    if self.processes[i].initializing && self.running != i {
                        self.processes[self.running].wait = Some(Wait::Initializer(i));
                    }
                }
                ProcessEvent::Start { object, function } => {
                    let Some(i) = self.worker(manager, &object) else {
                        continue;
                    };
                    let p = &mut self.processes[i];
                    let frame = &self.sources.files[p.entry.slot].frames[p.entry.frame];
                    ensure!(frame.name == function, "process entry changed before start");
                    p.stack = vec![Activation::new(
                        p.entry,
                        frame.begin,
                        p.chapter,
                        p.object.as_deref().map(Into::into),
                    )];
                    p.initializing = false;
                    p.paused = false;
                    p.wait = None;
                }
                ProcessEvent::Stop { object } => {
                    if let Some(i) = self.worker(manager, &object) {
                        self.processes[i].stop();
                    }
                }
                ProcessEvent::Pause { object } => {
                    if let Some(i) = self.worker(manager, &object) {
                        self.processes[i].paused = true;
                    }
                }
                ProcessEvent::Resume { object } => {
                    if let Some(i) = self.worker(manager, &object) {
                        self.processes[i].paused = false;
                    }
                }
            }
        }
        Ok(())
    }

    fn worker(&self, manager: u64, object: &[u8]) -> Option<usize> {
        self.processes
            .iter()
            .position(|p| p.chapter.instance == manager && p.object.as_deref() == Some(object))
    }
}
