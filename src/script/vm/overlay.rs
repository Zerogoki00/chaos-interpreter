use super::context::ExecutionContext;
use super::{Value, Vm};
use crate::image::ImageSurface;
use crate::scene::Scene;
use anyhow::Result;
use std::rc::Rc;
use std::sync::Arc;

impl Vm {
    /// True while a menu/close/save/load/config overlay context (`mode == 400`, display list `7`)
    /// is running on top of frozen gameplay.
    pub fn is_overlay_active(&self) -> bool {
        self.overlay.is_some()
    }

    /// Launch an overlay script (e.g. `sys_menu.nss`, `sys_close.nss`) in display list `7` / mode
    /// `400` matching native `0x45BA50` -> `0x45BB40`, freezing gameplay and capturing `VIDEO`.
    pub fn open_overlay(&mut self, script_path: &[u8], bypass_menu_lock: bool) -> Result<bool> {
        if script_path.is_empty() || self.overlay.is_some() {
            return Ok(false);
        }
        if self.system.skip != 0 {
            self.system.skip = 0;
            let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
            return Ok(false);
        }
        if !bypass_menu_lock && self.system.menu_lock {
            return Ok(false);
        }
        if self.waiting_for_movie() {
            return Ok(false);
        }

        let stripped = script_path.strip_prefix(b"file:").unwrap_or(script_path);
        let opened = match self.sources.open(self.vfs.as_deref(), stripped, b"main")? {
            Some(found) => Some(found),
            None if !stripped.starts_with(b"nss/") && !stripped.starts_with(b"nss\\") => {
                let mut prefixed = Vec::with_capacity(4 + stripped.len());
                prefixed.extend_from_slice(b"nss/");
                prefixed.extend_from_slice(stripped);
                self.sources.open(self.vfs.as_deref(), &prefixed, b"main")?
            }
            None => None,
        };
        let Some((entry_id, chapter)) = opened else {
            return Ok(false);
        };

        // Native `0x45BA50`: suspend gameplay movies/SE/voice (`0x43A640`) while keeping BGM alive,
        // then capture the frozen gameplay frame into `VIDEO`.
        let video = if let Some(gameplay_scene) = self.gameplay.scene.as_mut() {
            gameplay_scene.suspend_for_overlay(self.host.audio_mut());
            let surface = Rc::new(ImageSurface::capture_screen(&gameplay_scene.layers())?);
            gameplay_scene.set_video_capture_rc(Some(Rc::clone(&surface)));
            Some(surface)
        } else {
            None
        };
        self.video_capture = video.clone();

        let overlay_scene = self.vfs.as_ref().map(|vfs| {
            let mut scene = match self.gameplay.scene.as_ref() {
                Some(gp) => Scene::with_config_and_fonts(
                    Arc::clone(vfs),
                    self.config.clone(),
                    Rc::clone(&gp.font_engine),
                ),
                None => Scene::with_config(Arc::clone(vfs), self.config.clone()),
            };
            scene.set_video_capture_rc(video);
            scene.text_erase = self.system.text_erase;
            scene
        });

        let body = self.sources.files[entry_id.slot].frames[entry_id.frame].body;
        let mut ctx = ExecutionContext::new(entry_id, body, chapter, overlay_scene, true);
        ctx.pointer_position = self.gameplay.pointer_position;
        ctx.last_cursor = self.gameplay.last_cursor;
        self.overlay = Some(ctx);
        let _ = self.variables.set(b"$SYSTEM_intrude", Value::Number(1.0));
        Ok(true)
    }

    /// Tear down the active overlay context (`0x45BF60` exit path), releasing overlay audio and
    /// resuming gameplay movies/SE/voice (`0x43A720`).
    pub(crate) fn close_overlay(&mut self) {
        let Some(mut overlay) = self.overlay.take() else {
            return;
        };
        for process in &overlay.processes {
            self.sources.remove_extra_slots(process.chapter.instance);
            for act in &process.stack {
                self.sources.remove_extra_slots(act.chapter.instance);
            }
        }
        if let Some(scene) = overlay.scene.as_mut() {
            scene.clear_all_audio(self.host.audio_mut());
            scene.clear_inactive_focus(&[]);
        }
        for process in &mut overlay.processes {
            process.stop();
            process.inline_owner = None;
        }
        self.sync_backlog_enabled();
        let _ = self.variables.set(b"$SYSTEM_intrude", Value::Number(0.0));
        self.video_capture = None;
        if let Some(gameplay_scene) = self.gameplay.scene.as_mut() {
            gameplay_scene.set_video_capture_rc(None);
            gameplay_scene.resume_from_overlay(self.host.audio_mut());
        }
    }

