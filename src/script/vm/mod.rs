mod chapter;
mod commands;
mod context;
mod dispatch;
mod overlay;
mod read_text;
mod scheduler;
mod select;
mod system;

pub use super::call::{
    lookup_command, ArgMode, BoundArgs, CommandId, CommandSpec, CommandStatus, COMMANDS,
};
use super::expression::EvalContext;
pub use super::expression::{Value, Variables};
use super::{Frame, FrameId, Kind, ScriptContext, ScriptFile};
use crate::backlog::Backlog;
use crate::config::SystemConfig;
use crate::font::FontCacheStats;
use crate::host::{HeadlessHost, Host};
use crate::image::ImageSurface;
use crate::save::{CommonSnapshot, Snapshot};
use crate::scene::{
    ColorArgs, FadeArgs, FontArgs, Scene, SceneResourceCounts, SceneScope, Sound, Sounds,
    TextureArgs,
};
use crate::sound::Category;
use crate::vfs::Vfs;
use anyhow::{ensure, Context, Result};
pub(crate) use chapter::{Chapter, Sources};
pub(crate) use context::{Activation, ExecutionContext};
use dispatch::trivia;
use read_text::script_basename;
pub use read_text::ReadTextMap;
pub use scheduler::{CommandOutcome, WaitKind};
pub(crate) use scheduler::{Process, Wait, Wake};
pub(crate) use select::Selection;
use std::rc::Rc;
use std::sync::Arc;
pub use system::{SystemState, OVERLAY_PLAY_SPEED_MULTIPLIER};

#[derive(Debug, PartialEq)]
pub enum Action {
    Assign(Vec<u8>, Value),
    Branch(bool),
    Call(FrameId),
    CallChapter(FrameId),
    CallScene(FrameId),
    CallCut(FrameId),
    ShiftScene(FrameId),
    ShiftCut(FrameId),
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

pub(super) struct VmEvalContext<'a> {
    pub(super) scene: Option<&'a Scene>,
    pub(super) host: &'a dyn Host,
    pub(super) backlog: &'a Backlog,
    pub(super) scope: SceneScope<'a>,
    pub(super) file_path: &'a [u8],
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

    fn scrollbar_value(&self, target: &[u8]) -> Result<f64> {
        Ok(self
            .scene
            .map_or(0.0, |scene| scene.scrollbar_value(self.scope, target)))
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

/// Snapshot of VM cache, script-slot, process, scene, audio, backlog, and read-text occupancy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmMemoryStats {
    pub script_slots: usize,
    pub unique_script_files: usize,
    pub unique_script_bytes: usize,
    pub cached_roots: usize,
    pub extra_slot_chapters: usize,
    pub gameplay_processes: usize,
    pub active_gameplay_processes: usize,
    pub gameplay_locals: usize,
    pub gameplay_scene: SceneResourceCounts,
    pub overlay_active: bool,
    pub overlay_scene: SceneResourceCounts,
    pub audio_tracks: usize,
    pub read_text_files: usize,
    pub read_text_bytes: usize,
    pub backlog_code_units: usize,
    pub backlog_entries: usize,
    pub backlog_rows: i32,
    pub font_cache: FontCacheStats,
}

pub struct Vm {
    pub(crate) sources: Sources,
    pub(crate) vfs: Option<Arc<Vfs>>,
    pub(crate) config: SystemConfig,
    /// Primary gameplay execution context (native `0x54B754`, display list `0`).
    pub(crate) gameplay: ExecutionContext,
    /// Optional active menu/close/save/load/config overlay context (native `0x558EE4`, display list `7`, mode `400`).
    pub(crate) overlay: Option<ExecutionContext>,
    /// Monotonic host clock in milliseconds (advances continuously while gameplay's clock freezes in overlay).
    pub(crate) host_time_ms: u64,
    /// Pre-menu gameplay `VIDEO` capture shared across overlay textures and `Save()` thumbnails.
    pub(crate) video_capture: Option<Rc<ImageSurface>>,
    /// Active `$SYSTEM_last_text` CP932 buffer (capped at 120 bytes per `0x45A480`).
    pub(crate) last_text_buf: Vec<u8>,
    pub(crate) host: Box<dyn Host>,
    pub(crate) system: SystemState,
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
        let backlog = Backlog::with_config(&config);
        let scene = vfs
            .as_ref()
            .map(|v| Scene::with_config(Arc::clone(v), config.clone()));
        let gameplay = ExecutionContext::new(id, body, chapter, scene, false);
        let mut variables = Variables::default();
        variables.set_max_texture_size(host.display_profile().clamped_max_texture_size());
        let mut vm = Self {
            sources,
            vfs,
            config,
            gameplay,
            overlay: None,
            host_time_ms: 0,
            video_capture: None,
            last_text_buf: Vec::new(),
            host,
            system,
            restored_during_step: false,
            read_text: ReadTextMap::new(),
            backlog,
            variables,
        };
        vm.seed_system_common_variables();
        vm
    }

