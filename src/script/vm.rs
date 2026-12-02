mod chapter;
mod read_text;
mod scheduler;
mod select;

use super::call::{argument, arguments, bind_command, build_action, formal_value, unquoted};
pub use super::call::{
    lookup_command, ArgMode, BoundArgs, CommandId, CommandSpec, CommandStatus, COMMANDS,
};
use super::expression::{assign, test_condition, variable, EvalContext};
pub use super::expression::{Value, Variables};
use super::source::{closing_brace, comment, space, spaces, width};
use super::{Frame, FrameId, Kind, ScriptContext, ScriptFile};
use crate::backlog::Backlog;
use crate::config::SystemConfig;
use crate::host::{HeadlessHost, Host, HostRequest};
use crate::save::{CommonSnapshot, Snapshot};
use crate::scene::{
    decimal, integer_token, ActionMask, ColorArgs, FadeArgs, FontArgs, ForegroundMovie,
    RelativeInt, Scene, SceneScope, Sound, Sounds, TextureArgs, ICON_FOLLOW_GLYPH,
};
use crate::sound::Category;
use crate::vfs::{display_bytes, Vfs};
use anyhow::{bail, ensure, Context, Result};
pub(crate) use chapter::{Chapter, Sources};
use read_text::script_basename;
pub use read_text::ReadTextMap;
use scheduler::{inline_action_wait, parse_duration, standalone_action_wait};
pub use scheduler::{CommandOutcome, WaitKind};
pub(crate) use scheduler::{Process, Wait, Wake};
pub(crate) use select::Selection;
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

/// Engine-side mirror of reactive `SYSTEM_*` settings updated by `0x466FA0`.
#[derive(Clone, Debug, PartialEq)]
pub struct SystemState {
    pub play_speed: f64,
    pub sound_bgm: bool,
    pub sound_se: bool,
    pub sound_voice: bool,
    pub sound_volume_bgm: i32,
    pub sound_volume_se: i32,
    pub sound_volume_voice: i32,
    pub window_full: bool,
    pub menu_lock: bool,
    pub backlog_lock: bool,
    pub text_auto: bool,
    pub text_auto_lock: bool,
    pub text_speed: f64,
    pub text_erase: bool,
    pub text_erase_lock: bool,
    pub text_interval: i32,
    pub skip: i32,
    pub keep_skip: bool,
    pub skip_absolute: bool,
    pub skip_lock: bool,
    pub voice_enable_list: Vec<u8>,
    pub voice_enable_another: i32,
    pub auto_wait_per_character: i32,
    pub auto_text_break_voice: bool,
    pub click_break_voice: bool,
    pub save_last_select: i32,
    pub last_text: Vec<u8>,
    pub show_cursor: bool,
    pub break_play_movie: bool,
    pub low_thread_priority: bool,
    pub video_aspect_fixed: i32,
    pub save_lock: bool,
    pub load_lock: bool,
    pub position_x_text_icon: i32,
    pub position_y_text_icon: i32,
    pub current_path: Vec<u8>,
    pub spt_name: Vec<u8>,
    pub product_code: Vec<u8>,
    pub script_close: Vec<u8>,
    pub script_menu: Vec<u8>,
    pub script_save: Vec<u8>,
    pub script_load: Vec<u8>,
    pub script_config: Vec<u8>,
    pub script_return: Vec<u8>,
    pub script_reset: Vec<u8>,
    pub script_debug: Vec<u8>,
}

/// Native `dbl_566C78..=dbl_566CD0` playback speed multipliers indexed by `SYSTEM_play_speed` (`1..=12`).
const PLAY_SPEED_TABLE: [f64; 12] = [
    0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 4.0, 5.5, 8.0, 12.0, 16.0, 32.0,
];

impl SystemState {
    pub fn from_config(cfg: &SystemConfig) -> Self {
        Self {
            sound_volume_bgm: cfg.bgm_volume,
            sound_volume_se: cfg.se_volume,
            sound_volume_voice: cfg.voice_volume,
            voice_enable_list: cfg.voice_all_name.clone(),
            script_menu: cfg.script_menu.clone(),
            script_save: cfg.script_save.clone(),
            script_load: cfg.script_load.clone(),
            script_config: cfg.script_config.clone(),
            script_return: cfg.script_back.clone(),
            script_close: cfg.script_close.clone(),
            script_reset: cfg.script_reset.clone(),
            ..Self::default()
        }
    }

    /// Active guest clock speed multiplier (`0x4696E0`): `32.0` during skip, otherwise
    /// `PLAY_SPEED_TABLE[clamp(play_speed, 1, 12) - 1]` (default `3` -> `1.0`).
    pub fn play_speed_multiplier(&self) -> f64 {
        if self.skip != 0 {
            32.0
        } else {
            let idx = (self.play_speed as i32).clamp(1, 12) as usize;
            PLAY_SPEED_TABLE[idx - 1]
        }
    }
}

impl Default for SystemState {
    fn default() -> Self {
        Self {
            play_speed: 3.0,
            sound_bgm: true,
            sound_se: true,
            sound_voice: true,
            sound_volume_bgm: 1000,
            sound_volume_se: 1000,
            sound_volume_voice: 1000,
            window_full: false,
            menu_lock: false,
            backlog_lock: false,
            text_auto: false,
            text_auto_lock: false,
            text_speed: 0.5,
            text_erase: false,
            text_erase_lock: false,
            text_interval: 30,
            skip: 0,
            keep_skip: false,
            skip_absolute: false,
            skip_lock: false,
            voice_enable_list: Vec::new(),
            voice_enable_another: 1,
            auto_wait_per_character: 100,
            auto_text_break_voice: false,
            click_break_voice: false,
            save_last_select: 0,
            last_text: Vec::new(),
            show_cursor: true,
            break_play_movie: false,
            low_thread_priority: false,
            video_aspect_fixed: 0,
            save_lock: false,
            load_lock: false,
            position_x_text_icon: ICON_FOLLOW_GLYPH,
            position_y_text_icon: ICON_FOLLOW_GLYPH,
            current_path: Vec::new(),
            spt_name: Vec::new(),
            product_code: Vec::new(),
            script_close: Vec::new(),
            script_menu: Vec::new(),
            script_save: Vec::new(),
            script_load: Vec::new(),
            script_config: Vec::new(),
            script_return: Vec::new(),
            script_reset: Vec::new(),
            script_debug: Vec::new(),
        }
    }
}

struct VmEvalContext<'a> {
    scene: Option<&'a Scene>,
    host: &'a dyn Host,
    backlog: &'a Backlog,
    scope: SceneScope<'a>,
    file_path: &'a [u8],
}