    /// Handle right mouse click matching native `0x459DB0`:
    /// 1. Cancel active skip (`$SYSTEM_skip = 0`) and return.
    /// 2. If `$SYSTEM_backlog_enable` is active (and unlocked), clear it (`0x402530(516)`).
    /// 3. Else in gameplay mode, launch `script_menu` overlay when unlocked (`0x45BA50`);
    ///    when already in overlay mode, clear active `$SYSTEM_menu_enable` (`0x466F60`).
    /// 4. Set `$SYSTEM_r_button_down = 1` and wake active `select` waits.
    pub fn right_click(&mut self) -> Result<()> {
        if self.system.skip != 0 {
            self.system.skip = 0;
            let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
            return Ok(());
        }
        let live_flag = |name: &[u8], cached: bool| match self.variables.get(name) {
            Some(Value::Number(n)) => *n != 0.0,
            Some(Value::Text(s)) => !s.is_empty(),
            None => cached,
        };
        let backlog_open = self.backlog.enabled() || live_flag(b"$SYSTEM_backlog_enable", false);
        let backlog_locked = live_flag(b"$SYSTEM_backlog_lock", self.system.backlog_lock);
        let menu_locked = live_flag(b"$SYSTEM_menu_lock", self.system.menu_lock);
        if backlog_open {
            if !backlog_locked {
                let _ = self
                    .variables
                    .set(b"$SYSTEM_backlog_enable", Value::Number(0.0));
            }
        } else if self.overlay.is_none() {
            if !menu_locked && !self.system.script_menu.is_empty() && !self.waiting_for_movie() {
                let script = self.system.script_menu.clone();
                let _ = self.open_overlay(&script, false)?;
            }
        } else if !menu_locked && live_flag(b"$SYSTEM_menu_enable", false) {
            let _ = self
                .variables
                .set(b"$SYSTEM_menu_enable", Value::Number(0.0));
        }
        let _ = self
            .variables
            .set(b"$SYSTEM_r_button_down", Value::Number(1.0));
        self.wake_choice_waits();
        Ok(())
    }

    /// Handle window close (`WM_CLOSE` / `Escape`) matching native `0x459A00`.
    /// Returns `true` if handled in-engine (launched `script_close` overlay or toggled
    /// `$SYSTEM_menu_close_enable`), or `false` if the host should flush common storage and exit.
    pub fn close_requested(&mut self) -> Result<bool> {
        let current = match self.variables.get(b"$SYSTEM_menu_close_enable") {
            Some(Value::Number(n)) => (*n as i32) != 0,
            _ => false,
        };
        if self.overlay.is_none() {
            if current {
                let _ = self
                    .variables
                    .set(b"$SYSTEM_menu_close_enable", Value::Number(0.0));
                self.wake_choice_waits();
                return Ok(true);
            }
            if !self.system.script_close.is_empty() {
                // Native `0x459A00` -> `0x45BA50`: when `script_close` is configured, WM_CLOSE
                // always handles the request in-engine (cancelling skip or ignoring during
                // MoviePlay rather than terminating the process).
                if self.system.skip != 0 {
                    self.system.skip = 0;
                    let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
                    return Ok(true);
                }
                if self.waiting_for_movie() {
                    return Ok(true);
                }
                let script = self.system.script_close.clone();
                if self.open_overlay(&script, true)? {
                    return Ok(true);
                }
            }
            let _ = self
                .variables
                .set(b"$SYSTEM_menu_close_enable", Value::Number(1.0));
            self.wake_choice_waits();
            Ok(false)
        } else {
            let next = if current { 0.0 } else { 1.0 };
            let _ = self
                .variables
                .set(b"$SYSTEM_menu_close_enable", Value::Number(next));
            self.wake_choice_waits();
            Ok(true)
        }
    }
}