    pub(crate) fn active_ctx(&self) -> &ExecutionContext {
        self.overlay.as_ref().unwrap_or(&self.gameplay)
    }

    pub(crate) fn active_ctx_mut(&mut self) -> &mut ExecutionContext {
        self.overlay.as_mut().unwrap_or(&mut self.gameplay)
    }

    pub(crate) fn active_scene_and_host_mut(&mut self) -> (Option<&mut Scene>, &mut dyn Host) {
        let scene = match self.overlay.as_mut() {
            Some(ov) => ov.scene.as_mut(),
            None => self.gameplay.scene.as_mut(),
        };
        (scene, self.host.as_mut())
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

    /// Restart execution from `context` after `Reset()`, tearing down all active contexts and
    /// dropping the previous `Host` (and its `AudioBackend`) **before** invoking `make_host`
    /// to construct the replacement host.
    pub fn restart_with_host(
        &mut self,
        context: &ScriptContext,
        make_host: impl FnOnce() -> Box<dyn Host>,
    ) -> Result<()> {
        self.teardown_all_contexts();
        let previous = std::mem::replace(&mut self.host, Box::new(HeadlessHost::new()));
        drop(previous);
        self.host = make_host();
        self.restart_entry(context)
    }

    /// Restart execution from `context` after `Reset()`, reusing the live VM's `$` scenario
    /// variables (including `$Logo = 1`), persisted `#` common variables, `ReadTextMap`,
    /// `Host`, `SystemConfig`, and cached `FontEngine` (`0x4546D0`).
    pub fn restart_entry(&mut self, context: &ScriptContext) -> Result<()> {
        self.teardown_all_contexts();
        self.backlog.clear();
        self.video_capture = None;
        self.last_text_buf.clear();
        self.host_time_ms = 0;
        self.host.set_guest_time_ms(0);
        self.host.audio_mut().sync_clock_ms(0);
        let id = context.entry;
        let (sources, chapter) = match self.vfs.as_deref() {
            Some(vfs) => Sources::with_vfs(context, vfs),
            None => Sources::new(context),
        };
        let scene = self
            .vfs
            .as_ref()
            .map(|vfs| match self.gameplay.scene.as_ref() {
                Some(prev) => Scene::with_config_and_fonts(
                    Arc::clone(vfs),
                    self.config.clone(),
                    Rc::clone(&prev.font_engine),
                ),
                None => Scene::with_config(Arc::clone(vfs), self.config.clone()),
            });
        self.sources = sources;
        self.gameplay = ExecutionContext::new(id, context.frame(id).body, chapter, scene, false);
        self.overlay = None;
        let _ = self.load_common_into_vars();
        self.seed_system_common_variables();
        self.rebuild_system_state_after_reset();
        Ok(())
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

    /// Monotonic host/guest clock passed to `advance_to`.
    pub fn guest_time_ms(&self) -> u64 {
        self.host_time_ms
    }

    /// Frozen-during-overlay logical clock of the primary gameplay context.
    pub fn gameplay_clock_ms(&self) -> u64 {
        self.gameplay.clock_ms
    }

    /// Capture a portable versioned snapshot of the live gameplay VM, backlog, variables, and scene.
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

    /// Persist `#` common variables and global `ReadTextMap` to the host's common store.
    pub fn save_common(&mut self) -> Result<()> {
        let bytes = CommonSnapshot::capture(&self.variables, &self.read_text).to_json_bytes()?;
        self.host.write_common(&bytes)
    }

    pub(crate) fn load_common_into_vars(&mut self) -> Result<bool> {
        let Some(bytes) = self.host.read_common()? else {
            return Ok(false);
        };
        let common = CommonSnapshot::from_json_bytes(&bytes)?;
        common.restore(&mut self.variables, &mut self.read_text)?;
        self.seed_system_common_variables();
        Ok(true)
    }

    /// Load `#` common variables and global `ReadTextMap` from the host's common store if present,
    /// re-seeding default/host `#SYSTEM_*` properties and replaying reactive hooks.
    pub fn load_common(&mut self) -> Result<bool> {
        if !self.load_common_into_vars()? {
            return Ok(false);
        }
        self.rebuild_system_state_and_reconcile_host();
        Ok(true)
    }

    /// Active scene currently presented to the player (overlay scene when open, else gameplay scene).
    pub fn active_scene(&self) -> Option<&Scene> {
        self.active_ctx().scene.as_ref()
    }

    /// Alias for `active_scene()` returning the currently presented scene.
    pub fn scene(&self) -> Option<&Scene> {
        self.active_scene()
    }

    /// Underlying gameplay scene even while an overlay context is active.
    pub fn gameplay_scene(&self) -> Option<&Scene> {
        self.gameplay.scene.as_ref()
    }

    /// Snapshot the current 800 × 600 gameplay scene into the pre-menu `VIDEO` buffer (`0x4527A0`).
    pub fn capture_video(&mut self) -> Result<()> {
        if let Some(scene) = self.gameplay.scene.as_mut() {
            scene.capture_video()?;
            let captured = scene.video_capture_rc();
            self.video_capture = captured.clone();
            if let Some(ov) = &mut self.overlay {
                if let Some(ov_scene) = ov.scene.as_mut() {
                    ov_scene.set_video_capture_rc(captured);
                }
            }
        }
        Ok(())
    }

    pub fn sounds(&self) -> Option<Sounds<'_>> {
        self.scene().map(Scene::sounds)
    }

    pub fn last_step_sound(&self, name: &[u8]) -> Option<&Sound> {
        let ctx = self.active_ctx();
        let process = &ctx.processes[ctx.running];
        let manager = process
            .stack
            .last()
            .map_or(process.chapter.instance, |a| a.chapter.instance);
        ctx.scene.as_ref()?.sound_in(manager, name)
    }

    pub fn position(&self) -> Option<(FrameId, usize)> {
        self.active_ctx().processes[0]
            .stack
            .last()
            .map(|a| (a.id, a.pc))
    }

    /// Resolve any source location emitted by this VM, including returned chapters.
    pub fn file(&self, id: FrameId) -> &ScriptFile {
        &self.sources.files[id.slot]
    }

    pub fn frame(&self, id: FrameId) -> &Frame {
        &self.file(id).frames[id.frame]
    }

    /// Snapshot current memory, script-slot, scene, audio, backlog, read-text, and font-cache stats.
    pub fn memory_stats(&self) -> VmMemoryStats {
        let (unique_script_files, unique_script_bytes) = self.sources.unique_file_stats();
        let active_gameplay_processes = self
            .gameplay
            .processes
            .iter()
            .filter(|p| !p.stack.is_empty() || p.object_id.is_some() || p.inline_owner.is_some())
            .count();
        let gameplay_scene = self
            .gameplay
            .scene
            .as_ref()
            .map(Scene::resource_counts)
            .unwrap_or_default();
        let overlay_scene = self
            .overlay
            .as_ref()
            .and_then(|ov| ov.scene.as_ref())
            .map(Scene::resource_counts)
            .unwrap_or_default();
        let font_cache = self
            .gameplay
            .scene
            .as_ref()
            .map(Scene::font_cache_stats)
            .unwrap_or_default();
        VmMemoryStats {
            script_slots: self.sources.files.len(),
            unique_script_files,
            unique_script_bytes,
            cached_roots: self.sources.cached_root_count(),
            extra_slot_chapters: self.sources.extra_slot_chapter_count(),
            gameplay_processes: self.gameplay.processes.len(),
            active_gameplay_processes,
            gameplay_locals: self.gameplay.locals.len(),
            gameplay_scene,
            overlay_active: self.overlay.is_some(),
            overlay_scene,
            audio_tracks: self.host.audio().track_count(),
            read_text_files: self.read_text.file_count(),
            read_text_bytes: self.read_text.total_bytes(),
            backlog_code_units: self.backlog.code_units.len(),
            backlog_entries: self.backlog.entries.len(),
            backlog_rows: self.backlog.rows(),
            font_cache,
        }
    }

    pub fn step(&mut self) -> Result<Option<Step>> {
        self.apply_process_events()?;
        self.wake_ready();
        let running = {
            let ctx = self.active_ctx();
            let count = ctx.processes.len();
            if count == 0 {
                return Ok(None);
            }
            let Some(running) = (0..count)
                .map(|i| (ctx.next_process + i) % count)
                .find(|&i| ctx.processes[i].runnable())
            else {
                return Ok(None);
            };
            running
        };
        self.active_ctx_mut().running = running;
        self.restored_during_step = false;
        let result = self.step_current()?;
        self.apply_process_events()?;
        if !self.restored_during_step {
            let ctx = self.active_ctx_mut();
            if !ctx.processes.is_empty() {
                ctx.next_process = (running + 1) % ctx.processes.len();
            }
        }
        Ok(Some(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::ActionMask;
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
        assert_eq!(vm.gameplay.processes.len(), 2);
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

    #[test]
    fn sources_deduplicates_shared_includes_and_preserves_busy_function_dispatch() -> Result<()> {
        let dir = tempdir()?;
        let nss = dir.path().join("nss");
        fs::create_dir_all(&nss)?;
        // Shared helper with a recursive/busy-guarded function and a second overload of same name.
        fs::write(
            nss.join("shared.nss"),
            b"\nfunction Helper($n) { $hit = $hit + $n; }\n\
              function Guarded($v) { $first = $v; Guarded($second += 42); }\n",
        )?;
        fs::write(
            nss.join("ch1.nss"),
            b"#include \"nss/shared.nss\"\n\
              chapter main { Helper(10); }\n",
        )?;
        fs::write(
            nss.join("ch2.nss"),
            b"#include \"nss/shared.nss\"\n\
              chapter main { Helper(5); Guarded(7); }\n",
        )?;
        fs::write(
            nss.join("boot.nss"),
            b"#include \"nss/shared.nss\"\n\
              chapter main {\n\
                Helper(1);\n\
                call_chapter nss/ch1.nss;\n\
                call_chapter nss/ch2.nss;\n\
                call_chapter nss/ch1.nss;\n\
              }\n",
        )?;

        let vfs = Vfs::mount(dir.path())?;
        let ctx = ScriptContext::load(&vfs, b"nss/boot.nss", b"main")?;
        let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
        for _ in 0..200 {
            if vm.step()?.is_none() {
                break;
            }
        }
        assert_eq!(vm.variables.get(b"$hit"), Some(&Value::Number(26.0)));
        assert_eq!(vm.variables.get(b"$first"), Some(&Value::Number(7.0)));
        // When Guarded() recursively calls Guarded($second = 42), busy fallback must advance to `(`
        // and still evaluate `$second = 42`!
        assert_eq!(vm.variables.get(b"$second"), Some(&Value::Number(42.0)));

        let mem = vm.memory_stats();
        // 3 distinct chapter roots (boot, ch1, ch2), each with 2 slots (root + shared.nss) = 6 slots,
        // while `shared.nss` shares ONE Arc<ScriptFile> across all 3 -> only 4 unique ScriptFiles!
        assert_eq!(mem.cached_roots, 3);
        assert_eq!(mem.script_slots, 6);
        assert_eq!(mem.unique_script_files, 4);
        assert_eq!(vm.sources.first_slot_by_basename(b"shared.nss"), Some(1));
        assert_eq!(vm.sources.first_slot_by_basename(b"ch1.nss"), Some(2));
        assert_eq!(vm.sources.first_slot_by_basename(b"ch2.nss"), Some(4));
        Ok(())
    }
}
