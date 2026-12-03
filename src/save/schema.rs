use super::codec::{validate_finite_vars, GuestBytes};
use super::SCHEMA_VERSION;
use crate::font::FontStyle;
use crate::render::{BlendMode, QuadCornersMode};
use crate::scene::{
    Ease, FilterOp, LoadedImage, Movie, MovieClock, ShadeLevel, SurfaceFilter, Texture, ToneKind,
    Tween,
};
use crate::script::vm::{SystemState, Value};
use crate::sound::{Category, Playback};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

/// Safety caps for stacked in-place `SetTone`/`SetShade` ops decoded from untrusted snapshot JSON.
const MAX_FILTER_OPS: usize = 64;
const MAX_FILTER_SHADE_PASSES: u32 = 256;

/// Persistent `#` common-variable + global `ReadTextMap` store written by `Save(0)`, alongside
/// numbered slot saves, on `Reset()`, and on exit (`cqst.npf` + `common/val.npf` equivalent).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommonSnapshot {
    pub schema_version: u32,
    pub common: Vec<SavedVar>,
    #[serde(default)]
    pub read_text: Vec<SavedReadTextEntry>,
}

impl CommonSnapshot {
    pub fn to_json_bytes(&self) -> Result<Vec<u8>> {
        validate_finite_vars(&self.common)?;
        serde_json::to_vec_pretty(self).context("serializing common variable snapshot")
    }

    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self> {
        let parsed: Self =
            serde_json::from_slice(bytes).context("deserializing common variable snapshot")?;
        ensure!(
            parsed.schema_version == SCHEMA_VERSION,
            "unsupported common snapshot schema version {} (expected {})",
            parsed.schema_version,
            SCHEMA_VERSION
        );
        Ok(parsed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedReadTextEntry {
    pub file: GuestBytes,
    pub file_len: usize,
    pub spans: Vec<(usize, usize)>,
}

/// Persisted snapshot of engine-side `SystemState` globals so settings whose `$` variable was
/// wiped by `ClearScore` survive save/load faithfully.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedSystemState {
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
    pub voice_enable_list: GuestBytes,
    pub voice_enable_another: i32,
    pub auto_wait_per_character: i32,
    pub auto_text_break_voice: bool,
    pub click_break_voice: bool,
    pub save_last_select: i32,
    pub last_text: GuestBytes,
    pub show_cursor: bool,
    pub break_play_movie: bool,
    pub low_thread_priority: bool,
    pub video_aspect_fixed: i32,
    pub save_lock: bool,
    pub load_lock: bool,
    pub position_x_text_icon: i32,
    pub position_y_text_icon: i32,
    pub current_path: GuestBytes,
    pub spt_name: GuestBytes,
    pub product_code: GuestBytes,
    pub script_close: GuestBytes,
    pub script_menu: GuestBytes,
    pub script_save: GuestBytes,
    pub script_load: GuestBytes,
    pub script_config: GuestBytes,
    pub script_return: GuestBytes,
    pub script_reset: GuestBytes,
    pub script_debug: GuestBytes,
}

impl From<&SystemState> for SavedSystemState {
    fn from(s: &SystemState) -> Self {
        Self {
            play_speed: s.play_speed,
            sound_bgm: s.sound_bgm,
            sound_se: s.sound_se,
            sound_voice: s.sound_voice,
            sound_volume_bgm: s.sound_volume_bgm,
            sound_volume_se: s.sound_volume_se,
            sound_volume_voice: s.sound_volume_voice,
            window_full: s.window_full,
            menu_lock: s.menu_lock,
            backlog_lock: s.backlog_lock,
            text_auto: s.text_auto,
            text_auto_lock: s.text_auto_lock,
            text_speed: s.text_speed,
            text_erase: s.text_erase,
            text_erase_lock: s.text_erase_lock,
            text_interval: s.text_interval,
            skip: s.skip,
            keep_skip: s.keep_skip,
            skip_absolute: s.skip_absolute,
            skip_lock: s.skip_lock,
            voice_enable_list: GuestBytes(s.voice_enable_list.clone()),
            voice_enable_another: s.voice_enable_another,
            auto_wait_per_character: s.auto_wait_per_character,
            auto_text_break_voice: s.auto_text_break_voice,
            click_break_voice: s.click_break_voice,
            save_last_select: s.save_last_select,
            last_text: GuestBytes(s.last_text.clone()),
            show_cursor: s.show_cursor,
            break_play_movie: s.break_play_movie,
            low_thread_priority: s.low_thread_priority,
            video_aspect_fixed: s.video_aspect_fixed,
            save_lock: s.save_lock,
            load_lock: s.load_lock,
            position_x_text_icon: s.position_x_text_icon,
            position_y_text_icon: s.position_y_text_icon,
            current_path: GuestBytes(s.current_path.clone()),
            spt_name: GuestBytes(s.spt_name.clone()),
            product_code: GuestBytes(s.product_code.clone()),
            script_close: GuestBytes(s.script_close.clone()),
            script_menu: GuestBytes(s.script_menu.clone()),
            script_save: GuestBytes(s.script_save.clone()),
            script_load: GuestBytes(s.script_load.clone()),
            script_config: GuestBytes(s.script_config.clone()),
            script_return: GuestBytes(s.script_return.clone()),
            script_reset: GuestBytes(s.script_reset.clone()),
            script_debug: GuestBytes(s.script_debug.clone()),
        }
    }
}

impl SavedSystemState {
    pub(super) fn to_system_state(&self) -> Result<SystemState> {
        ensure!(
            self.play_speed.is_finite() && self.text_speed.is_finite(),
            "snapshot SystemState contains non-finite float"
        );
        Ok(SystemState {
            play_speed: self.play_speed,
            sound_bgm: self.sound_bgm,
            sound_se: self.sound_se,
            sound_voice: self.sound_voice,
            sound_volume_bgm: self.sound_volume_bgm.clamp(0, 1000),
            sound_volume_se: self.sound_volume_se.clamp(0, 1000),
            sound_volume_voice: self.sound_volume_voice.clamp(0, 1000),
            window_full: self.window_full,
            menu_lock: self.menu_lock,
            backlog_lock: self.backlog_lock,
            text_auto: self.text_auto,
            text_auto_lock: self.text_auto_lock,
            text_speed: self.text_speed,
            text_erase: self.text_erase,
            text_erase_lock: self.text_erase_lock,
            text_interval: self.text_interval,
            skip: self.skip,
            keep_skip: self.keep_skip,
            skip_absolute: self.skip_absolute,
            skip_lock: self.skip_lock,
            voice_enable_list: self.voice_enable_list.0.clone(),
            voice_enable_another: self.voice_enable_another,
            auto_wait_per_character: self.auto_wait_per_character,
            auto_text_break_voice: self.auto_text_break_voice,
            click_break_voice: self.click_break_voice,
            save_last_select: self.save_last_select,
            last_text: self.last_text.0.clone(),
            show_cursor: self.show_cursor,
            break_play_movie: self.break_play_movie,
            low_thread_priority: self.low_thread_priority,
            video_aspect_fixed: self.video_aspect_fixed,
            save_lock: self.save_lock,
            load_lock: self.load_lock,
            position_x_text_icon: self.position_x_text_icon,
            position_y_text_icon: self.position_y_text_icon,
            current_path: self.current_path.0.clone(),
            spt_name: self.spt_name.0.clone(),
            product_code: self.product_code.0.clone(),
            script_close: self.script_close.0.clone(),
            script_menu: self.script_menu.0.clone(),
            script_save: self.script_save.0.clone(),
            script_load: self.script_load.0.clone(),
            script_config: self.script_config.0.clone(),
            script_return: self.script_return.0.clone(),
            script_reset: self.script_reset.0.clone(),
            script_debug: self.script_debug.0.clone(),
        })
    }
}

/// Complete portable snapshot of a running NSS VM.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub schema_version: u32,
    pub guest_time_ms: u64,
    pub variables: SavedVariables,
    pub backlog: SavedBacklog,
    pub vm: SavedVm,
    pub scene: Option<SavedScene>,
    #[serde(default)]
    pub read_text: Vec<SavedReadTextEntry>,
    #[serde(default)]
    pub system: Option<SavedSystemState>,
}

impl Snapshot {
    pub fn to_json_bytes(&self) -> Result<Vec<u8>> {
        validate_finite_vars(&self.variables.scenario)?;
        validate_finite_vars(&self.variables.common)?;
        serde_json::to_vec_pretty(self).context("serializing portable save snapshot")
    }

    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self> {
        let snapshot: Self =
            serde_json::from_slice(bytes).context("deserializing portable save snapshot")?;
        ensure!(
            snapshot.schema_version == SCHEMA_VERSION,
            "unsupported snapshot schema version {} (expected {})",
            snapshot.schema_version,
            SCHEMA_VERSION
        );
        Ok(snapshot)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedVar {
    pub name: GuestBytes,
    pub value: SavedValue,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum SavedValue {
    Number(f64),
    Text(GuestBytes),
}

impl From<&Value> for SavedValue {
    fn from(value: &Value) -> Self {
        match value {
            Value::Number(n) => Self::Number(*n),
            Value::Text(bytes) => Self::Text(GuestBytes(bytes.clone())),
        }
    }
}

impl From<&SavedValue> for Value {
    fn from(value: &SavedValue) -> Self {
        match value {
            SavedValue::Number(n) => Self::Number(*n),
            SavedValue::Text(bytes) => Self::Text(bytes.0.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedVariables {
    pub scenario: Vec<SavedVar>,
    pub common: Vec<SavedVar>,
    pub random_seed: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedBacklogEntry {
    pub text: GuestBytes,
    pub voice_path: Option<GuestBytes>,
    pub voice_class: Option<GuestBytes>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedBacklog {
    pub word_in_row: usize,
    pub code_units: Vec<u16>,
    pub current_col: usize,
    pub rows: i32,
    pub lines: i32,
    pub enabled: bool,
    pub dirty: bool,
    pub entries: Vec<SavedBacklogEntry>,
    #[serde(default)]
    pub streaming_entry_open: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedChapter {
    pub instance: u64,
    pub root_path: GuestBytes,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_file_paths: Vec<GuestBytes>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSelection {
    pub pc: usize,
    pub body: usize,
    pub close: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSelecting {
    pub selection: SavedSelection,
    #[serde(default)]
    pub choice: Option<GuestBytes>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedActivation {
    pub chapter_instance: u64,
    pub chapter_slot: usize,
    pub frame: usize,
    pub frame_name: GuestBytes,
    pub pc: usize,
    pub prefix: Option<GuestBytes>,
    #[serde(default)]
    pub owns_group: Option<bool>,
    pub active_loop: Option<(usize, usize)>,
    pub selecting: Option<SavedSelecting>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedWake {
    Time {
        until_ms: u64,
    },
    Key {
        until_ms: Option<u64>,
    },
    Action {
        manager: u64,
        target: GuestBytes,
        mask_bits: u16,
        timeout_ms: Option<u64>,
    },
    Movie,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedWait {
    Call { resume: usize, on: SavedWake },
    Initializer { worker: usize },
    Start,
    Choice { selection: SavedSelection },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedProcess {
    pub object_id: Option<u64>,
    #[serde(default)]
    pub inline_owner: Option<u64>,
    pub prefix: Option<GuestBytes>,
    pub chapter_instance: u64,
    pub entry_slot: usize,
    pub entry_frame: usize,
    pub entry_name: GuestBytes,
    pub stack: Vec<SavedActivation>,
    pub paused: bool,
    pub wait: Option<SavedWait>,
    pub initializing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedLocal {
    pub chapter_instance: u64,
    pub chapter_slot: usize,
    pub frame: usize,
    pub values: Vec<GuestBytes>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedVm {
    pub next_instance: u64,
    pub chapters: Vec<SavedChapter>,
    pub processes: Vec<SavedProcess>,
    pub locals: Vec<SavedLocal>,
    pub running: usize,
    pub next_process: usize,
    pub pointer_position: Option<(i32, i32)>,
    #[serde(default)]
    pub last_cursor: (i32, i32),
    #[serde(default)]
    pub needs_present_process_sync: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedEase {
    Linear,
    Accel { power: i32 },
    Decel { power: i32 },
    AccelAuto,
    DecelAuto,
    AccelDecel,
    DecelAccel,
}

impl From<Ease> for SavedEase {
    fn from(ease: Ease) -> Self {
        match ease {
            Ease::Linear => Self::Linear,
            Ease::Accel(power) => Self::Accel { power },
            Ease::Decel(power) => Self::Decel { power },
            Ease::AccelAuto => Self::AccelAuto,
            Ease::DecelAuto => Self::DecelAuto,
            Ease::AccelDecel => Self::AccelDecel,
            Ease::DecelAccel => Self::DecelAccel,
        }
    }
}

impl From<SavedEase> for Ease {
    fn from(ease: SavedEase) -> Self {
        match ease {
            SavedEase::Linear => Self::Linear,
            SavedEase::Accel { power } => Self::Accel(power),
            SavedEase::Decel { power } => Self::Decel(power),
            SavedEase::AccelAuto => Self::AccelAuto,
            SavedEase::DecelAuto => Self::DecelAuto,
            SavedEase::AccelDecel => Self::AccelDecel,
            SavedEase::DecelAccel => Self::DecelAccel,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTween1 {
    pub start: u64,
    pub end: u64,
    pub from: [i32; 1],
    pub to: [i32; 1],
    pub ease: SavedEase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTween2 {
    pub start: u64,
    pub end: u64,
    pub from: [i32; 2],
    pub to: [i32; 2],
    pub ease: SavedEase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTween3 {
    pub start: u64,
    pub end: u64,
    pub from: [i32; 3],
    pub to: [i32; 3],
    pub ease: SavedEase,
}

impl From<Tween<1>> for SavedTween1 {
    fn from(t: Tween<1>) -> Self {
        Self {
            start: t.start,
            end: t.end,
            from: t.from,
            to: t.to,
            ease: t.ease.into(),
        }
    }
}

impl From<SavedTween1> for Tween<1> {
    fn from(t: SavedTween1) -> Self {
        Self {
            start: t.start,
            end: t.end,
            from: t.from,
            to: t.to,
            ease: t.ease.into(),
        }
    }
}

impl From<Tween<2>> for SavedTween2 {
    fn from(t: Tween<2>) -> Self {
        Self {
            start: t.start,
            end: t.end,
            from: t.from,
            to: t.to,
            ease: t.ease.into(),
        }
    }
}

impl From<SavedTween2> for Tween<2> {
    fn from(t: SavedTween2) -> Self {
        Self {
            start: t.start,
            end: t.end,
            from: t.from,
            to: t.to,
            ease: t.ease.into(),
        }
    }
}

impl From<Tween<3>> for SavedTween3 {
    fn from(t: Tween<3>) -> Self {
        Self {
            start: t.start,
            end: t.end,
            from: t.from,
            to: t.to,
            ease: t.ease.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedToneKind {
    Monochrome,
    NegaPosi,
    Sepia,
    KitanoBlue,
}

impl From<ToneKind> for SavedToneKind {
    fn from(t: ToneKind) -> Self {
        match t {
            ToneKind::Monochrome => Self::Monochrome,
            ToneKind::NegaPosi => Self::NegaPosi,
            ToneKind::Sepia => Self::Sepia,
            ToneKind::KitanoBlue => Self::KitanoBlue,
        }
    }
}

impl From<SavedToneKind> for ToneKind {
    fn from(t: SavedToneKind) -> Self {
        match t {
            SavedToneKind::Monochrome => Self::Monochrome,
            SavedToneKind::NegaPosi => Self::NegaPosi,
            SavedToneKind::Sepia => Self::Sepia,
            SavedToneKind::KitanoBlue => Self::KitanoBlue,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedShadeLevel {
    ExtraLight,
    Light,
    Medium,
    SemiHeavy,
    Heavy,
    ExtraHeavy,
    NoMore,
}

impl From<ShadeLevel> for SavedShadeLevel {
    fn from(s: ShadeLevel) -> Self {
        match s {
            ShadeLevel::ExtraLight => Self::ExtraLight,
            ShadeLevel::Light => Self::Light,
            ShadeLevel::Medium => Self::Medium,
            ShadeLevel::SemiHeavy => Self::SemiHeavy,
            ShadeLevel::Heavy => Self::Heavy,
            ShadeLevel::ExtraHeavy => Self::ExtraHeavy,
            ShadeLevel::NoMore => Self::NoMore,
        }
    }
}

impl From<SavedShadeLevel> for ShadeLevel {
    fn from(s: SavedShadeLevel) -> Self {
        match s {
            SavedShadeLevel::ExtraLight => Self::ExtraLight,
            SavedShadeLevel::Light => Self::Light,
            SavedShadeLevel::Medium => Self::Medium,
            SavedShadeLevel::SemiHeavy => Self::SemiHeavy,
            SavedShadeLevel::Heavy => Self::Heavy,
            SavedShadeLevel::ExtraHeavy => Self::ExtraHeavy,
            SavedShadeLevel::NoMore => Self::NoMore,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum SavedFilterOp {
    Tone(SavedToneKind),
    Shade(SavedShadeLevel),
}

impl From<FilterOp> for SavedFilterOp {
    fn from(op: FilterOp) -> Self {
        match op {
            FilterOp::Tone(t) => Self::Tone(t.into()),
            FilterOp::Shade(s) => Self::Shade(s.into()),
        }
    }
}

impl From<SavedFilterOp> for FilterOp {
    fn from(op: SavedFilterOp) -> Self {
        match op {
            SavedFilterOp::Tone(t) => Self::Tone(t.into()),
            SavedFilterOp::Shade(s) => Self::Shade(s.into()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSurfaceFilter {
    #[serde(default)]
    pub tone: Option<SavedToneKind>,
    #[serde(default)]
    pub shade: Option<SavedShadeLevel>,
    #[serde(default)]
    pub shade_first: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ops: Vec<SavedFilterOp>,
}

impl SavedSurfaceFilter {
    pub(super) fn from_filter(f: &SurfaceFilter) -> Self {
        Self {
            tone: f.tone.map(Into::into),
            shade: f.shade.map(Into::into),
            shade_first: f.shade_first,
            ops: f.ops.iter().copied().map(Into::into).collect(),
        }
    }

    pub(super) fn to_surface_filter(&self) -> Result<SurfaceFilter> {
        ensure!(
            self.ops.len() <= MAX_FILTER_OPS,
            "snapshot surface filter op count {} exceeds limit ({MAX_FILTER_OPS})",
            self.ops.len()
        );
        if self.ops.is_empty() {
            let tone = self.tone.map(Into::into);
            let shade = self.shade.map(Into::into);
            let shade_first = self.shade_first && tone.is_some() && shade.is_some();
            let mut ops = Vec::with_capacity(2);
            if shade_first {
                if let Some(s) = shade {
                    ops.push(FilterOp::Shade(s));
                }
                if let Some(t) = tone {
                    ops.push(FilterOp::Tone(t));
                }
            } else {
                if let Some(t) = tone {
                    ops.push(FilterOp::Tone(t));
                }
                if let Some(s) = shade {
                    ops.push(FilterOp::Shade(s));
                }
            }
            return Ok(SurfaceFilter {
                original: None,
                tone,
                shade,
                shade_first,
                ops,
            });
        }
        let ops: Vec<FilterOp> = self.ops.iter().copied().map(Into::into).collect();
        let mut derived_tone = None;
        let mut derived_shade = None;
        let mut total_shade_passes = 0u32;
        for &op in &ops {
            match op {
                FilterOp::Tone(t) => derived_tone = Some(t),
                FilterOp::Shade(s) => {
                    derived_shade = Some(s);
                    total_shade_passes = total_shade_passes.saturating_add(s.passes());
                }
            }
        }
        ensure!(
            total_shade_passes <= MAX_FILTER_SHADE_PASSES,
            "snapshot surface filter shade passes ({total_shade_passes}) exceed limit ({MAX_FILTER_SHADE_PASSES})"
        );
        if let Some(saved_tone) = self.tone {
            ensure!(
                derived_tone == Some(saved_tone.into()),
                "snapshot surface filter tone does not match ops sequence"
            );
        }
        if let Some(saved_shade) = self.shade {
            ensure!(
                derived_shade == Some(saved_shade.into()),
                "snapshot surface filter shade does not match ops sequence"
            );
        }
        let shade_first = derived_tone.is_some()
            && derived_shade.is_some()
            && matches!(ops.first(), Some(FilterOp::Shade(_)));
        Ok(SurfaceFilter {
            original: None,
            tone: derived_tone,
            shade: derived_shade,
            shade_first,
            ops,
        })
    }

    pub(super) fn apply_to_loaded(&self, image: &mut LoadedImage) -> Result<()> {
        let filter = self.to_surface_filter()?;
        if filter.is_empty() {
            return Ok(());
        }
        image.filter = filter;
        image.filter.rebuild(&mut image.surface);
        Ok(())
    }

    pub(super) fn apply_to_texture(&self, tex: &mut Texture) -> Result<()> {
        let filter = self.to_surface_filter()?;
        if filter.is_empty() {
            return Ok(());
        }
        tex.filter = filter;
        tex.filter.rebuild(&mut tex.surface);
        Ok(())
    }

    pub(super) fn apply_to_movie(&self, movie: &mut Movie) -> Result<()> {
        let filter = self.to_surface_filter()?;
        if filter.is_empty() {
            return Ok(());
        }
        movie.restore_filter(filter);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedBezierSegment {
    pub p0: [i32; 2],
    pub c1: [i32; 2],
    pub c2: [i32; 2],
    pub p3: [i32; 2],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedBezierMove {
    pub start: u64,
    pub end: u64,
    pub ease: SavedEase,
    pub segments: Vec<SavedBezierSegment>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedShake {
    pub start: u64,
    pub end: u64,
    pub from: [i32; 2],
    pub to: [i32; 2],
    pub period: i32,
    pub ease: SavedEase,
    pub interval_ms: i64,
    pub last_flip_ms: u64,
    pub sign: i32,
    pub offset: [i32; 2],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedBlur {
    pub samples: u8,
    pub level: i32,
    pub delay_ms: u64,
    #[serde(default)]
    pub last_move: Option<SavedTween3>,
    #[serde(default)]
    pub last_bezier: Option<SavedBezierMove>,
    #[serde(default)]
    pub last_rotate: Option<SavedTween3>,
    #[serde(default)]
    pub last_zoom: Option<SavedTween2>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedWaveKind {
    LowWave,
    MiddleWave,
    HighWave,
    SuperWave,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedSplitKind {
    SoftSplit,
    Split,
    HardSplit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSplitShard {
    pub local_xy: [[i32; 2]; 3],
    pub uv: [[u16; 2]; 3],
    pub offset: [i32; 2],
    pub rot_deg: [i32; 2],
    pub speed: i32,
    pub alt_sign: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedDrawEffect {
    Wave {
        wave_kind: SavedWaveKind,
        tween: SavedTween1,
        from: i32,
        to: i32,
        current_amp: i32,
        phase_offset: u8,
        last_step_ms: u64,
    },
    Split {
        split_kind: SavedSplitKind,
        tween: SavedTween1,
        from: i32,
        to: i32,
        start_y: i32,
        last_step_ms: u64,
        #[serde(default)]
        settled: bool,
        shards: Vec<SavedSplitShard>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedQuadCornersMode {
    Default,
    Vertex,
    Chip,
}

impl From<QuadCornersMode> for SavedQuadCornersMode {
    fn from(m: QuadCornersMode) -> Self {
        match m {
            QuadCornersMode::Default => Self::Default,
            QuadCornersMode::Vertex => Self::Vertex,
            QuadCornersMode::Chip => Self::Chip,
        }
    }
}

impl From<SavedQuadCornersMode> for QuadCornersMode {
    fn from(m: SavedQuadCornersMode) -> Self {
        match m {
            SavedQuadCornersMode::Default => Self::Default,
            SavedQuadCornersMode::Vertex => Self::Vertex,
            SavedQuadCornersMode::Chip => Self::Chip,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedCubeFace {
    pub source: SavedImageSource,
    #[serde(default)]
    pub filter: SavedSurfaceFilter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedBlendMode {
    Normal,
    Add,
    Subtract,
}

impl From<BlendMode> for SavedBlendMode {
    fn from(mode: BlendMode) -> Self {
        match mode {
            BlendMode::Normal => Self::Normal,
            BlendMode::Add => Self::Add,
            BlendMode::Subtract => Self::Subtract,
        }
    }
}

impl From<SavedBlendMode> for BlendMode {
    fn from(mode: SavedBlendMode) -> Self {
        match mode {
            SavedBlendMode::Normal => Self::Normal,
            SavedBlendMode::Add => Self::Add,
            SavedBlendMode::Subtract => Self::Subtract,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedCategory {
    Bgm,
    Se,
    Voice,
    Silent,
}

impl From<Category> for SavedCategory {
    fn from(cat: Category) -> Self {
        match cat {
            Category::Bgm => Self::Bgm,
            Category::Se => Self::Se,
            Category::Voice => Self::Voice,
            Category::Silent | Category::Movie => Self::Silent,
        }
    }
}

impl From<SavedCategory> for Category {
    fn from(cat: SavedCategory) -> Self {
        match cat {
            SavedCategory::Bgm => Self::Bgm,
            SavedCategory::Se => Self::Se,
            SavedCategory::Voice => Self::Voice,
            SavedCategory::Silent => Self::Silent,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedPlayback {
    Stopped,
    Playing,
    Paused,
}

impl From<Playback> for SavedPlayback {
    fn from(p: Playback) -> Self {
        match p {
            Playback::Stopped => Self::Stopped,
            Playback::Playing => Self::Playing,
            Playback::Paused => Self::Paused,
        }
    }
}

impl From<SavedPlayback> for Playback {
    fn from(p: SavedPlayback) -> Self {
        match p {
            SavedPlayback::Stopped => Self::Stopped,
            SavedPlayback::Playing => Self::Playing,
            SavedPlayback::Paused => Self::Paused,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedNode {
    pub id: u64,
    pub manager: u64,
    pub parent: Option<u64>,
    pub children: Vec<u64>,
    pub name: GuestBytes,
    pub alias: Option<GuestBytes>,
    pub locked: bool,
    pub disused: bool,
    #[serde(default)]
    pub hideable: bool,
    pub priority: i32,
    pub x: i32,
    pub y: i32,
    #[serde(default)]
    pub z: i32,
    #[serde(default)]
    pub camera_z_offset: i32,
    #[serde(default)]
    pub inherit_position: Option<bool>,
    #[serde(default)]
    pub parent_origin: [i32; 3],
    pub opacity: u8,
    pub pivot: Option<(i32, i32)>,
    #[serde(default)]
    pub corners_mode: Option<SavedQuadCornersMode>,
    pub smoothing: bool,
    #[serde(default)]
    pub rotation: [f64; 3],
    #[serde(default)]
    pub rot_int: [i32; 3],
    pub zoom: [i32; 2],
    pub mode: SavedBlendMode,
    pub erased: bool,
    pub fade: Option<SavedTween1>,
    pub movement: Option<SavedTween2>,
    #[serde(default)]
    pub movement_z: Option<(i32, i32)>,
    pub scaling: Option<SavedTween2>,
    #[serde(default)]
    pub rotation_tween: Option<SavedTween3>,
    #[serde(default)]
    pub bezier: Option<SavedBezierMove>,
    #[serde(default)]
    pub shake: Option<SavedShake>,
    #[serde(default)]
    pub chip: Option<SavedRect>,
    #[serde(default)]
    pub blur: Option<SavedBlur>,
    #[serde(default)]
    pub draw_effect: Option<SavedDrawEffect>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedImageSource {
    Asset {
        path: GuestBytes,
    },
    UserFile {
        path: GuestBytes,
        width: i32,
        height: i32,
        has_alpha: bool,
        pixels_zlib_b64: String,
    },
    Screen {
        width: i32,
        height: i32,
        has_alpha: bool,
        pixels_zlib_b64: String,
    },
    Video {
        width: i32,
        height: i32,
        has_alpha: bool,
        pixels_zlib_b64: String,
    },
    Color {
        width: i32,
        height: i32,
        argb: u32,
    },
    Clip {
        origin: Box<SavedImageSource>,
        src_x: i32,
        src_y: i32,
        width: i32,
        height: i32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SavedMovieClock {
    Playing { started_at: u64 },
    Paused { elapsed: u64 },
    Stopped,
}

impl From<MovieClock> for SavedMovieClock {
    fn from(clock: MovieClock) -> Self {
        match clock {
            MovieClock::Playing { started_at } => Self::Playing { started_at },
            MovieClock::Paused { elapsed } => Self::Paused { elapsed },
            MovieClock::Stopped => Self::Stopped,
        }
    }
}

impl From<SavedMovieClock> for MovieClock {
    fn from(clock: SavedMovieClock) -> Self {
        match clock {
            SavedMovieClock::Playing { started_at } => Self::Playing { started_at },
            SavedMovieClock::Paused { elapsed } => Self::Paused { elapsed },
            SavedMovieClock::Stopped => Self::Stopped,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedFontStyle {
    pub face: GuestBytes,
    pub size: i32,
    pub weight: i32,
    pub fill_rgb: u32,
    pub outline_rgb: u32,
    pub direction: u32,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub underline: bool,
    #[serde(default)]
    pub strikeout: bool,
}

impl From<&FontStyle> for SavedFontStyle {
    fn from(s: &FontStyle) -> Self {
        Self {
            face: GuestBytes(s.face.clone()),
            size: s.size,
            weight: s.weight,
            fill_rgb: s.fill_rgb,
            outline_rgb: s.outline_rgb,
            direction: s.direction,
            italic: s.italic,
            underline: s.underline,
            strikeout: s.strikeout,
        }
    }
}

impl From<&SavedFontStyle> for FontStyle {
    fn from(s: &SavedFontStyle) -> Self {
        Self {
            face: s.face.0.clone(),
            size: s.size.max(1),
            weight: s.weight,
            fill_rgb: s.fill_rgb & 0x00FF_FFFF,
            outline_rgb: s.outline_rgb & 0x00FF_FFFF,
            direction: s.direction,
            italic: s.italic,
            underline: s.underline,
            strikeout: s.strikeout,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTextVoice {
    pub name: GuestBytes,
    pub class: GuestBytes,
    pub src: GuestBytes,
    pub should_play: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "origin", rename_all = "snake_case")]
pub enum SavedTextSource {
    LoadText {
        frame_name: GuestBytes,
        box_name: GuestBytes,
        text_id: GuestBytes,
        #[serde(default)]
        source_file: GuestBytes,
        raw_bytes: GuestBytes,
        #[serde(default)]
        value_expansions: Vec<(usize, GuestBytes)>,
        file_base_offset: usize,
        box_w: i32,
        box_h: i32,
        x_spacing: i32,
        y_spacing: i32,
        initial_style: SavedFontStyle,
    },
    CreateText {
        raw_bytes: GuestBytes,
        #[serde(default)]
        value_expansions: Vec<(usize, GuestBytes)>,
        box_w: i32,
        box_h: i32,
        auto_w: bool,
        auto_h: bool,
        initial_style: SavedFontStyle,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedForegroundMovie {
    pub path: GuestBytes,
    pub allow_interrupt: bool,
    pub saved_skip: i32,
    pub started_at: u64,
    pub last_copy: u64,
    #[serde(default)]
    pub finished: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTextIcon {
    pub owner: u64,
    pub kind: u8,
    pub x: i32,
    pub y: i32,
    pub started_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedFontGlyph {
    pub code: u16,
    pub handle: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedScrollbarOrientation {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedBacklogLayout {
    pub row_max: i32,
    pub voice_icon_x: i32,
    pub position_x: i32,
    pub position_y: i32,
    pub row_interval: i32,
    pub character_width: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedObjectPayload {
    Rectangle {
        width: i32,
        height: i32,
        argb: u32,
        #[serde(default)]
        original_argb: Option<u32>,
        #[serde(default)]
        tone: Option<SavedToneKind>,
    },
    Texture {
        source: SavedImageSource,
        #[serde(default)]
        filter: SavedSurfaceFilter,
    },
    Movie {
        path: GuestBytes,
        looping: bool,
        packed_alpha: bool,
        clock: SavedMovieClock,
        last_copy: u64,
        #[serde(default)]
        seek_offset_ms: u64,
        #[serde(default)]
        finished: bool,
        #[serde(default)]
        filter: SavedSurfaceFilter,
    },
    Sound {
        category: SavedCategory,
        path: GuestBytes,
        volume: i32,
        pan: i32,
        frequency: i32,
        loop_points_ms: Option<(i32, i32)>,
        playback: SavedPlayback,
        looping: bool,
        #[serde(default)]
        compulsory_suspend: bool,
        #[serde(default)]
        position_ms: u64,
        volume_action: Option<SavedTween1>,
        pan_action: Option<SavedTween1>,
        frequency_action: Option<SavedTween1>,
    },
    Font {
        face: GuestBytes,
        size: i32,
        fill_rgb: u32,
        outline_rgb: u32,
        weight: i32,
        direction: u32,
        glyphs: Vec<SavedFontGlyph>,
    },
    Text {
        source: Box<SavedTextSource>,
        slot_index: usize,
        waiting_state: u8,
        active_inline: Option<usize>,
        pending_wait_ms: u64,
        interval_override_ms: i32,
        last_tick_ms: u64,
        revealed_chars: u32,
        #[serde(default)]
        prompt_revealed_chars: Option<u32>,
        #[serde(default)]
        page_last_text_captured: Option<bool>,
        #[serde(default)]
        auto_timer_armed: bool,
        log_enabled: bool,
        icon_enabled: bool,
        push_text: bool,
        finished: bool,
        active_voice: Option<SavedTextVoice>,
        #[serde(default)]
        voice_playing: bool,
        #[serde(default)]
        voice_position_ms: u64,
        #[serde(default)]
        slot_read_checked: bool,
        #[serde(default)]
        slot_header_applied: bool,
        #[serde(default)]
        filter: SavedSurfaceFilter,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        filter_op_slots: Vec<usize>,
    },
    Image {
        source: SavedImageSource,
        #[serde(default)]
        filter: SavedSurfaceFilter,
    },
    Mask {
        source: SavedImageSource,
        inherit_position: bool,
        #[serde(default)]
        filter: SavedSurfaceFilter,
    },
    Choice {
        state: GuestBytes,
    },
    Window {
        width: i32,
        height: i32,
        inherit_transform: bool,
    },
    Group,
    Process {
        function: GuestBytes,
        active: bool,
    },
    Cube {
        faces: Vec<SavedCubeFace>,
        fov_deg: u32,
        scale: [i32; 3],
    },
    Camera {
        #[serde(default)]
        orig_z: Option<i32>,
    },
    Effect {
        width: u32,
        height: u32,
        curvature: f64,
        distance: f64,
    },
    Scrollbar {
        source: SavedImageSource,
        orientation: SavedScrollbarOrientation,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        position: usize,
        enabled: bool,
        #[serde(default)]
        bound_backlog: Option<u64>,
    },
    Backlog {
        layout: SavedBacklogLayout,
        font_style: SavedFontStyle,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedObject {
    pub node: SavedNode,
    pub payload: SavedObjectPayload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedLink {
    pub from: u64,
    pub direction: GuestBytes,
    pub to: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTransition {
    pub target_id: u64,
    pub source: SavedImageSource,
    pub time: SavedTween1,
    pub edge: i32,
    pub from: i32,
    pub to: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedScene {
    pub now: u64,
    #[serde(default)]
    pub action_now: Option<u64>,
    #[serde(default)]
    pub action_frac: f64,
    pub last_order: u64,
    pub last_glyph_handle: u64,
    pub focus: Option<u64>,
    pub links: Vec<SavedLink>,
    pub transitions: Vec<SavedTransition>,
    pub objects: Vec<SavedObject>,
    #[serde(default)]
    pub active_font: Option<SavedFontStyle>,
    #[serde(default)]
    pub text_icon: Option<SavedTextIcon>,
    #[serde(default)]
    pub foreground_movie: Option<SavedForegroundMovie>,
    #[serde(default)]
    pub video_capture: Option<SavedImageSource>,
}