impl EvalContext for VmEvalContext<'_> {
    fn unix_time_secs(&self) -> Result<i64> {
        Ok(self.host.unix_time_secs())
    }

    fn milli_time_ms(&self) -> Result<u64> {
        Ok(self.host.milli_time_ms())
    }

    fn direct3d_hal_enabled(&self) -> Result<bool> {
        Ok(self.host.display_profile().direct3d_hal)
    }

    fn remain_time(&self, target: &[u8]) -> Result<u64> {
        Ok(self.scene.map_or(0, |scene| {
            scene.remain_time_with(self.scope, target, self.host.audio())
        }))
    }

    fn duration_time(&self, target: &[u8]) -> Result<u64> {
        Ok(self.scene.map_or(0, |scene| {
            scene.duration_time_with(self.scope, target, self.host.audio())
        }))
    }

    fn passage_time(&self, target: &[u8]) -> Result<u64> {
        Ok(self
            .duration_time(target)?
            .saturating_sub(self.remain_time(target)?))
    }

    fn image_horizon(&self, target: &[u8]) -> Result<i32> {
        Ok(self
            .scene
            .and_then(|scene| scene.image_dimensions(self.scope, target))
            .map_or(0, |(w, _)| w))
    }

    fn image_vertical(&self, target: &[u8]) -> Result<i32> {
        Ok(self
            .scene
            .and_then(|scene| scene.image_dimensions(self.scope, target))
            .map_or(0, |(_, h)| h))
    }

    fn strlen(&self, target: &[u8]) -> Result<i32> {
        Ok(self
            .scene
            .map_or(0, |scene| scene.text_strlen(self.scope, target) as i32))
    }

    fn sound_amplitude(&self, target: &[u8], class: Option<&[u8]>) -> Result<u32> {
        Ok(self.scene.map_or(0, |scene| {
            scene.voice_or_sound_amplitude(self.scope, target, class, self.host.audio())
        }))
    }

    fn module_file_name(&self) -> Result<Vec<u8>> {
        Ok(script_basename(self.file_path).to_vec())
    }

    fn enable_backlog(&self) -> Result<bool> {
        Ok(self.backlog.enabled())
    }

    fn backlog_row(&self) -> Result<i32> {
        Ok(self.backlog.rows())
    }

    fn backlog_line(&self) -> Result<i32> {
        Ok(self.backlog.lines())
    }

    fn exist_save(&self, slot: u32) -> Result<bool> {
        Ok(self.host.save_exists(slot))
    }

    fn read_file(&self, path: &[u8]) -> Result<Vec<u8>> {
        let mut bytes = self.host.read_user_file(path)?.unwrap_or_default();
        bytes.truncate(512);
        Ok(bytes)
    }
}

pub(crate) struct Activation {
    pub(crate) id: FrameId,
    pub(crate) pc: usize,
    pub(crate) chapter: Chapter,
    pub(crate) prefix: Option<Rc<[u8]>>,
    // The native frame has one saved while condition/end and one active select start/end.
    pub(crate) active_loop: Option<(usize, usize)>,
    pub(crate) selecting: Option<(select::Selection, Vec<u8>)>,
}

impl Activation {
    pub(crate) fn new(id: FrameId, pc: usize, chapter: Chapter, prefix: Option<Rc<[u8]>>) -> Self {
        Self {
            id,
            pc,
            chapter,
            prefix,
            active_loop: None,
            selecting: None,
        }
    }
}

pub struct Vm {
    pub(crate) sources: Sources,
    pub(crate) vfs: Option<Arc<Vfs>>,
    pub(crate) config: SystemConfig,
    pub(crate) processes: Vec<Process>,
    pub(crate) locals: HashMap<(u64, FrameId), Vec<Vec<u8>>>,
    pub(crate) running: usize,
    pub(crate) next_process: usize,
    pub(crate) now_ms: u64,
    pub(crate) pointer_position: Option<(i32, i32)>,
    pub(crate) scene: Option<Scene>,
    pub(crate) host: Box<dyn Host>,
    pub(crate) system: SystemState,
    pub(crate) needs_present_process_sync: bool,
    pub(crate) restored_during_step: bool,
    pub read_text: ReadTextMap,
    pub backlog: Backlog,
    pub variables: Variables,
}

impl Vm {
    fn from_parts(
        id: FrameId,
        body: usize,
        sources: Sources,
        chapter: Chapter,
        vfs: Option<Arc<Vfs>>,
        mut host: Box<dyn Host>,
    ) -> Self {
        let config = vfs
            .as_deref()
            .and_then(|v| SystemConfig::load(v).ok())
            .unwrap_or_default();
        let system = SystemState::from_config(&config);
        if config.loaded_from_ini {
            let audio = host.audio_mut();
            audio.set_category_gain(Category::Bgm, system.sound_bgm, system.sound_volume_bgm);
            audio.set_category_gain(Category::Se, system.sound_se, system.sound_volume_se);
            audio.set_category_gain(
                Category::Voice,
                system.sound_voice,
                system.sound_volume_voice,
            );
        }
        let backlog = Backlog::with_word_in_row(config.word_in_row);
        let scene = vfs
            .as_ref()
            .map(|v| Scene::with_config(Arc::clone(v), config.clone()));
        let mut variables = Variables::default();
        variables.set_max_texture_size(host.display_profile().clamped_max_texture_size());
        Self {
            sources,
            vfs,
            config,
            processes: vec![Process::new(None, None, id, body, chapter)],
            running: 0,
            locals: HashMap::new(),
            next_process: 0,
            now_ms: 0,
            pointer_position: None,
            scene,
            host,
            system,
            needs_present_process_sync: true,
            restored_during_step: false,
            read_text: ReadTextMap::new(),
            backlog,
            variables,
        }
    }

    pub fn config(&self) -> &SystemConfig {
        &self.config
    }

    /// Inspect script execution, leaving a decoded host call at its source PC.
    pub fn new(context: &ScriptContext) -> Self {
        let id = context.entry;
        let (sources, chapter) = Sources::new(context);
        Self::from_parts(
            id,
            context.frame(id).body,
            sources,
            chapter,
            None,
            Box::new(HeadlessHost::new()),
        )
    }

    /// Execute supported host calls against assets from the mounted game with a default `HeadlessHost`.
    pub fn with_vfs(context: &ScriptContext, vfs: Arc<Vfs>) -> Self {
        Self::with_host(context, vfs, Box::new(HeadlessHost::new()))
    }

    /// Execute supported host calls against mounted assets and an explicit `Host` implementation.
    pub fn with_host(context: &ScriptContext, vfs: Arc<Vfs>, host: Box<dyn Host>) -> Self {
        let id = context.entry;
        let (sources, chapter) = Sources::with_vfs(context, &vfs);
        Self::from_parts(
            id,
            context.frame(id).body,
            sources,
            chapter,
            Some(vfs),
            host,
        )
    }

    pub fn host(&self) -> &dyn Host {
        self.host.as_ref()
    }

    pub fn host_mut(&mut self) -> &mut dyn Host {
        self.host.as_mut()
    }

    pub fn system(&self) -> &SystemState {
        &self.system
    }

    pub fn guest_time_ms(&self) -> u64 {
        self.now_ms
    }

    /// Capture a portable versioned snapshot of the live VM, backlog, variables, and scene.
    pub fn save_snapshot(&self) -> Result<Snapshot> {
        Snapshot::capture(self, None)
    }

    /// Restore the live VM, backlog, scenario variables, and scene from a portable snapshot,
    /// preserving live `#` common variables and leaving live state intact on error.
    pub fn restore_snapshot(&mut self, snapshot: &Snapshot) -> Result<()> {
        snapshot.restore(self)
    }

    /// Load a numbered save slot (`1..=9999`) from the host, consuming it only after a
    /// successful restoration when `delete_after` is true.
    pub fn load_save(&mut self, slot: u32, delete_after: bool) -> Result<()> {
        ensure!(
            (1..=9999).contains(&slot),
            "invalid save slot {slot} for Load"
        );
        let bytes = self
            .host
            .read_save(slot)?
            .with_context(|| format!("save slot {slot} does not exist"))?;
        let snapshot = Snapshot::from_json_bytes(&bytes)
            .with_context(|| format!("parsing save slot {slot}"))?;
        snapshot
            .restore(self)
            .with_context(|| format!("restoring save slot {slot}"))?;
        if delete_after {
            self.host.delete_save(slot)?;
        }
        Ok(())
    }

