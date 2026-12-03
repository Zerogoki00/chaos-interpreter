use super::{Value, Variables, Vm};
use crate::config::SystemConfig;
use crate::host::HostRequest;
use crate::scene::{decimal, ICON_FOLLOW_GLYPH};
use crate::sound::Category;
use crate::vfs::guest_char_width;

/// Native `dbl_566C78..=dbl_566CD0` playback speed multipliers indexed by `SYSTEM_play_speed` (`1..=12`).
const PLAY_SPEED_TABLE: [f64; 12] = [
    0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 4.0, 5.5, 8.0, 12.0, 16.0, 32.0,
];

/// Native `dbl_566C90` (`PLAY_SPEED_TABLE[3] = 1.5`) loaded by all 9 native timing functions
/// (`0x40DA70`, `0x43A850`, `0x466A20`, `0x4696E0`, etc.) whenever overlay mode `400` is active.
pub const OVERLAY_PLAY_SPEED_MULTIPLIER: f64 = 1.5;

/// Native 120-byte (`0x78`) accumulation cap for `$SYSTEM_last_text` (`0x45A480`).
const LAST_TEXT_CAP_BYTES: usize = 120;

/// Exact 10 transient menu/lock `$SYSTEM_*` flags cleared after `Load()` (`0x45B090` -> `0x468F30`).
pub(crate) const POST_LOAD_RESET_FLAGS: [&[u8]; 10] = [
    b"$SYSTEM_menu_enable",
    b"$SYSTEM_backlog_enable",
    b"$SYSTEM_menu_back_select",
    b"$SYSTEM_menu_load_enable",
    b"$SYSTEM_menu_save_enable",
    b"$SYSTEM_menu_config_enable",
    b"$SYSTEM_menu_close_enable",
    b"$SYSTEM_menu_reset_enable",
    b"$SYSTEM_save_lock",
    b"$SYSTEM_load_lock",
];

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

    /// Gameplay guest clock speed multiplier (`0x4696E0`): `32.0` during skip, otherwise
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
            // Native `0x465F1A` initializes `0x566C40` (`$SYSTEM_show_cursor`) to `0`:
            // cursor starts visible (`0x455DE7`) with 5-second idle auto-hide allowed.
            show_cursor: false,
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

impl Vm {
    /// Active play-speed multiplier (`0x40DA70` / `0x43A850` / `0x466A20` / `0x4696E0`):
    /// `1.5` (`dbl_566C90`) while overlay mode `400` is active, else `32.0` during skip or
    /// `PLAY_SPEED_TABLE[clamp(play_speed, 1, 12) - 1]`.
    pub fn play_speed_multiplier(&self) -> f64 {
        if self.is_overlay_active() {
            OVERLAY_PLAY_SPEED_MULTIPLIER
        } else {
            self.system.play_speed_multiplier()
        }
    }

    /// Whether native 5-second idle mouse-cursor auto-hide (`0x455E3C` + `0x466D80`) is permitted:
    /// gameplay mode (`!is_overlay_active()`), `$SYSTEM_show_cursor == false` (`0x566C40 == 0`),
    /// `$SYSTEM_menu_enable == 0`, and `$SYSTEM_menu_lock == 0`.
    pub fn cursor_auto_hide_allowed(&self) -> bool {
        let menu_enabled = matches!(
            self.variables.get(b"$SYSTEM_menu_enable"),
            Some(Value::Number(n)) if *n != 0.0
        );
        let menu_locked = match self.variables.get(b"$SYSTEM_menu_lock") {
            Some(Value::Number(n)) => *n != 0.0,
            _ => self.system.menu_lock,
        };
        !self.is_overlay_active() && !self.system.show_cursor && !menu_enabled && !menu_locked
    }