    /// Persist `#` common variables to the host's common store (`Save(0)` and alongside slot saves).
    pub fn save_common(&mut self) -> Result<()> {
        let bytes = CommonSnapshot::capture(&self.variables).to_json_bytes()?;
        self.host.write_common(&bytes)
    }

    /// Load `#` common variables from the host's common store if present and replay `SYSTEM_*` hooks.
    pub fn load_common(&mut self) -> Result<bool> {
        let Some(bytes) = self.host.read_common()? else {
            return Ok(false);
        };
        let common = CommonSnapshot::from_json_bytes(&bytes)?;
        common.restore(&mut self.variables)?;
        self.rebuild_system_state_and_reconcile_host();
        Ok(true)
    }

    pub fn scene(&self) -> Option<&Scene> {
        self.scene.as_ref()
    }

    /// Snapshot the current 800 × 600 scene into the pre-menu `VIDEO` buffer (`0x4527A0`).
    pub fn capture_video(&mut self) -> Result<()> {
        if let Some(scene) = self.scene.as_mut() {
            scene.capture_video()?;
        }
        Ok(())
    }

    pub fn sounds(&self) -> Option<Sounds<'_>> {
        self.scene().map(Scene::sounds)
    }

    pub fn last_step_sound(&self, name: &[u8]) -> Option<&Sound> {
        let process = &self.processes[self.running];
        let manager = process
            .stack
            .last()
            .map_or(process.chapter.instance, |a| a.chapter.instance);
        self.scene()?.sound_in(manager, name)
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
        self.restored_during_step = false;
        let result = self.step_current()?;
        self.apply_process_events()?;
        if !self.restored_during_step && !self.processes.is_empty() {
            self.next_process = (running + 1) % self.processes.len();
        }
        Ok(Some(result))
    }

    fn step_current(&mut self) -> Result<Step> {
        if self.scene.is_some() && self.running == 0 && self.needs_present_process_sync {
            self.needs_present_process_sync = false;
            if let Some(top) = self.processes[0].stack.last() {
                let frame = &self.sources.files[top.id.slot].frames[top.id.frame];
                if frame.kind != Kind::Inline {
                    // Native 0x45ED40 writes `$SYSTEM_present_process` without triggering hooks
                    // and ignores allocation failure if the 2048-slot table is already full.
                    let _ = self
                        .variables
                        .set(b"$SYSTEM_present_process", Value::Text(frame.name.clone()));
                }
            }
        }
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
        // Track foreground read progress per script file (`0x45C410:64` -> `0x45DB10`) and cancel
        // skip on unread lines unless `$SYSTEM_skip_absolute` is set.
        if self.running == 0 && matches!(frame.kind, Kind::Chapter | Kind::Scene | Kind::Function) {
            let base = script_basename(&file.path);
            let was_read = self.read_text.visit(base, &file.bytes, pc);
            if !was_read && self.system.skip != 0 && !self.system.skip_absolute {
                self.system.skip = 0;
                if self.variables.get(b"$SYSTEM_skip").is_some() {
                    let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
                }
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
                // Native `<PRE>` handoff (`0x45FBD0`): jump past `</PRE>` and seed
                // `$SYSTEM_present_preprocess` and `$SYSTEM_present_text` from the first label.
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
            self.processes[self.running].stack.last_mut().unwrap().pc = end;
            return Ok(Action::Skip);
        }
        if variable(&s[pc..]) {
            let (statement, next) = statement(s, pc);
            let (name, value, system_writes) = {
                let top = self.processes[self.running].stack.last().unwrap();
                let ctx = VmEvalContext {
                    scene: self.scene.as_ref(),
                    host: self.host.as_ref(),
                    backlog: &self.backlog,
                    scope: SceneScope::new(top.chapter.instance, top.prefix.as_deref()),
                    file_path: &self.sources.files[id.slot].path,
                };
                assign(&statement, &mut self.variables, &ctx)?
            };
            self.apply_system_hooks(&system_writes);
            self.processes[self.running].stack.last_mut().unwrap().pc = next;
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
                let (taken, system_writes) = {
                    let top = self.processes[self.running].stack.last().unwrap();
                    let ctx = VmEvalContext {
                        scene: self.scene.as_ref(),
                        host: self.host.as_ref(),
                        backlog: &self.backlog,
                        scope: SceneScope::new(top.chapter.instance, top.prefix.as_deref()),
                        file_path: &self.sources.files[id.slot].path,
                    };
                    test_condition(&expr, &mut self.variables, &ctx)?
                };
                self.apply_system_hooks(&system_writes);
                let top = self.processes[self.running].stack.last_mut().unwrap();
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
                let process = &mut self.processes[self.running];
                process.stack.last_mut().unwrap().pc = end;
                if process.initializing && process.stack.len() == 1 && frame.begin == end {
                    process.initializing = false;
                    process.wait = Some(Wait::Start);
                    if let (Some(oid), Some(scene)) = (process.object_id, &mut self.scene) {
                        scene.set_process_active(oid, false);
                    }
                }
                Ok(Action::Skip)
            }
            b"select" => {
                let selection = select::selection(s, pc, next)?;
                self.processes[self.running].wait = Some(Wait::Choice(selection));
                let managers = self.choice_managers();
                if let Some(scene) = self.scene.as_mut() {
                    if let Some(point) = self.pointer_position {
                        scene.pointer_in(&managers, Some(point), self.host.audio_mut());
                    } else {
                        scene.clear_inactive_focus(&managers);
                    }
                }
                Ok(Action::Select)
            }
            b"case" => {
                let process = &mut self.processes[self.running];
                let top = process.stack.last().unwrap();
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
                    // Native case (0x4657B0) clears the active select and falls through:
                    // subsequent case blocks see no active select and skip, while trailing
                    // statements inside select (e.g. sys_menu.nss:216) still execute.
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
                self.processes[self.running].stack.last_mut().unwrap().pc = target;
                Ok(Action::Skip)
            }
            b"return" => {
                self.return_frame()?;
                Ok(Action::Return)
            }
            b"call_chapter" | b"call_scene" => self.enter_chapter_or_scene(name, s, next),
            b"break" => {
                let top = self.processes[self.running].stack.last_mut().unwrap();
                // Native break (0x464BF0) exits whichever active while/select starts later,
                // and advances past `break` as a no-op when neither is active (sys_close.nss:78).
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
        let process = &self.processes[self.running];
        let active = process.stack.last().unwrap();
        let chapter = active.chapter;
        let locals = self
            .locals
            .get(&(chapter.instance, caller))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let resume = end + usize::from(s.get(end) == Some(&b';'));
        if let Some(spec) = lookup_command(name) {
            ensure!(
                spec.status == CommandStatus::Implemented,
                "native handler {} is pending",
                display_bytes(spec.name)
            );
            let bound = bind_command(spec, &mut args, source, locals, &self.variables, |value| {
                process.qualify(value)
            });
            let action = build_action(spec, &bound)?;
            if self.scene.is_some() {
                let prefix = active.prefix.clone();
                let scope = SceneScope::new(chapter.instance, prefix.as_deref());
                let outcome =
                    self.execute_command(spec, &action, &bound, chapter, scope, resume)?;
                self.apply_outcome(outcome, resume)?;
            }
            return Ok(action);
        }
        let mut resolve =
            |string_mode, vars: &Variables| argument(&mut args, string_mode, source, locals, vars);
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
        if self.running == 0 {
            self.needs_present_process_sync = true;
        }
        Ok(Action::Call(target))
    }

    fn execute_command(
        &mut self,
        spec: &CommandSpec,
        action: &Action,
        bound: &BoundArgs,
        chapter: Chapter,
        scope: SceneScope<'_>,
        resume: usize,
    ) -> Result<CommandOutcome> {
        match spec.id {
            CommandId::CreateTexture => {
                let Action::CreateTexture(args) = action else {
                    unreachable!()
                };
                let gallery = {
                    let scene = self.scene.as_mut().unwrap();
                    let audio = self.host.audio_mut();
                    scene.create_texture(scope, args, audio)?
                };
                if let Some(flag) = gallery {
                    // Native 0x450690 ignores allocation failure if the 2048-slot `#` table is full.
                    let _ = self.variables.set(&flag, Value::Number(1.0));
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateClipTexture => {
                let gallery = {
                    let scene = self.scene.as_mut().unwrap();
                    let audio = self.host.audio_mut();
                    scene.create_clip_texture(
                        scope,
                        bound.get_or_empty(0),
                        bound.get_or_empty(1),
                        bound.get_or_empty(2),
                        bound.get_or_empty(3),
                        bound.get_or_empty(4),
                        bound.get_or_empty(5),
                        bound.get_or_empty(6),
                        bound.get_or_empty(7),
                        bound.get_or_empty(8),
                        audio,
                    )?
                };
                if let Some(flag) = gallery {
                    let _ = self.variables.set(&flag, Value::Number(1.0));
                }
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadImage => {
                let gallery = {
                    let scene = self.scene.as_mut().unwrap();
                    let audio = self.host.audio_mut();
                    scene.load_image(scope, bound.get_or_empty(0), bound.get_or_empty(1), audio)?
                };
                if let Some(flag) = gallery {
                    let _ = self.variables.set(&flag, Value::Number(1.0));
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadClipImage => {
                let gallery = {
                    let scene = self.scene.as_mut().unwrap();
                    let audio = self.host.audio_mut();
                    scene.load_clip_image(
                        scope,
                        bound.get_or_empty(0),
                        bound.get_or_empty(1),
                        bound.get_or_empty(2),
                        bound.get_or_empty(3),
                        bound.get_or_empty(4),
                        bound.get_or_empty(5),
                        audio,
                    )?
                };
                if let Some(flag) = gallery {
                    let _ = self.variables.set(&flag, Value::Number(1.0));
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadColor => {
                let scene = self.scene.as_mut().unwrap();
                scene.load_color(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                    bound.get_or_empty(3),
                    self.host.audio_mut(),
                )?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadFont => {
                let Action::LoadFont(args) = action else {
                    unreachable!()
                };
                let scene = self.scene.as_mut().unwrap();
                scene.load_font(scope, args, self.host.audio_mut())?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::Fade => {
                let Action::Fade(args) = action else {
                    unreachable!()
                };
                let vars = &self.variables;
                let resolve_var = |name: &[u8]| resolve_var_f64(vars, name);
                self.scene
                    .as_mut()
                    .unwrap()
                    .fade_with_vars(scope, args, &resolve_var)?;
                Ok(inline_action_wait(
                    chapter.instance,
                    &args.target,
                    ActionMask::FADE,
                    args.wait.as_deref().unwrap_or_default(),
                ))
            }
            CommandId::CreateColor => {
                let Action::CreateColor(args) = action else {
                    unreachable!()
                };
                let scene = self.scene.as_mut().unwrap();
                scene.create_color(scope, args, self.host.audio_mut())?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateWindow => {
                let scene = self.scene.as_mut().unwrap();
                scene.create_window(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                    bound.get_or_empty(3),
                    bound.get_or_empty(4),
                    bound.get_or_empty(5),
                    bound.get(6),
                    self.host.audio_mut(),
                )?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateSound => {
                let Action::CreateSound {
                    name,
                    category,
                    path,
                } = action
                else {
                    unreachable!()
                };
                let scene = self.scene.as_mut().unwrap();
                scene.create_sound(scope, name, category, path, self.host.audio_mut())?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetFont => {
                let scene = self.scene.as_mut().unwrap();
                scene.set_font(
                    bound.get(0),
                    bound.get(1),
                    bound.get(2),
                    bound.get(3),
                    bound.get(4),
                    bound.get(5),
                )?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateText => {
                let vars = &self.variables;
                let resolve_var = |var_name: &[u8]| vars.get(var_name).map(Value::token);
                let scene = self.scene.as_mut().unwrap();
                scene.create_text(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                    bound.get_or_empty(3),
                    bound.get_or_empty(4),
                    bound.get_or_empty(5),
                    bound.get_or_empty(6),
                    &resolve_var,
                    self.host.audio_mut(),
                )?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadText => {
                let frame_name = bound.get_or_empty(0);
                let box_name = bound.get_or_empty(1);
                let raw_pattern = bound.get_or_empty(2);
                let stripped = raw_pattern.strip_prefix(b"@").unwrap_or(raw_pattern);
                let (prefix, is_wildcard) = match stripped.iter().position(|&b| b == b'*') {
                    Some(star) => (&stripped[..star], true),
                    None => (stripped, false),
                };
                let box_w = bound
                    .get(3)
                    .and_then(integer_token)
                    .filter(|&v| v > 0)
                    .unwrap_or(800);
                let box_h = bound
                    .get(4)
                    .and_then(integer_token)
                    .filter(|&v| v > 0)
                    .unwrap_or(600);
                let x_spacing = bound
                    .get(5)
                    .filter(|s| !s.eq_ignore_ascii_case(b"null"))
                    .and_then(integer_token)
                    .unwrap_or(self.config.margin_line);
                let y_spacing = bound
                    .get(6)
                    .filter(|s| !s.eq_ignore_ascii_case(b"null"))
                    .and_then(integer_token)
                    .unwrap_or(self.config.margin_row);

                // Prefer a matching frame currently active on the foreground stack, else scan chapter.
                let active_match = self.processes.first().and_then(|p| {
                    p.stack.iter().rev().find_map(|a| {
                        let f = &self.sources.files[a.id.slot].frames[a.id.frame];
                        (a.chapter == chapter && f.name == frame_name).then_some(a.id)
                    })
                });
                let target_frame = active_match.or_else(|| {
                    chapter.slots().find_map(|slot| {
                        self.sources.files[slot].frames.iter().enumerate().find_map(
                            |(frame_idx, f)| {
                                (f.name == frame_name).then_some(FrameId {
                                    slot,
                                    frame: frame_idx,
                                })
                            },
                        )
                    })
                });
                if let Some(fid) = target_frame {
                    let file = Arc::clone(&self.sources.files[fid.slot]);
                    let frame = &file.frames[fid.frame];
                    let matched: Vec<_> = frame
                        .labels
                        .iter()
                        .filter(|l| {
                            l.box_name == box_name
                                && if is_wildcard {
                                    l.text_id.starts_with(prefix)
                                } else {
                                    l.text_id == prefix
                                }
                        })
                        .collect();
                    let source_file = script_basename(&file.path);
                    let vars = &self.variables;
                    let resolve_var = |var_name: &[u8]| vars.get(var_name).map(Value::token);
                    let scene = self.scene.as_mut().unwrap();
                    let audio = self.host.audio_mut();
                    for label in matched {
                        let end =
                            if file.bytes.get(label.end..).is_some_and(|s| {
                                s.len() >= 6 && s[..6].eq_ignore_ascii_case(b"</pre>")
                            }) {
                                label.end
                            } else {
                                label.end.saturating_add(1).min(file.bytes.len())
                            };
                        let raw_bytes = if label.start <= end && end <= file.bytes.len() {
                            &file.bytes[label.start..end]
                        } else {
                            &[]
                        };
                        scene.load_text_label(
                            scope,
                            frame_name,
                            box_name,
                            &label.text_id,
                            source_file,
                            fid.slot,
                            raw_bytes,
                            label.start,
                            box_w,
                            box_h,
                            x_spacing,
                            y_spacing,
                            &resolve_var,
                            audio,
                        )?;
                    }
                    self.reconcile_inline_workers();
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetBaseTextInterval => {
                let ms = decimal(bound.get_or_empty(0));
                if ms >= 0 {
                    self.system.text_interval = ms;
                    let _ = self
                        .variables
                        .set(b"$SYSTEM_text_interval", Value::Number(f64::from(ms)));
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::MoviePlay => {
                let path = bound.get_or_empty(0);
                let allow_interrupt = bound
                    .get(1)
                    .is_some_and(|v| v.eq_ignore_ascii_case(b"true"));
                if path.is_empty() {
                    return Ok(CommandOutcome::Continue);
                }
                let Some(vfs) = &self.vfs else {
                    return Ok(CommandOutcome::Continue);
                };
                let Some(file) = vfs.find_loose(path)? else {
                    return Ok(CommandOutcome::Continue);
                };
                let saved_skip = self.system.skip;
                let now = self.now_ms;
                let Some(fg) = ForegroundMovie::open(
                    &file,
                    path.to_vec(),
                    allow_interrupt,
                    saved_skip,
                    now,
                    self.host.audio_mut(),
                )?
                else {
                    return Ok(CommandOutcome::Continue);
                };
                self.system.skip = 0;
                if self.variables.get(b"$SYSTEM_skip").is_some() {
                    let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
                }
                if let Some(scene) = &mut self.scene {
                    if let Some(mut prev) = scene.foreground_movie.take() {
                        prev.stop(self.host.audio_mut());
                    }
                    scene.foreground_movie = Some(fg);
                }
                Ok(CommandOutcome::Wait(WaitKind::Movie))
            }
            CommandId::Request => {
                let Action::Request { target, verb } = action else {
                    unreachable!()
                };
                let scene = self.scene.as_mut().unwrap();
                scene.request(scope, target, bound.get(1), self.host.audio_mut())?;
                if matches!(verb.as_slice(), b"Enter" | b"PushText") {
                    self.tick_texts()?;
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetVolume => {
                let Action::SetVolume {
                    target,
                    duration_ms,
                    volume,
                    ease,
                } = action
                else {
                    unreachable!()
                };
                let scene = self.scene.as_mut().unwrap();
                scene.set_volume(
                    scope,
                    target,
                    *duration_ms,
                    *volume,
                    ease.as_deref(),
                    self.host.audio_mut(),
                );
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetPan => {
                if let Some(value) = parse_relative_int(bound.get_or_empty(2), &self.variables) {
                    let scene = self.scene.as_mut().unwrap();
                    scene.set_pan(
                        scope,
                        bound.get_or_empty(0),
                        decimal(bound.get_or_empty(1)),
                        value,
                        bound.get(3),
                        self.host.audio_mut(),
                    );
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetFrequency => {
                if let Some(value) = parse_relative_int(bound.get_or_empty(2), &self.variables) {
                    let scene = self.scene.as_mut().unwrap();
                    scene.set_frequency(
                        scope,
                        bound.get_or_empty(0),
                        decimal(bound.get_or_empty(1)),
                        value,
                        bound.get(3),
                        self.host.audio_mut(),
                    );
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetVertex => {
                self.scene.as_mut().unwrap().set_vertex(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                );
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetAlias => {
                let Action::SetAlias { target, .. } = action else {
                    unreachable!()
                };
                self.scene
                    .as_mut()
                    .unwrap()
                    .set_alias(scope, target, bound.get(1))?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetStream => {
                let target = bound.get_or_empty(0);
                let ms = decimal(bound.get_or_empty(1));
                let scene = self.scene.as_mut().unwrap();
                scene.set_stream(scope, target, ms, self.host.audio_mut())?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetLoopPoint => {
                let Action::SetLoopPoint {
                    target,
                    start_ms,
                    end_ms,
                } = action
                else {
                    unreachable!()
                };
                let scene = self.scene.as_mut().unwrap();
                scene.set_loop_point(scope, target, *start_ms, *end_ms, self.host.audio_mut())?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::ClearScore => {
                self.variables.clear_score(bound.get_or_empty(0));
                Ok(CommandOutcome::Continue)
            }
            CommandId::ClearBacklog => {
                self.backlog.clear();
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetBacklog => {
                self.backlog
                    .push(bound.get_or_empty(0), bound.get(1), bound.get(2));
                Ok(CommandOutcome::Continue)
            }
            CommandId::Save => {
                let slot = decimal(bound.get_or_empty(0));
                if slot == 0 {
                    self.save_common()?;
                } else if (1..=9999).contains(&slot) {
                    let snapshot = Snapshot::capture(self, Some(resume))?;
                    let bytes = snapshot.to_json_bytes()?;
                    self.host.write_save(slot as u32, &bytes)?;
                    self.save_common()?;
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::Load => {
                let slot = decimal(bound.get_or_empty(0));
                let delete_after = bound
                    .get(1)
                    .is_some_and(|v| v.eq_ignore_ascii_case(b"true"));
                if (1..=9999).contains(&slot) {
                    Ok(CommandOutcome::LoadSave {
                        slot: slot as u32,
                        delete_after,
                    })
                } else {
                    Ok(CommandOutcome::Continue)
                }
            }
            CommandId::DeleteSaveFile => {
                let slot = decimal(bound.get_or_empty(0));
                if (1..=9999).contains(&slot) {
                    self.host.delete_save(slot as u32)?;
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::Reset => Ok(CommandOutcome::Reset),
            CommandId::Exit => Ok(CommandOutcome::Exit),
            CommandId::Wait => {
                let raw = parse_duration(bound.get_or_empty(0));
                let mult = self.system.play_speed_multiplier();
                let ms = if (mult - 1.0).abs() < f64::EPSILON || raw == 0 {
                    raw
                } else {
                    ((raw as f64) / mult).floor().max(1.0) as u64
                };
                Ok(CommandOutcome::Wait(WaitKind::Time { ms }))
            }
            CommandId::WaitKey => {
                if self.system.skip != 0 {
                    return Ok(CommandOutcome::Continue);
                }
                // A numeric zero polls immediately; an omitted or nonnumeric (or -1)
                // operand passes INFINITE to the original Win32 key wait.
                let timeout_ms = integer_token(bound.get_or_empty(0))
                    .filter(|&n| n != -1)
                    .map(|n| u64::from(n as u32));
                Ok(CommandOutcome::Wait(WaitKind::Key { timeout_ms }))
            }
            CommandId::WaitAction
            | CommandId::WaitPlay
            | CommandId::WaitFade
            | CommandId::WaitMove
            | CommandId::WaitZoom
            | CommandId::WaitRotate
            | CommandId::WaitShake
            | CommandId::WaitText => {
                let mask = match spec.id {
                    CommandId::WaitAction | CommandId::WaitPlay => ActionMask::ALL,
                    CommandId::WaitFade => ActionMask::FADE,
                    CommandId::WaitMove => ActionMask::MOVE,
                    CommandId::WaitZoom => ActionMask::ZOOM,
                    CommandId::WaitRotate => ActionMask::ROTATE,
                    CommandId::WaitShake => ActionMask::SHAKE,
                    CommandId::WaitText => ActionMask::TEXT,
                    _ => unreachable!(),
                };
                Ok(standalone_action_wait(
                    chapter.instance,
                    bound.get_or_empty(0),
                    mask,
                    bound.get(1),
                ))
            }
            CommandId::CreateProcess => {
                // The native handler advances without registering an object
                // when it cannot find the requested cut or function.
                if self
                    .sources
                    .process_frame(chapter, bound.get_or_empty(4))
                    .is_some()
                {
                    let Action::Command { name, args } = action else {
                        unreachable!()
                    };
                    let scene = self.scene.as_mut().unwrap();
                    scene.execute_command_in(scope, name, args, self.host.audio_mut())?;
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::Draw => Ok(CommandOutcome::Continue),
            CommandId::Move
            | CommandId::MoveCube
            | CommandId::MoveCamera
            | CommandId::Zoom
            | CommandId::Rotate
            | CommandId::Shake
            | CommandId::BezierMove
            | CommandId::DrawTransition => {
                let Action::Command { name, args } = action else {
                    unreachable!()
                };
                let vars = &self.variables;
                let resolve_var = |var_name: &[u8]| resolve_var_f64(vars, var_name);
                let scene = self.scene.as_mut().unwrap();
                scene.execute_command_with_vars(
                    scope,
                    name,
                    args,
                    &resolve_var,
                    self.host.audio_mut(),
                )?;
                let (mask, wait_index) = match spec.id {
                    CommandId::Move => (ActionMask::MOVE, 5),
                    CommandId::MoveCube | CommandId::MoveCamera => (ActionMask::MOVE, 6),
                    CommandId::Zoom => (ActionMask::ZOOM, 5),
                    CommandId::Rotate => (ActionMask::ROTATE, 6),
                    CommandId::Shake => (ActionMask::SHAKE, 8),
                    CommandId::BezierMove => (ActionMask::MOVE, 4),
                    CommandId::DrawTransition => (ActionMask::TRANSITION, 7),
                    _ => unreachable!(),
                };
                Ok(inline_action_wait(
                    chapter.instance,
                    bound.get_or_empty(0),
                    mask,
                    bound.get_or_empty(wait_index),
                ))
            }
            CommandId::Delete => {
                let Action::Command { name, args } = action else {
                    unreachable!()
                };
                let scene = self.scene.as_mut().unwrap();
                scene.execute_command_in(scope, name, args, self.host.audio_mut())?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateCamera
            | CommandId::CreateChoice
            | CommandId::CreateCube
            | CommandId::CreateEffect
            | CommandId::CreateMask
            | CommandId::CreateMovie
            | CommandId::CreateName
            | CommandId::Disable
            | CommandId::DrawEffect
            | CommandId::SetBlur
            | CommandId::SetChip
            | CommandId::SetFov
            | CommandId::SetImage
            | CommandId::SetLoop
            | CommandId::SetNextFocus
            | CommandId::SetShade
            | CommandId::SetTone => {
                let Action::Command { name, args } = action else {
                    unreachable!()
                };
                let vars = &self.variables;
                let resolve_var = |var_name: &[u8]| resolve_var_f64(vars, var_name);
                let scene = self.scene.as_mut().unwrap();
                scene.execute_command_with_vars(
                    scope,
                    name,
                    args,
                    &resolve_var,
                    self.host.audio_mut(),
                )?;
                if matches!(
                    spec.id,
                    CommandId::CreateCamera
                        | CommandId::CreateCube
                        | CommandId::CreateEffect
                        | CommandId::CreateMask
                        | CommandId::CreateMovie
                ) {
                    self.reconcile_inline_workers();
                }
                Ok(CommandOutcome::Continue)
            }
            _ => bail!("native handler {} is pending", display_bytes(spec.name)),
        }
    }

    pub(crate) fn apply_system_hooks(&mut self, writes: &[(Vec<u8>, Value)]) {
        self.apply_system_hooks_inner(writes, true);
    }

    /// Rebuild `SystemState` from all live `#SYSTEM_*` and `$SYSTEM_*` variables (after `Load`
    /// or `load_common`) and emit only the host-visible diffs and audio category gains.
    pub(crate) fn rebuild_system_state_and_reconcile_host(&mut self) {
        self.variables
            .set_max_texture_size(self.host.display_profile().clamped_max_texture_size());
        let prev_window_full = self.system.window_full;
        let prev_show_cursor = self.system.show_cursor;
        let prev_video_aspect = self.system.video_aspect_fixed;
        self.system = SystemState::from_config(&self.config);
        let mut system_writes = self.variables.system_entries();
        // Apply `SYSTEM_show_cursor` before `SYSTEM_break_play_movie` so its native fallthrough
        // does not clobber an explicit `SYSTEM_break_play_movie` value, and apply lock flags last
        // so active locks enforce their invariants regardless of variable name sort order.
        system_writes.sort_by_key(|(name, _)| {
            let rank = match name.get(1..) {
                Some(b"SYSTEM_show_cursor") => 0u8,
                Some(
                    b"SYSTEM_break_play_movie"
                    | b"SYSTEM_menu_lock"
                    | b"SYSTEM_skip_lock"
                    | b"SYSTEM_text_erase_lock",
                ) => 2u8,
                _ => 1u8,
            };
            (rank, name.clone())
        });
        self.apply_system_hooks_inner(&system_writes, false);
        if self.system.window_full != prev_window_full {
            self.host
                .on_request(HostRequest::SetFullscreen(self.system.window_full));
        }
        if self.system.show_cursor != prev_show_cursor {
            self.host
                .on_request(HostRequest::SetCursorVisible(self.system.show_cursor));
        }
        if self.system.video_aspect_fixed != prev_video_aspect {
            self.host.on_request(HostRequest::SetVideoAspectMode(
                self.system.video_aspect_fixed,
            ));
        }
        let audio = self.host.audio_mut();
        audio.set_category_gain(
            Category::Bgm,
            self.system.sound_bgm,
            self.system.sound_volume_bgm,
        );
        audio.set_category_gain(
            Category::Se,
            self.system.sound_se,
            self.system.sound_volume_se,
        );
        audio.set_category_gain(
            Category::Voice,
            self.system.sound_voice,
            self.system.sound_volume_voice,
        );
        if let Some(scene) = &mut self.scene {
            scene.text_erase = self.system.text_erase;
        }
    }

    fn apply_system_hooks_inner(&mut self, writes: &[(Vec<u8>, Value)], emit_side_effects: bool) {
        for (name, value) in writes {
            let Some(prop) = name.get(1..) else {
                continue;
            };
            match prop {
                b"SYSTEM_play_speed" => {
                    self.system.play_speed = value_as_f64(value);
                }
                b"SYSTEM_sound_bgm" => {
                    self.system.sound_bgm = value_as_bool(value);
                    if emit_side_effects {
                        self.host.audio_mut().set_category_gain(
                            Category::Bgm,
                            self.system.sound_bgm,
                            self.system.sound_volume_bgm,
                        );
                    }
                }
                b"SYSTEM_sound_se" => {
                    self.system.sound_se = value_as_bool(value);
                    if emit_side_effects {
                        self.host.audio_mut().set_category_gain(
                            Category::Se,
                            self.system.sound_se,
                            self.system.sound_volume_se,
                        );
                    }
                }
                b"SYSTEM_sound_voice" => {
                    self.system.sound_voice = value_as_bool(value);
                    if emit_side_effects {
                        self.host.audio_mut().set_category_gain(
                            Category::Voice,
                            self.system.sound_voice,
                            self.system.sound_volume_voice,
                        );
                    }
                }
                b"SYSTEM_sound_volume_bgm" => {
                    self.system.sound_volume_bgm = value_as_i32(value).clamp(0, 1000);
                    if emit_side_effects {
                        self.host.audio_mut().set_category_gain(
                            Category::Bgm,
                            self.system.sound_bgm,
                            self.system.sound_volume_bgm,
                        );
                    }
                }
                b"SYSTEM_sound_volume_se" => {
                    self.system.sound_volume_se = value_as_i32(value).clamp(0, 1000);
                    if emit_side_effects {
                        self.host.audio_mut().set_category_gain(
                            Category::Se,
                            self.system.sound_se,
                            self.system.sound_volume_se,
                        );
                    }
                }
                b"SYSTEM_sound_volume_voice" => {
                    self.system.sound_volume_voice = value_as_i32(value).clamp(0, 1000);
                    if emit_side_effects {
                        self.host.audio_mut().set_category_gain(
                            Category::Voice,
                            self.system.sound_voice,
                            self.system.sound_volume_voice,
                        );
                    }
                }
                b"SYSTEM_window_full" => {
                    let full = value_as_bool(value);
                    if full != self.system.window_full {
                        self.system.window_full = full;
                        if emit_side_effects {
                            self.host.on_request(HostRequest::SetFullscreen(full));
                        }
                    }
                }
                b"SYSTEM_menu_lock" => {
                    self.system.menu_lock = value_as_bool(value);
                    if self.system.menu_lock {
                        self.system.skip = 0;
                        if emit_side_effects && self.variables.get(b"$SYSTEM_skip").is_some() {
                            let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
                        }
                        self.system.text_erase = false;
                        if let Some(scene) = &mut self.scene {
                            scene.text_erase = false;
                        }
                        if emit_side_effects && self.variables.get(b"$SYSTEM_text_erase").is_some()
                        {
                            let _ = self
                                .variables
                                .set(b"$SYSTEM_text_erase", Value::Number(0.0));
                        }
                    }
                }
                b"SYSTEM_backlog_lock" => {
                    self.system.backlog_lock = value_as_bool(value);
                }
                b"SYSTEM_text_auto" => {
                    if self.system.text_auto_lock {
                        self.system.text_auto = false;
                        if emit_side_effects && self.variables.get(b"$SYSTEM_text_auto").is_some() {
                            let _ = self.variables.set(b"$SYSTEM_text_auto", Value::Number(0.0));
                        }
                    } else {
                        self.system.text_auto = value_as_bool(value);
                    }
                }
                b"SYSTEM_text_auto_lock" => {
                    self.system.text_auto_lock = value_as_bool(value);
                    if self.system.text_auto_lock {
                        self.system.text_auto = false;
                        if emit_side_effects && self.variables.get(b"$SYSTEM_text_auto").is_some() {
                            let _ = self.variables.set(b"$SYSTEM_text_auto", Value::Number(0.0));
                        }
                    }
                }
                b"SYSTEM_text_speed" => {
                    self.system.text_speed = value_as_f64(value) / 1000.0;
                }
                b"SYSTEM_text_erase" => {
                    if self.system.text_erase_lock || self.system.menu_lock {
                        self.system.text_erase = false;
                        if emit_side_effects && self.variables.get(b"$SYSTEM_text_erase").is_some()
                        {
                            let _ = self
                                .variables
                                .set(b"$SYSTEM_text_erase", Value::Number(0.0));
                        }
                    } else {
                        self.system.text_erase = value_as_bool(value);
                    }
                    if let Some(scene) = &mut self.scene {
                        scene.text_erase = self.system.text_erase;
                    }
                }
                b"SYSTEM_text_erase_lock" => {
                    self.system.text_erase_lock = value_as_bool(value);
                    if self.system.text_erase_lock {
                        self.system.text_erase = false;
                        if let Some(scene) = &mut self.scene {
                            scene.text_erase = false;
                        }
                        if emit_side_effects && self.variables.get(b"$SYSTEM_text_erase").is_some()
                        {
                            let _ = self
                                .variables
                                .set(b"$SYSTEM_text_erase", Value::Number(0.0));
                        }
                    }
                }
                b"SYSTEM_text_interval" => {
                    self.system.text_interval = value_as_i32(value);
                }
                b"SYSTEM_skip" => {
                    let prev_skip = self.system.skip;
                    if self.system.skip_lock || self.system.menu_lock {
                        self.system.skip = 0;
                        if emit_side_effects && self.variables.get(b"$SYSTEM_skip").is_some() {
                            let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
                        }
                    } else {
                        self.system.skip = value_as_i32(value);
                        if emit_side_effects && prev_skip == 0 && self.system.skip != 0 {
                            self.wake_time_waits_for_skip();
                        }
                    }
                }
                b"SYSTEM_keep_skip" => {
                    self.system.keep_skip = value_as_bool(value);
                }
                b"SYSTEM_skip_absolute" => {
                    self.system.skip_absolute = value_as_bool(value);
                }
                b"SYSTEM_skip_lock" => {
                    self.system.skip_lock = value_as_bool(value);
                    if self.system.skip_lock {
                        self.system.skip = 0;
                        if emit_side_effects && self.variables.get(b"$SYSTEM_skip").is_some() {
                            let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
                        }
                    }
                }
                b"SYSTEM_voice_enable_list" => {
                    self.system.voice_enable_list = value_as_bytes(value);
                }
                b"SYSTEM_voice_enable_another" => {
                    self.system.voice_enable_another = value_as_i32(value);
                }
                b"SYSTEM_product_code" => {
                    self.system.product_code = value_as_bytes(value);
                }
                b"SYSTEM_current_path" => {
                    self.system.current_path = value_as_bytes(value);
                }
                b"SYSTEM_spt_name" => {
                    self.system.spt_name = value_as_bytes(value);
                }
                b"SYSTEM_auto_wait_per_character" => {
                    self.system.auto_wait_per_character = value_as_i32(value);
                }
                b"SYSTEM_auto_text_break_voice" => {
                    self.system.auto_text_break_voice = value_as_bool(value);
                }
                b"SYSTEM_click_break_voice" => {
                    self.system.click_break_voice = value_as_bool(value);
                }
                b"SYSTEM_save_last_select" => {
                    self.system.save_last_select = value_as_i32(value);
                }
                b"SYSTEM_last_text" => {
                    let mut bytes = value_as_bytes(value);
                    bytes.truncate(512);
                    self.system.last_text = bytes;
                }
                b"SYSTEM_show_cursor" => {
                    let visible = value_as_bool(value);
                    self.system.show_cursor = visible;
                    // Native 0x468BEE falls through into 0x468C18 (`break_play_movie`).
                    self.system.break_play_movie = visible;
                    if emit_side_effects {
                        self.host.on_request(HostRequest::SetCursorVisible(visible));
                    }
                }
                b"SYSTEM_break_play_movie" => {
                    self.system.break_play_movie = value_as_bool(value);
                }
                b"SYSTEM_low_thread_priority" => {
                    let level = value_as_i32(value);
                    if level == 0 || level == 1 {
                        self.system.low_thread_priority = level == 1;
                    }
                }
                b"SYSTEM_video_aspect_fixed" => {
                    let mode = value_as_i32(value);
                    // Native 0x468CB6 requires Direct3D HAL for mode 1 and resets invalid modes to 0.
                    if mode == 1 && !self.host.display_profile().direct3d_hal {
                        let _ = self.variables.set(name, Value::Number(0.0));
                    } else {
                        let effective = if matches!(mode, 1..=3) {
                            mode
                        } else {
                            let _ = self.variables.set(name, Value::Number(0.0));
                            0
                        };
                        self.system.video_aspect_fixed = effective;
                        if emit_side_effects {
                            self.host
                                .on_request(HostRequest::SetVideoAspectMode(effective));
                        }
                    }
                }
                b"SYSTEM_save_lock" => {
                    self.system.save_lock = value_as_bool(value);
                }
                b"SYSTEM_load_lock" => {
                    self.system.load_lock = value_as_bool(value);
                }
                b"SYSTEM_position_x_text_icon" => {
                    self.system.position_x_text_icon = value_as_i32(value);
                }
                b"SYSTEM_position_y_text_icon" => {
                    self.system.position_y_text_icon = value_as_i32(value);
                }
                b"SYSTEM_script_close" => {
                    self.system.script_close = value_as_bytes(value);
                }
                b"SYSTEM_script_menu" => {
                    self.system.script_menu = value_as_bytes(value);
                }
                b"SYSTEM_script_save" => {
                    self.system.script_save = value_as_bytes(value);
                }
                b"SYSTEM_script_load" => {
                    self.system.script_load = value_as_bytes(value);
                }
                b"SYSTEM_script_config" => {
                    self.system.script_config = value_as_bytes(value);
                }
                b"SYSTEM_script_return" => {
                    self.system.script_return = value_as_bytes(value);
                }
                b"SYSTEM_script_reset" => {
                    self.system.script_reset = value_as_bytes(value);
                }
                b"SYSTEM_script_debug" => {
                    self.system.script_debug = value_as_bytes(value);
                }
                // Unrecognized SYSTEM_* names (e.g. `#SYSTEM_loading_image_x`) are safely ignored,
                // matching native `0x466FA0`.
                _ => {}
            }
        }
    }
}

fn resolve_var_f64(vars: &Variables, name: &[u8]) -> Option<f64> {
    match vars.get(name)? {
        Value::Number(n) => Some(*n),
        Value::Text(bytes) => Some(f64::from(decimal(bytes))),
    }
}

fn value_as_f64(value: &Value) -> f64 {
    match value {
        Value::Number(n) => *n,
        Value::Text(_) => 0.0,
    }
}

fn value_as_i32(value: &Value) -> i32 {
    value_as_f64(value) as i32
}

fn value_as_bool(value: &Value) -> bool {
    value_as_i32(value) != 0
}

fn value_as_bytes(value: &Value) -> Vec<u8> {
    match value {
        Value::Text(bytes) => bytes.clone(),
        Value::Number(_) => Vec::new(),
    }
}

/// Resolve absolute `<n>`, relative `@<n>`, or relative `@$var` / `@#var` operands
/// for `SetPan` (`0x460C30`) and `SetFrequency` (`0x460D70`). Returns `None` if a
/// referenced variable does not exist (matching native silent no-op).
fn parse_relative_int(token: &[u8], vars: &Variables) -> Option<RelativeInt> {
    if let Some(rest) = token.strip_prefix(b"@") {
        if variable(rest) {
            let value = vars.get(rest)?;
            let delta = match value {
                Value::Number(n) => *n as i32,
                Value::Text(bytes) => decimal(bytes),
            };
            Some(RelativeInt::Relative(delta))
        } else {
            Some(RelativeInt::Relative(decimal(rest)))
        }
    } else {
        Some(RelativeInt::Absolute(decimal(token)))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn deleted_processes_reclaim_worker_slots() -> Result<()> {
        let dir = tempdir()?;
        fs::write(
            dir.path().join("test.nss"),
            br#"
chapter main {
    while ($i < 20) {
        $i += 1;
        $name = "p" + $i;
        CreateProcess($name, 0, 0, 0, "Worker");
        Request($name, Start);
        Delete($name);
    }
    $done = 1;
}
function Worker() {
    Wait(100);
}
"#,
        )?;
        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
        let mut vm = Vm::with_vfs(&ctx, vfs);
        for _ in 0..400 {
            if vm.step()?.is_none() {
                break;
            }
        }
        assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
        assert_eq!(vm.variables.get(b"$i"), Some(&Value::Number(20.0)));
        assert_eq!(vm.processes.len(), 2);
        Ok(())
    }

    #[test]
    fn apply_outcome_handles_all_wait_and_control_variants() -> Result<()> {
        let dir = tempdir()?;
        fs::write(
            dir.path().join("test.nss"),
            br#"
chapter main {
    CreateColor("box", 1, 0, 0, 4, 2, WHITE);
    Fade("box", 100, 0, null, false);
    $a = 1;
    $b = 2;
}
"#,
        )?;
        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"test.nss", b"main")?;
        let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
        vm.step()?.unwrap(); // CreateColor
        vm.step()?.unwrap(); // Fade (100 ms non-blocking)
        let resume = vm.position().unwrap().1;

        // WaitKind::Action with an unmatching mask (MOVE) resumes immediately.
        vm.apply_outcome(
            CommandOutcome::Wait(WaitKind::Action {
                manager: 0,
                target: b"box".to_vec(),
                mask: ActionMask::MOVE,
                timeout_ms: None,
            }),
            resume,
        )?;
        assert_eq!(vm.next_deadline(), None);

        // WaitKind::Action with FADE | MOVE suspends until the fade finishes or times out.
        vm.apply_outcome(
            CommandOutcome::Wait(WaitKind::Action {
                manager: 0,
                target: b"box".to_vec(),
                mask: ActionMask::FADE | ActionMask::MOVE,
                timeout_ms: Some(40),
            }),
            resume,
        )?;
        assert_eq!(vm.next_deadline(), Some(40));
        vm.advance_to(40)?;
        assert_eq!(vm.next_deadline(), None);

        // LoadSave parks and reports pending without mutating state.
        let err = vm
            .apply_outcome(
                CommandOutcome::LoadSave {
                    slot: 9999,
                    delete_after: true,
                },
                resume,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("9999"), "{err}");
        assert!(vm.position().is_some());

        // Reset and Exit emit HostRequests and halt execution cleanly.
        let mut vm_reset = Vm::with_vfs(&ctx, Arc::clone(&vfs));
        let start_pc = vm_reset.position().unwrap().1;
        vm_reset.apply_outcome(CommandOutcome::Reset, start_pc)?;
        assert!(vm_reset.position().is_none());

        let mut vm_exit = Vm::with_vfs(&ctx, vfs);
        let start_pc = vm_exit.position().unwrap().1;
        vm_exit.apply_outcome(CommandOutcome::Exit, start_pc)?;
        assert!(vm_exit.position().is_none());
        Ok(())
    }
}