    /// Seed default `#SYSTEM_*` variables (if absent) and always-refreshed host/ini properties,
    /// matching native `0x4510E0`, `0x42C270`, `0x42CE70`, and `0x46A670`.
    pub(crate) fn seed_system_common_variables(&mut self) {
        let max_tex = self.host.display_profile().clamped_max_texture_size();
        self.variables.set_max_texture_size(max_tex);

        let seed_if_absent = |vars: &mut Variables, name: &[u8], default: Value| {
            if vars.get(name).is_none() {
                let _ = vars.set(name, default);
            }
        };

        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_text_speed",
            Value::Number(500.0),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_keep_skip",
            Value::Number(0.0),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_skip_absolute",
            Value::Number(0.0),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_play_speed",
            Value::Number(3.0),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_auto_wait_per_character",
            Value::Number(100.0),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_auto_text_break_voice",
            Value::Number(0.0),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_click_break_voice",
            Value::Number(0.0),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_sound_bgm",
            Value::Number(1.0),
        );
        seed_if_absent(&mut self.variables, b"#SYSTEM_sound_se", Value::Number(1.0));
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_sound_voice",
            Value::Number(1.0),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_sound_volume_bgm",
            Value::Number(f64::from(self.config.bgm_volume)),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_sound_volume_se",
            Value::Number(f64::from(self.config.se_volume)),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_sound_volume_voice",
            Value::Number(f64::from(self.config.voice_volume)),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_voice_enable_list",
            Value::Text(self.config.voice_all_name.clone()),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_voice_enable_another",
            Value::Number(1.0),
        );
        seed_if_absent(
            &mut self.variables,
            b"#SYSTEM_text_auto",
            Value::Number(0.0),
        );

        // Host/runtime & System.ini default properties are always written (`0x4510E0`, `0x42C270`).
        let save_path = self.host.save_path();
        let _ = self
            .variables
            .set(b"#SYSTEM_save_path", Value::Text(save_path));
        let _ = self.variables.set(
            b"#SYSTEM_information_os",
            Value::Text(std::env::consts::OS.as_bytes().to_vec()),
        );
        let _ = self.variables.set(
            b"#SYSTEM_information_cpu",
            Value::Text(std::env::consts::ARCH.as_bytes().to_vec()),
        );
        let _ = self
            .variables
            .set(b"#SYSTEM_information_memory", Value::Text(b"0MB".to_vec()));
        let _ = self.variables.set(
            b"#SYSTEM_information_video",
            Value::Text(b"Vulkan".to_vec()),
        );
        let _ = self.variables.set(
            b"#SYSTEM_information_directx",
            Value::Text(b"9.0c".to_vec()),
        );
        let _ = self
            .variables
            .set(b"#SYSTEM_version", Value::Text(b"1.00".to_vec()));
        let _ = self.variables.set(
            b"#SYSTEM_max_texture_size",
            Value::Number(f64::from(max_tex)),
        );
        let _ = self.variables.set(
            b"#SYSTEM_sound_volume_bgm_default",
            Value::Number(f64::from(self.config.bgm_volume)),
        );
        let _ = self.variables.set(
            b"#SYSTEM_sound_volume_se_default",
            Value::Number(f64::from(self.config.se_volume)),
        );
        let _ = self.variables.set(
            b"#SYSTEM_sound_volume_voice_default",
            Value::Number(f64::from(self.config.voice_volume)),
        );
    }

    /// Native `0x45B090` -> `0x468F30`: after `Load()`, reset the 10 transient menu/lock flags
    /// to `0.0` if present in the `$` table (never creating absent variables) and sync `SystemState`.
    pub(crate) fn reset_post_load_flags(&mut self) {
        for flag in POST_LOAD_RESET_FLAGS {
            if self.variables.get(flag).is_some() {
                let _ = self.variables.set(flag, Value::Number(0.0));
                if flag == b"$SYSTEM_save_lock" {
                    self.system.save_lock = false;
                } else if flag == b"$SYSTEM_load_lock" {
                    self.system.load_lock = false;
                }
            }
        }
    }

    /// Clear `$SYSTEM_last_text` at page start (`0x45A480(0)`), suppressed in overlay mode `400`.
    pub(crate) fn clear_last_text(&mut self) {
        if self.is_overlay_active() {
            return;
        }
        self.last_text_buf.clear();
        self.system.last_text.clear();
        let _ = self
            .variables
            .set(b"$SYSTEM_last_text", Value::Text(Vec::new()));
    }

    /// Append one CP932 code unit to `$SYSTEM_last_text` up to 120 bytes (`0x45A480`),
    /// suppressed in overlay mode `400`.
    pub(crate) fn push_last_text_char(&mut self, code: u16) {
        if self.is_overlay_active() || code == 0 {
            return;
        }
        if self.last_text_buf.len() >= LAST_TEXT_CAP_BYTES {
            return;
        }
        if (code & 0xFF00) != 0 {
            self.last_text_buf.push((code >> 8) as u8);
            self.last_text_buf.push((code & 0xFF) as u8);
        } else {
            self.last_text_buf.push(code as u8);
        }
        self.system.last_text = self.last_text_buf.clone();
        let _ = self.variables.set(
            b"$SYSTEM_last_text",
            Value::Text(self.last_text_buf.clone()),
        );
    }

    /// Replace `$SYSTEM_last_text` from a raw CP932 string (`SetBacklog`, `0x40EA50`),
    /// suppressed in overlay mode `400`.
    pub(crate) fn set_last_text_from_bytes(&mut self, bytes: &[u8]) {
        if self.is_overlay_active() || bytes.is_empty() {
            return;
        }
        self.clear_last_text();
        let mut p = 0;
        while p < bytes.len() {
            let len = guest_char_width(bytes, p);
            let code = match &bytes[p..p + len] {
                [hi, lo] => u16::from_be_bytes([*hi, *lo]),
                [single] => u16::from(*single),
                _ => 0,
            };
            self.push_last_text_char(code);
            p += len;
        }
    }

    pub(crate) fn set_scene_text_erase(&mut self, erased: bool) {
        if let Some(scene) = &mut self.gameplay.scene {
            scene.text_erase = erased;
        }
        if let Some(overlay) = &mut self.overlay {
            if let Some(scene) = &mut overlay.scene {
                scene.text_erase = erased;
            }
        }
    }

    pub(crate) fn apply_system_hooks(&mut self, writes: &[(Vec<u8>, Value)]) {
        self.apply_system_hooks_inner(writes, true);
        if !writes.is_empty() {
            self.wake_choice_waits();
        }
    }

    /// Rebuild `SystemState` from all live `#SYSTEM_*` and `$SYSTEM_*` variables (after `load_common`)
    /// and emit only host-visible diffs and audio category gains.
    pub(crate) fn rebuild_system_state_and_reconcile_host(&mut self) {
        self.restore_system_state_and_reconcile_host(None);
    }

    /// Rebuild `SystemState` after `Reset()` (`0x4546D0` -> `0x4510E0`/`0x42C270`/`0x42CE70`/`0x46A670`):
    /// resets engine globals to `System.ini` defaults overlaid only with `#SYSTEM_*` common variables
    /// (plus `$SYSTEM_text_interval`), reconciling host window/cursor/aspect diffs while leaving
    /// preserved `$` scenario variables (such as `$Logo = 1`) untouched.
    pub(crate) fn rebuild_system_state_after_reset(&mut self) {
        self.reconcile_system_state_inner(None, true);
    }

    /// Restore `SystemState` from an optional saved `SystemState` base (preserving engine globals
    /// cleared from the `$` table by `ClearScore`) overlaid with all live `#SYSTEM_*`/`$SYSTEM_*`
    /// variables, and reconcile host-visible settings and audio gains.
    pub(crate) fn restore_system_state_and_reconcile_host(
        &mut self,
        saved_base: Option<&SystemState>,
    ) {
        self.reconcile_system_state_inner(saved_base, false);
    }

    fn reconcile_system_state_inner(
        &mut self,
        saved_base: Option<&SystemState>,
        common_only: bool,
    ) {
        self.variables
            .set_max_texture_size(self.host.display_profile().clamped_max_texture_size());
        let prev_window_full = self.system.window_full;
        let prev_show_cursor = self.system.show_cursor;
        let prev_video_aspect = self.system.video_aspect_fixed;
        self.system = saved_base
            .cloned()
            .unwrap_or_else(|| SystemState::from_config(&self.config));
        // Sanitize restored `saved_base.video_aspect_fixed` against the current host's HAL
        // capability (portable saves captured on a HAL host or after `ClearScore(ALL)` must not
        // retain mode 1 when `direct3d_hal == false`, or out-of-range values).
        if !matches!(self.system.video_aspect_fixed, 1..=3)
            || (self.system.video_aspect_fixed == 1 && !self.host.display_profile().direct3d_hal)
        {
            self.system.video_aspect_fixed = 0;
        }
        self.last_text_buf = self.system.last_text.clone();
        self.last_text_buf.truncate(LAST_TEXT_CAP_BYTES);
        let mut system_writes = self.variables.system_entries();
        if common_only {
            system_writes.retain(|(name, _)| {
                name.starts_with(b"#") || name.as_slice() == b"$SYSTEM_text_interval"
            });
        }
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
        // Apply aspect mode before fullscreen so entering fullscreen from `common.json` or
        // `Snapshot::restore` never briefly presents with the prior aspect/stretch mode.
        if self.system.video_aspect_fixed != prev_video_aspect {
            self.host.on_request(HostRequest::SetVideoAspectMode(
                self.system.video_aspect_fixed,
            ));
        }
        if self.system.window_full != prev_window_full {
            self.host
                .on_request(HostRequest::SetFullscreen(self.system.window_full));
        }
        if self.system.show_cursor != prev_show_cursor {
            self.host
                .on_request(HostRequest::SetCursorVisible(self.system.show_cursor));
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
        self.set_scene_text_erase(self.system.text_erase);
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
                        if emit_side_effects {
                            let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
                        }
                        self.system.text_erase = false;
                        self.set_scene_text_erase(false);
                        if emit_side_effects {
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
                        if emit_side_effects {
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
                        if emit_side_effects {
                            let _ = self.variables.set(b"$SYSTEM_text_auto", Value::Number(0.0));
                        }
                    }
                }
                b"SYSTEM_text_speed" => {
                    self.system.text_speed = value_as_f64(value) / 1000.0;
                }
                b"SYSTEM_text_erase" => {
                    if self.system.text_erase_lock {
                        self.system.text_erase = false;
                        if emit_side_effects {
                            let _ = self
                                .variables
                                .set(b"$SYSTEM_text_erase", Value::Number(0.0));
                        }
                    } else {
                        self.system.text_erase = value_as_bool(value);
                    }
                    self.set_scene_text_erase(self.system.text_erase);
                }
                b"SYSTEM_text_erase_lock" => {
                    self.system.text_erase_lock = value_as_bool(value);
                    if self.system.text_erase_lock {
                        self.system.text_erase = false;
                        self.set_scene_text_erase(false);
                        if emit_side_effects {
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
                        if emit_side_effects {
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
                        if emit_side_effects {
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
                    self.last_text_buf = bytes.clone();
                    self.last_text_buf.truncate(LAST_TEXT_CAP_BYTES);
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
                _ => {}
            }
        }
    }
}

pub(super) fn resolve_var_f64(vars: &Variables, name: &[u8]) -> Option<f64> {
    match vars.get(name)? {
        Value::Number(n) => Some(*n),
        Value::Text(bytes) => Some(f64::from(decimal(bytes))),
    }
}

pub(super) fn value_as_f64(value: &Value) -> f64 {
    match value {
        Value::Number(n) => *n,
        Value::Text(_) => 0.0,
    }
}

pub(super) fn value_as_i32(value: &Value) -> i32 {
    value_as_f64(value) as i32
}

pub(super) fn value_as_bool(value: &Value) -> bool {
    value_as_i32(value) != 0
}

pub(super) fn value_as_bytes(value: &Value) -> Vec<u8> {
    match value {
        Value::Text(bytes) => bytes.clone(),
        Value::Number(_) => Vec::new(),
    }
}
