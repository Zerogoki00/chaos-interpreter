//! Versioned portable save/load snapshots (`schema_version = 1`).
//!
//! Captures and restores the full logical VM state (loaded chapter root paths & instance IDs,
//! foreground and worker stacks, waits, frame locals), variables (`$` scenario + `#` common +
//! RNG seed), backlog, and scene objects (including transforms, pivots, smoothing, tweens,
//! transitions, choices, windows, fonts, sounds, movies, and inline compressed `SCREEN` captures).
//!
//! Live restoration (`Snapshot::restore`) is transactional: the entire restored VM, scene,
//! backlog, and scenario variable table are validated and reconstructed before mutating the
//! running VM, preserving live `#` common variables and leaving the VM untouched on any error.

use crate::backlog::{Backlog, BacklogEntry, MAX_WORD_IN_ROW};
use crate::image::{decode_image, ImageSurface};
use crate::movie::MovieDecoder;
use crate::render::BlendMode;
use crate::scene::{
    ActionMask, ColorRect, Ease, Font, FontGlyph, Kind as SceneKind, LoadedImage, ManagerIndex,
    Movie, MovieClock, Node, Object, ObjectId, Scene, SolidSurface, Texture, TextureSource,
    Transition, Tween, Window, CHOICE_STATES,
};
use crate::script::vm::{
    Activation, Chapter, Process, Selection, Value, Variables, Vm, Wait, Wake,
};
use crate::script::FrameId;
use crate::sound::{find_asset, AudioBackend, Category, Playback};
use crate::vfs::display_bytes;
use anyhow::{bail, ensure, Context, Result};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::rc::Rc;
use std::sync::Arc;

/// Current portable snapshot schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// Safety cap for inline `SCREEN` image surfaces decoded from untrusted snapshot JSON.
const MAX_INLINE_IMAGE_DIM: i32 = 16_384;
const MAX_INLINE_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

/// Lossless JSON encoding for raw guest CP932 byte strings.
///
/// Valid UTF-8 sequences serialize as plain JSON strings; arbitrary non-UTF-8 byte sequences
/// (such as CP932 Japanese text and paths) serialize as `{"hex": "..."}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GuestBytes(pub Vec<u8>);

impl GuestBytes {
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for GuestBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl From<&[u8]> for GuestBytes {
    fn from(bytes: &[u8]) -> Self {
        Self(bytes.to_vec())
    }
}

#[derive(Serialize, Deserialize)]
struct HexBytes {
    hex: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GuestBytesRepr {
    Utf8(String),
    Hex(HexBytes),
}

impl Serialize for GuestBytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match std::str::from_utf8(&self.0) {
            Ok(text) => serializer.serialize_str(text),
            Err(_) => HexBytes {
                hex: hex::encode(&self.0),
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for GuestBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        match GuestBytesRepr::deserialize(deserializer)? {
            GuestBytesRepr::Utf8(text) => Ok(Self(text.into_bytes())),
            GuestBytesRepr::Hex(HexBytes { hex }) => hex::decode(&hex)
                .map(Self)
                .map_err(serde::de::Error::custom),
        }
    }
}

/// Persistent `#` common-variable store written by `Save(0)` and alongside numbered slot saves.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommonSnapshot {
    pub schema_version: u32,
    pub common: Vec<SavedVar>,
}

impl CommonSnapshot {
    pub fn capture(variables: &Variables) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            common: variables
                .common_entries()
                .into_iter()
                .map(|(name, value)| SavedVar {
                    name: GuestBytes(name),
                    value: SavedValue::from(&value),
                })
                .collect(),
        }
    }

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

    pub fn restore(&self, variables: &mut Variables) -> Result<()> {
        ensure!(
            self.schema_version == SCHEMA_VERSION,
            "unsupported common snapshot schema version {} (expected {})",
            self.schema_version,
            SCHEMA_VERSION
        );
        validate_finite_vars(&self.common)?;
        variables.replace_common(
            self.common
                .iter()
                .map(|var| (var.name.0.clone(), Value::from(&var.value))),
        )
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

fn validate_finite_vars(vars: &[SavedVar]) -> Result<()> {
    for var in vars {
        if let SavedValue::Number(n) = var.value {
            ensure!(
                n.is_finite(),
                "cannot serialize non-finite numeric variable {:?}",
                display_bytes(&var.name.0)
            );
        }
    }
    Ok(())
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedChapter {
    pub instance: u64,
    pub root_path: GuestBytes,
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
    pub choice: GuestBytes,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedActivation {
    pub chapter_instance: u64,
    pub chapter_slot: usize,
    pub frame: usize,
    pub frame_name: GuestBytes,
    pub pc: usize,
    pub prefix: Option<GuestBytes>,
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
            Category::Silent => Self::Silent,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedNode {
    pub id: u64,
    pub manager: u64,
    pub parent: Option<u64>,
    pub children: Vec<u64>,
    pub name: GuestBytes,
    pub alias: Option<GuestBytes>,
    pub locked: bool,
    pub disused: bool,
    pub priority: i32,
    pub x: i32,
    pub y: i32,
    pub opacity: u8,
    pub pivot: Option<(i32, i32)>,
    pub smoothing: bool,
    pub zoom: [i32; 2],
    pub mode: SavedBlendMode,
    pub erased: bool,
    pub fade: Option<SavedTween1>,
    pub movement: Option<SavedTween2>,
    pub scaling: Option<SavedTween2>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedImageSource {
    Asset {
        path: GuestBytes,
    },
    Screen {
        width: i32,
        height: i32,
        has_alpha: bool,
        pixels_zlib_b64: String,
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
pub struct SavedFontGlyph {
    pub code: u16,
    pub handle: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedObjectPayload {
    Rectangle {
        width: i32,
        height: i32,
        argb: u32,
    },
    Texture {
        source: SavedImageSource,
    },
    Movie {
        path: GuestBytes,
        looping: bool,
        packed_alpha: bool,
        clock: SavedMovieClock,
        last_copy: u64,
        #[serde(default)]
        seek_offset_ms: u64,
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
    Image {
        source: SavedImageSource,
    },
    Mask {
        source: SavedImageSource,
        inherit_position: bool,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedScene {
    pub now: u64,
    pub last_order: u64,
    pub last_glyph_handle: u64,
    pub focus: Option<u64>,
    pub links: Vec<SavedLink>,
    pub transitions: Vec<SavedTransition>,
    pub objects: Vec<SavedObject>,
}

impl Snapshot {
    /// Capture a portable snapshot of `vm`.
    ///
    /// When `resume_pc` is `Some(pc)` (called from `Save(slot)`), the calling process's top
    /// activation records `pc` (the byte *after* `Save(slot)`) so restoration resumes cleanly at
    /// the next statement, matching native `0x40FCE0`.
    pub fn capture(vm: &Vm, resume_pc: Option<usize>) -> Result<Self> {
        let mut chapter_map: BTreeMap<u64, Chapter> = BTreeMap::new();
        for process in &vm.processes {
            chapter_map.insert(process.chapter.instance, process.chapter);
            for activation in &process.stack {
                chapter_map.insert(activation.chapter.instance, activation.chapter);
            }
        }
        let chapters: Vec<SavedChapter> = chapter_map
            .values()
            .map(|&ch| SavedChapter {
                instance: ch.instance,
                root_path: GuestBytes(vm.sources.root_path_of(ch).to_vec()),
            })
            .collect();

        let mut processes = Vec::with_capacity(vm.processes.len());
        for (proc_idx, process) in vm.processes.iter().enumerate() {
            let entry_slot = process
                .entry
                .slot
                .checked_sub(process.chapter.first)
                .context("process entry slot outside chapter range")?;
            let entry_name = vm.sources.files[process.entry.slot].frames[process.entry.frame]
                .name
                .clone();
            let stack_len = process.stack.len();
            let mut stack = Vec::with_capacity(stack_len);
            for (act_idx, act) in process.stack.iter().enumerate() {
                let chapter_slot = act
                    .id
                    .slot
                    .checked_sub(act.chapter.first)
                    .context("activation slot outside chapter range")?;
                let frame_name = vm.sources.files[act.id.slot].frames[act.id.frame]
                    .name
                    .clone();
                let pc = if proc_idx == vm.running && act_idx + 1 == stack_len {
                    resume_pc.unwrap_or(act.pc)
                } else {
                    act.pc
                };
                stack.push(SavedActivation {
                    chapter_instance: act.chapter.instance,
                    chapter_slot,
                    frame: act.id.frame,
                    frame_name: GuestBytes(frame_name),
                    pc,
                    prefix: act.prefix.as_deref().map(GuestBytes::from),
                    active_loop: act.active_loop,
                    selecting: act.selecting.as_ref().map(|(sel, choice)| SavedSelecting {
                        selection: SavedSelection {
                            pc: sel.pc,
                            body: sel.body,
                            close: sel.close,
                        },
                        choice: GuestBytes(choice.clone()),
                    }),
                });
            }
            let wait = process.wait.as_ref().map(capture_wait);
            processes.push(SavedProcess {
                object_id: process.object_id.map(|id| id.0),
                prefix: process.prefix.as_deref().map(GuestBytes::from),
                chapter_instance: process.chapter.instance,
                entry_slot,
                entry_frame: process.entry.frame,
                entry_name: GuestBytes(entry_name),
                stack,
                paused: process.paused,
                wait,
                initializing: process.initializing,
            });
        }

        let mut locals: Vec<SavedLocal> = vm
            .locals
            .iter()
            .filter_map(|(&(instance, frame_id), values)| {
                let ch = chapter_map.get(&instance)?;
                let chapter_slot = frame_id.slot.checked_sub(ch.first)?;
                Some(SavedLocal {
                    chapter_instance: instance,
                    chapter_slot,
                    frame: frame_id.frame,
                    values: values.iter().cloned().map(GuestBytes).collect(),
                })
            })
            .collect();
        locals.sort_by_key(|l| (l.chapter_instance, l.chapter_slot, l.frame));

        let next_process = if resume_pc.is_some() && !vm.processes.is_empty() {
            (vm.running + 1) % vm.processes.len()
        } else {
            vm.next_process.min(vm.processes.len().saturating_sub(1))
        };

        let variables = SavedVariables {
            scenario: vm
                .variables
                .scenario_entries()
                .into_iter()
                .map(|(name, value)| SavedVar {
                    name: GuestBytes(name),
                    value: SavedValue::from(&value),
                })
                .collect(),
            common: vm
                .variables
                .common_entries()
                .into_iter()
                .map(|(name, value)| SavedVar {
                    name: GuestBytes(name),
                    value: SavedValue::from(&value),
                })
                .collect(),
            random_seed: vm.variables.random_seed(),
        };

        let backlog = SavedBacklog {
            word_in_row: vm.backlog.word_in_row,
            code_units: vm.backlog.code_units.clone(),
            current_col: vm.backlog.current_col,
            rows: vm.backlog.rows,
            lines: vm.backlog.lines,
            enabled: vm.backlog.enabled,
            dirty: vm.backlog.dirty,
            entries: vm
                .backlog
                .entries
                .iter()
                .map(|e| SavedBacklogEntry {
                    text: GuestBytes(e.text.clone()),
                    voice_path: e.voice_path.clone().map(GuestBytes),
                    voice_class: e.voice_class.clone().map(GuestBytes),
                })
                .collect(),
        };

        let scene = vm
            .scene
            .as_ref()
            .map(|scene| capture_scene(scene, vm.host.audio()))
            .transpose()?;

        Ok(Self {
            schema_version: SCHEMA_VERSION,
            guest_time_ms: vm.now_ms,
            variables,
            backlog,
            vm: SavedVm {
                next_instance: vm.sources.next_instance,
                chapters,
                processes,
                locals,
                running: vm.running,
                next_process,
                pointer_position: vm.pointer_position,
                needs_present_process_sync: vm.needs_present_process_sync,
            },
            scene,
        })
    }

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

    /// Transactionally restore `self` into `vm`.
    ///
    /// Live `#` common variables are preserved (matching native `0x45B670` / `0x450E20`),
    /// `$` scenario variables and `random_seed` are restored, reactive `SYSTEM_*` hooks are
    /// replayed, and the audio backend is re-synced to the restored scene sounds.
    /// If any validation, script reload, or asset decode fails, `vm` is left unmodified.
    pub fn restore(&self, vm: &mut Vm) -> Result<()> {
        ensure!(
            self.schema_version == SCHEMA_VERSION,
            "unsupported snapshot schema version {} (expected {})",
            self.schema_version,
            SCHEMA_VERSION
        );
        let proc_count = self.vm.processes.len();
        ensure!(proc_count > 0, "snapshot contains no foreground process");
        ensure!(
            self.vm.running < proc_count && self.vm.next_process < proc_count,
            "snapshot process scheduler index out of bounds"
        );
        ensure!(
            self.vm.processes[0].object_id.is_none(),
            "snapshot foreground process cannot reference a scene object"
        );
        ensure!(
            (1..=MAX_WORD_IN_ROW).contains(&self.backlog.word_in_row),
            "invalid snapshot backlog word_in_row {}",
            self.backlog.word_in_row
        );
        ensure!(
            self.backlog.rows >= 0 && self.backlog.lines >= 0,
            "invalid snapshot backlog counters (rows={}, lines={})",
            self.backlog.rows,
            self.backlog.lines
        );
        if let Some(saved_scene) = &self.scene {
            ensure!(
                saved_scene.now == self.guest_time_ms,
                "snapshot scene time {} does not match guest_time_ms {}",
                saved_scene.now,
                self.guest_time_ms
            );
        }

        // Validate Wait::Initializer bounds and acyclicity before loading any chapters or assets.
        for (proc_idx, saved) in self.vm.processes.iter().enumerate() {
            if let Some(SavedWait::Initializer { worker }) = &saved.wait {
                ensure!(
                    *worker > 0 && *worker < proc_count && *worker != proc_idx,
                    "invalid snapshot initializer worker index {worker} for process {proc_idx}"
                );
                let mut cur = Some(*worker);
                let mut depth = 0usize;
                while let Some(idx) = cur {
                    depth += 1;
                    ensure!(
                        idx != proc_idx && depth <= proc_count,
                        "snapshot initializer wait chain contains a cycle at process {proc_idx}"
                    );
                    cur = match &self.vm.processes[idx].wait {
                        Some(SavedWait::Initializer { worker: next }) => Some(*next),
                        _ => None,
                    };
                }
            }
        }

        // 1. Validate scenario (and common) variables before mutating anything.
        validate_finite_vars(&self.variables.scenario)?;
        validate_finite_vars(&self.variables.common)?;
        let mut restored_scenario = HashMap::with_capacity(self.variables.scenario.len());
        for var in &self.variables.scenario {
            ensure!(
                var.name.0.starts_with(b"$"),
                "snapshot scenario variable {:?} must start with '$'",
                display_bytes(&var.name.0)
            );
            ensure!(
                restored_scenario
                    .insert(var.name.0.clone(), Value::from(&var.value))
                    .is_none(),
                "duplicate snapshot scenario variable {:?}",
                display_bytes(&var.name.0)
            );
        }
        ensure!(
            restored_scenario.len() <= 2048,
            "snapshot exceeds 2048 scenario variables"
        );

        // 2. Reconstruct Scene if present (before chapter loading so scene errors avoid touching `vm.sources`).
        let mut restored_scene = match (&self.scene, &vm.vfs) {
            (Some(saved_scene), Some(vfs)) => Some(restore_scene(saved_scene, Arc::clone(vfs))?),
            (Some(_), None) => bail!("restoring a scene snapshot requires a mounted VFS"),
            (None, _) => None,
        };

        // Cross-validate worker process object IDs against the restored scene.
        let mut seen_worker_oids = HashSet::new();
        for (proc_idx, saved) in self.vm.processes.iter().enumerate().skip(1) {
            if let Some(raw_oid) = saved.object_id {
                let oid = ObjectId(raw_oid);
                ensure!(
                    seen_worker_oids.insert(oid),
                    "duplicate snapshot worker object_id {raw_oid}"
                );
                let scene = restored_scene.as_ref().with_context(|| {
                    format!(
                        "snapshot worker {proc_idx} references object {raw_oid} without a scene"
                    )
                })?;
                ensure!(
                    matches!(scene.objects.get(&oid), Some(Object::Process { .. })),
                    "snapshot worker {proc_idx} object_id {raw_oid} does not reference a Process object"
                );
            }
        }

        // 3. Load or reuse every chapter referenced in the snapshot into `vm.sources`
        //    (preserving previously cached slots so older traced FrameIds remain valid).
        let mut chapter_map: HashMap<u64, Chapter> = HashMap::with_capacity(self.vm.chapters.len());
        let mut max_instance = self.vm.next_instance;
        for saved in &self.vm.chapters {
            ensure!(
                !chapter_map.contains_key(&saved.instance),
                "duplicate snapshot chapter instance {}",
                saved.instance
            );
            let slots = vm
                .sources
                .load_chapter_slots(vm.vfs.as_deref(), &saved.root_path.0)
                .with_context(|| {
                    format!(
                        "loading chapter {} for restore",
                        display_bytes(&saved.root_path.0)
                    )
                })?;
            chapter_map.insert(
                saved.instance,
                Chapter {
                    instance: saved.instance,
                    first: slots.start,
                    end: slots.end,
                },
            );
            max_instance = max_instance.max(saved.instance.saturating_add(1));
        }

        let resolve_frame = |instance: u64,
                             slot_offset: usize,
                             frame: usize|
         -> Result<(Chapter, FrameId)> {
            let &chapter = chapter_map
                .get(&instance)
                .with_context(|| format!("unknown snapshot chapter instance {instance}"))?;
            let slot = chapter
                .first
                .checked_add(slot_offset)
                .filter(|&s| s < chapter.end)
                .with_context(|| {
                    format!("snapshot file slot {slot_offset} out of range for chapter {instance}")
                })?;
            let file = &vm.sources.files[slot];
            ensure!(
                frame < file.frames.len(),
                "snapshot frame index {frame} out of range for {}",
                display_bytes(&file.path)
            );
            Ok((chapter, FrameId { slot, frame }))
        };

        // 4. Reconstruct processes and validate all PCs, selections, and waits.
        let mut processes = Vec::with_capacity(proc_count);
        for saved in &self.vm.processes {
            let (chapter, entry) =
                resolve_frame(saved.chapter_instance, saved.entry_slot, saved.entry_frame)?;
            let entry_frame = &vm.sources.files[entry.slot].frames[entry.frame];
            ensure!(
                entry_frame.name == saved.entry_name.0,
                "snapshot entry frame mismatch: expected {:?}, found {:?}",
                display_bytes(&saved.entry_name.0),
                display_bytes(&entry_frame.name)
            );
            let mut stack = Vec::with_capacity(saved.stack.len());
            for act in &saved.stack {
                let (act_chapter, id) =
                    resolve_frame(act.chapter_instance, act.chapter_slot, act.frame)?;
                let file = &vm.sources.files[id.slot];
                let frame = &file.frames[id.frame];
                ensure!(
                    frame.name == act.frame_name.0,
                    "snapshot stack frame mismatch: expected {:?}, found {:?}",
                    display_bytes(&act.frame_name.0),
                    display_bytes(&frame.name)
                );
                let pc_limit = frame.end.saturating_add(1).min(file.bytes.len());
                ensure!(
                    act.pc >= frame.body && act.pc <= pc_limit,
                    "snapshot pc {} outside frame bounds {}..={pc_limit}",
                    act.pc,
                    frame.body
                );
                if let Some((cond, end)) = act.active_loop {
                    ensure!(
                        cond >= frame.body
                            && cond <= end
                            && end <= frame.end
                            && end < file.bytes.len(),
                        "invalid snapshot loop bounds ({cond}, {end}) for frame {}..={}",
                        frame.body,
                        frame.end
                    );
                }
                let selecting = match &act.selecting {
                    Some(sel) => {
                        let s = validate_selection(
                            &sel.selection,
                            frame.body,
                            frame.end,
                            file.bytes.len(),
                        )?;
                        Some((s, sel.choice.0.clone()))
                    }
                    None => None,
                };
                stack.push(Activation {
                    id,
                    pc: act.pc,
                    chapter: act_chapter,
                    prefix: act.prefix.as_ref().map(|p| Rc::from(p.0.as_slice())),
                    active_loop: act.active_loop,
                    selecting,
                });
            }
            let top_bounds = stack.last().map(|a| {
                let file = &vm.sources.files[a.id.slot];
                let f = &file.frames[a.id.frame];
                (f.body, f.end, file.bytes.len())
            });
            let wait = match &saved.wait {
                Some(SavedWait::Call { resume, on }) => {
                    let (body, end, file_len) =
                        top_bounds.context("snapshot call wait has empty stack")?;
                    let resume_limit = end.saturating_add(1).min(file_len);
                    ensure!(
                        *resume >= body && *resume <= resume_limit,
                        "invalid snapshot wait resume offset {resume} for frame {body}..={resume_limit}"
                    );
                    Some(Wait::Call {
                        resume: *resume,
                        on: restore_wake(on),
                    })
                }
                Some(SavedWait::Initializer { worker }) => Some(Wait::Initializer(*worker)),
                Some(SavedWait::Start) => Some(Wait::Start),
                Some(SavedWait::Choice { selection }) => {
                    let (body, end, file_len) =
                        top_bounds.context("snapshot choice wait has empty stack")?;
                    Some(Wait::Choice(validate_selection(
                        selection, body, end, file_len,
                    )?))
                }
                None => None,
            };
            processes.push(Process {
                object_id: saved.object_id.map(ObjectId),
                prefix: saved.prefix.as_ref().map(|p| Rc::from(p.0.as_slice())),
                entry,
                chapter,
                stack,
                paused: saved.paused,
                wait,
                initializing: saved.initializing,
            });
        }

        // 5. Reconstruct frame locals.
        let mut locals = HashMap::with_capacity(self.vm.locals.len());
        for saved in &self.vm.locals {
            let (_, id) = resolve_frame(saved.chapter_instance, saved.chapter_slot, saved.frame)?;
            locals.insert(
                (saved.chapter_instance, id),
                saved.values.iter().map(|v| v.0.clone()).collect(),
            );
        }

        // 6. Reconstruct Backlog.
        let backlog = Backlog {
            word_in_row: self.backlog.word_in_row,
            code_units: self.backlog.code_units.clone(),
            current_col: self.backlog.current_col,
            rows: self.backlog.rows,
            lines: self.backlog.lines,
            enabled: self.backlog.enabled,
            dirty: self.backlog.dirty,
            entries: self
                .backlog
                .entries
                .iter()
                .map(|e| BacklogEntry {
                    text: e.text.0.clone(),
                    voice_path: e.voice_path.as_ref().map(|v| v.0.clone()),
                    voice_class: e.voice_class.as_ref().map(|v| v.0.clone()),
                })
                .collect(),
        };

        // 7. Transactionally sync audio BEFORE mutating any VM fields: if syncing the restored
        //    scene fails, restore the old scene's audio (including live positions and clock)
        //    and return `Err` with `vm` untouched.
        if let Some(old_scene) = &mut vm.scene {
            old_scene.snapshot_audio_positions(vm.host.audio());
            old_scene.clear_all_audio(vm.host.audio_mut());
        }
        if let Some(new_scene) = &mut restored_scene {
            if let Err(err) = new_scene.sync_all_audio(vm.host.audio_mut()) {
                if let Some(old_scene) = &mut vm.scene {
                    let _ = old_scene.sync_all_audio(vm.host.audio_mut());
                }
                return Err(err);
            }
        }

        // 8. Commit infallibly: swap VM/scene/backlog/scenario state and reconcile SYSTEM_* hooks.
        vm.sources.next_instance = vm.sources.next_instance.max(max_instance);
        vm.processes = processes;
        vm.locals = locals;
        vm.running = self.vm.running;
        vm.next_process = self.vm.next_process;
        vm.now_ms = self.guest_time_ms;
        vm.pointer_position = self.vm.pointer_position;
        vm.scene = restored_scene;
        vm.backlog = backlog;
        vm.needs_present_process_sync = self.vm.needs_present_process_sync;
        vm.variables.replace_scenario_map(restored_scenario);
        vm.variables.set_random_seed(self.variables.random_seed);
        vm.host.set_guest_time_ms(vm.now_ms);
        vm.rebuild_system_state_and_reconcile_host();
        Ok(())
    }
}

fn capture_wait(wait: &Wait) -> SavedWait {
    match wait {
        Wait::Call { resume, on } => SavedWait::Call {
            resume: *resume,
            on: match on {
                Wake::Time(until_ms) => SavedWake::Time {
                    until_ms: *until_ms,
                },
                Wake::Key(until_ms) => SavedWake::Key {
                    until_ms: *until_ms,
                },
                Wake::Action {
                    manager,
                    target,
                    mask,
                    timeout,
                } => SavedWake::Action {
                    manager: *manager,
                    target: GuestBytes(target.clone()),
                    mask_bits: mask.bits(),
                    timeout_ms: *timeout,
                },
            },
        },
        Wait::Initializer(worker) => SavedWait::Initializer { worker: *worker },
        Wait::Start => SavedWait::Start,
        Wait::Choice(sel) => SavedWait::Choice {
            selection: SavedSelection {
                pc: sel.pc,
                body: sel.body,
                close: sel.close,
            },
        },
    }
}

fn restore_wake(wake: &SavedWake) -> Wake {
    match wake {
        SavedWake::Time { until_ms } => Wake::Time(*until_ms),
        SavedWake::Key { until_ms } => Wake::Key(*until_ms),
        SavedWake::Action {
            manager,
            target,
            mask_bits,
            timeout_ms,
        } => Wake::Action {
            manager: *manager,
            target: target.0.clone(),
            mask: ActionMask::from_bits(*mask_bits),
            timeout: *timeout_ms,
        },
    }
}

fn validate_selection(
    sel: &SavedSelection,
    body: usize,
    end: usize,
    file_len: usize,
) -> Result<Selection> {
    ensure!(
        sel.pc >= body
            && sel.pc <= sel.body
            && sel.body <= sel.close
            && sel.close <= end
            && sel.close < file_len,
        "invalid snapshot selection bounds ({}, {}, {}) for frame {body}..={end}",
        sel.pc,
        sel.body,
        sel.close
    );
    Ok(Selection {
        pc: sel.pc,
        body: sel.body,
        close: sel.close,
    })
}

fn validate_ease(ease: SavedEase) -> Result<Ease> {
    match ease {
        SavedEase::Accel { power } | SavedEase::Decel { power } => {
            ensure!(
                (1..=16).contains(&power),
                "invalid snapshot ease power {power}"
            );
        }
        _ => {}
    }
    Ok(ease.into())
}

fn validate_tween1(tween: &SavedTween1, now: u64) -> Result<Tween<1>> {
    ensure!(
        tween.start <= tween.end && tween.start <= now,
        "invalid snapshot tween bounds ({}..={}) at time {now}",
        tween.start,
        tween.end
    );
    Ok(Tween {
        start: tween.start,
        end: tween.end,
        from: tween.from,
        to: tween.to,
        ease: validate_ease(tween.ease)?,
    })
}

fn validate_tween2(tween: &SavedTween2, now: u64) -> Result<Tween<2>> {
    ensure!(
        tween.start <= tween.end && tween.start <= now,
        "invalid snapshot tween bounds ({}..={}) at time {now}",
        tween.start,
        tween.end
    );
    Ok(Tween {
        start: tween.start,
        end: tween.end,
        from: tween.from,
        to: tween.to,
        ease: validate_ease(tween.ease)?,
    })
}

fn capture_node(node: &Node) -> SavedNode {
    SavedNode {
        id: node.id.0,
        manager: node.manager,
        parent: node.parent.map(|id| id.0),
        children: node.children.iter().map(|id| id.0).collect(),
        name: GuestBytes(node.name.clone()),
        alias: node.alias.clone().map(GuestBytes),
        locked: node.locked,
        disused: node.disused,
        priority: node.priority,
        x: node.x,
        y: node.y,
        opacity: node.opacity,
        pivot: node.pivot,
        smoothing: node.smoothing,
        zoom: node.zoom,
        mode: node.mode.into(),
        erased: node.erased,
        fade: node.fade.map(Into::into),
        movement: node.movement.map(Into::into),
        scaling: node.scaling.map(Into::into),
    }
}

fn restore_node(saved: &SavedNode, kind: SceneKind, now: u64) -> Result<Node> {
    Ok(Node {
        id: ObjectId(saved.id),
        manager: saved.manager,
        parent: saved.parent.map(ObjectId),
        children: saved.children.iter().copied().map(ObjectId).collect(),
        name: saved.name.0.clone(),
        alias: saved.alias.as_ref().map(|a| a.0.clone()),
        locked: saved.locked,
        disused: saved.disused,
        priority: saved.priority,
        x: saved.x,
        y: saved.y,
        opacity: saved.opacity,
        pivot: saved.pivot,
        smoothing: saved.smoothing,
        kind,
        zoom: saved.zoom,
        mode: saved.mode.into(),
        erased: saved.erased,
        fade: saved
            .fade
            .as_ref()
            .map(|t| validate_tween1(t, now))
            .transpose()?,
        movement: saved
            .movement
            .as_ref()
            .map(|t| validate_tween2(t, now))
            .transpose()?,
        scaling: saved
            .scaling
            .as_ref()
            .map(|t| validate_tween2(t, now))
            .transpose()?,
    })
}

fn capture_image_source(
    source: &TextureSource,
    source_path: Option<&[u8]>,
    surface: &ImageSurface,
) -> Result<SavedImageSource> {
    match (source, source_path) {
        (TextureSource::Asset(_), Some(path)) => Ok(SavedImageSource::Asset {
            path: GuestBytes(path.to_vec()),
        }),
        _ => {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            encoder
                .write_all(&surface.pixels)
                .context("compressing inline snapshot image")?;
            let compressed = encoder
                .finish()
                .context("finalizing inline snapshot image")?;
            Ok(SavedImageSource::Screen {
                width: surface.width,
                height: surface.height,
                has_alpha: surface.has_alpha,
                pixels_zlib_b64: base64_encode(&compressed),
            })
        }
    }
}

fn restore_image_source(saved: &SavedImageSource, vfs: &crate::vfs::Vfs) -> Result<LoadedImage> {
    match saved {
        SavedImageSource::Asset { path } => {
            let asset = vfs.resolve(&path.0)?;
            let bytes = asset.read_all()?;
            let surface = decode_image(&bytes)?
                .with_context(|| format!("unrecognized image asset {}", display_bytes(&path.0)))?;
            Ok(LoadedImage {
                source: TextureSource::Asset(asset),
                source_path: Some(path.0.clone()),
                surface: Rc::new(surface),
            })
        }
        SavedImageSource::Screen {
            width,
            height,
            has_alpha,
            pixels_zlib_b64,
        } => {
            ensure!(
                *width > 0
                    && *height > 0
                    && *width <= MAX_INLINE_IMAGE_DIM
                    && *height <= MAX_INLINE_IMAGE_DIM,
                "invalid inline image dimensions ({width}x{height})"
            );
            let byte_len = u64::from(*width as u32)
                .saturating_mul(u64::from(*height as u32))
                .saturating_mul(4);
            ensure!(
                byte_len <= MAX_INLINE_IMAGE_BYTES,
                "inline image size ({width}x{height}) exceeds safety limit"
            );
            let mut surface =
                ImageSurface::allocate(*width, *height, i64::from(*width), *has_alpha)?;
            let expected = surface.pixels.len();
            let compressed = base64_decode(pixels_zlib_b64)?;
            let mut decoder = ZlibDecoder::new(compressed.as_slice()).take(expected as u64 + 1);
            let mut decoded = Vec::with_capacity(expected);
            decoder
                .read_to_end(&mut decoded)
                .context("decompressing inline snapshot image")?;
            ensure!(
                decoded.len() == expected,
                "inline snapshot image length mismatch: expected {expected}, got {}",
                decoded.len()
            );
            surface.pixels = decoded;
            Ok(LoadedImage {
                source: TextureSource::Screen,
                source_path: None,
                surface: Rc::new(surface),
            })
        }
    }
}

fn capture_scene(scene: &Scene, audio: &dyn AudioBackend) -> Result<SavedScene> {
    let mut objects = Vec::with_capacity(scene.objects.len());
    for obj in scene.objects.values() {
        let node = capture_node(obj.node());
        let payload = match obj {
            Object::Rectangle(r) => SavedObjectPayload::Rectangle {
                width: r.surface.width,
                height: r.surface.height,
                argb: r.surface.argb,
            },
            Object::Texture(t) => SavedObjectPayload::Texture {
                source: capture_image_source(&t.source, t.source_path.as_deref(), &t.surface)?,
            },
            Object::Movie(m) => SavedObjectPayload::Movie {
                path: GuestBytes(m.guest_path.clone()),
                looping: m.looping,
                packed_alpha: m.packed_alpha,
                clock: m.clock.into(),
                last_copy: m.last_copy,
                seek_offset_ms: m.seek_offset_ms,
            },
            Object::Sound(s) => {
                // Read position before `is_playing` so a real-time backend EOF cannot save
                // `Playing` paired with a post-EOF reset position of 0.
                let raw_pos = audio.position_ms(s.sound_id());
                let finished_on_backend = s.playback == Playback::Playing
                    && (s.backend_playing || audio.tracks_playback())
                    && !audio.is_playing(s.sound_id());
                let (playback, position_ms) = if finished_on_backend {
                    (Playback::Stopped, 0)
                } else {
                    (s.playback, raw_pos)
                };
                SavedObjectPayload::Sound {
                    category: s.category.into(),
                    path: GuestBytes(s.guest_path.clone()),
                    volume: s.volume,
                    pan: s.pan,
                    frequency: s.frequency,
                    loop_points_ms: s.loop_points_ms,
                    playback: playback.into(),
                    looping: s.looping,
                    compulsory_suspend: s.compulsory_suspend,
                    position_ms,
                    volume_action: s.volume_action.map(Into::into),
                    pan_action: s.pan_action.map(Into::into),
                    frequency_action: s.frequency_action.map(Into::into),
                }
            }
            Object::Font(f) => SavedObjectPayload::Font {
                face: GuestBytes(f.face.clone()),
                size: f.size,
                fill_rgb: f.fill_rgb,
                outline_rgb: f.outline_rgb,
                weight: f.weight,
                direction: f.direction,
                glyphs: f
                    .glyphs
                    .iter()
                    .map(|g| SavedFontGlyph {
                        code: g.code,
                        handle: g.handle,
                    })
                    .collect(),
            },
            Object::Image { image, .. } => SavedObjectPayload::Image {
                source: capture_image_source(
                    &image.source,
                    image.source_path.as_deref(),
                    &image.surface,
                )?,
            },
            Object::Mask {
                image,
                inherit_position,
                ..
            } => SavedObjectPayload::Mask {
                source: capture_image_source(
                    &image.source,
                    image.source_path.as_deref(),
                    &image.surface,
                )?,
                inherit_position: *inherit_position,
            },
            Object::Choice { state, .. } => SavedObjectPayload::Choice {
                state: GuestBytes(state.to_vec()),
            },
            Object::Window(w) => SavedObjectPayload::Window {
                width: w.width,
                height: w.height,
                inherit_transform: w.inherit_transform,
            },
            Object::Group(_) => SavedObjectPayload::Group,
            Object::Process {
                function, active, ..
            } => SavedObjectPayload::Process {
                function: GuestBytes(function.clone()),
                active: *active,
            },
        };
        objects.push(SavedObject { node, payload });
    }

    let mut links: Vec<SavedLink> = scene
        .links
        .iter()
        .map(|((from, direction), to)| SavedLink {
            from: from.0,
            direction: GuestBytes(direction.clone()),
            to: to.0,
        })
        .collect();
    links.sort_by(|a, b| (a.from, &a.direction, a.to).cmp(&(b.from, &b.direction, b.to)));

    let mut transitions: Vec<SavedTransition> = Vec::with_capacity(scene.transitions.len());
    for (&id, t) in &scene.transitions {
        transitions.push(SavedTransition {
            target_id: id.0,
            source: capture_image_source(&t.source, t.source_path.as_deref(), &t.image)?,
            time: t.time.into(),
            edge: t.edge,
            from: t.from,
            to: t.to,
        });
    }
    transitions.sort_by_key(|t| t.target_id);

    Ok(SavedScene {
        now: scene.now,
        last_order: scene.last_order,
        last_glyph_handle: scene.last_glyph_handle,
        focus: scene.focus.map(|id| id.0),
        links,
        transitions,
        objects,
    })
}

fn restore_scene(saved: &SavedScene, vfs: Arc<crate::vfs::Vfs>) -> Result<Scene> {
    let mut objects = BTreeMap::new();
    let mut managers: HashMap<u64, ManagerIndex> = HashMap::new();
    let mut max_order = saved.last_order;
    let mut max_glyph = saved.last_glyph_handle;

    for entry in &saved.objects {
        let id = ObjectId(entry.node.id);
        ensure!(id.0 > 0, "snapshot object has zero ObjectId");
        ensure!(
            !objects.contains_key(&id),
            "duplicate snapshot ObjectId {}",
            id.0
        );
        max_order = max_order.max(id.0);

        let object = match &entry.payload {
            SavedObjectPayload::Rectangle {
                width,
                height,
                argb,
            } => {
                ensure!(*width > 0 && *height > 0, "invalid saved rectangle size");
                Object::Rectangle(ColorRect {
                    node: restore_node(&entry.node, SceneKind::Rectangle, saved.now)?,
                    surface: SolidSurface {
                        width: *width,
                        height: *height,
                        argb: *argb,
                    },
                })
            }
            SavedObjectPayload::Texture { source } => {
                let image = restore_image_source(source, &vfs)?;
                Object::Texture(Texture {
                    node: restore_node(&entry.node, SceneKind::Texture, saved.now)?,
                    source: image.source,
                    source_path: image.source_path,
                    surface: image.surface,
                })
            }
            SavedObjectPayload::Movie {
                path,
                looping,
                packed_alpha,
                clock,
                last_copy,
                seek_offset_ms,
            } => {
                ensure!(
                    *last_copy <= saved.now,
                    "snapshot movie last_copy ({last_copy}) exceeds scene time {}",
                    saved.now
                );
                if let SavedMovieClock::Playing { started_at } = clock {
                    ensure!(
                        *started_at <= saved.now,
                        "snapshot movie started_at ({started_at}) exceeds scene time {}",
                        saved.now
                    );
                }
                let file = vfs
                    .find_loose(&path.0)?
                    .with_context(|| format!("missing movie asset {}", display_bytes(&path.0)))?;
                let decoder = MovieDecoder::open(&file, *packed_alpha)?
                    .with_context(|| format!("unrecognized movie {}", file.display()))?;
                let movie = Movie::from_restored(
                    restore_node(&entry.node, SceneKind::Movie, saved.now)?,
                    path.0.clone(),
                    *packed_alpha,
                    decoder,
                    *looping,
                    (*clock).into(),
                    *last_copy,
                    *seek_offset_ms,
                    saved.now,
                )?;
                Object::Movie(Box::new(movie))
            }
            SavedObjectPayload::Sound {
                category,
                path,
                volume,
                pan,
                frequency,
                loop_points_ms,
                playback,
                looping,
                compulsory_suspend,
                position_ms,
                volume_action,
                pan_action,
                frequency_action,
            } => {
                let cat = Category::from(*category);
                let asset = if cat == Category::Silent {
                    None
                } else {
                    Some(find_asset(&vfs, &path.0)?.with_context(|| {
                        format!("missing sound asset {}", display_bytes(&path.0))
                    })?)
                };
                Object::Sound(crate::scene::Sound {
                    node: restore_node(&entry.node, SceneKind::Sound, saved.now)?,
                    category: cat,
                    guest_path: path.0.clone(),
                    asset,
                    volume: *volume,
                    pan: (*pan).clamp(-1000, 1000),
                    frequency: (*frequency).max(1),
                    loop_points_ms: *loop_points_ms,
                    playback: (*playback).into(),
                    backend_playing: false,
                    looping: *looping,
                    compulsory_suspend: *compulsory_suspend,
                    restored_position_ms: *position_ms,
                    volume_action: volume_action
                        .as_ref()
                        .map(|t| validate_tween1(t, saved.now))
                        .transpose()?,
                    pan_action: pan_action
                        .as_ref()
                        .map(|t| validate_tween1(t, saved.now))
                        .transpose()?,
                    frequency_action: frequency_action
                        .as_ref()
                        .map(|t| validate_tween1(t, saved.now))
                        .transpose()?,
                })
            }
            SavedObjectPayload::Font {
                face,
                size,
                fill_rgb,
                outline_rgb,
                weight,
                direction,
                glyphs,
            } => {
                let restored_glyphs: Vec<FontGlyph> = glyphs
                    .iter()
                    .map(|g| {
                        max_glyph = max_glyph.max(g.handle);
                        FontGlyph {
                            code: g.code,
                            handle: g.handle,
                        }
                    })
                    .collect();
                Object::Font(Font {
                    node: restore_node(&entry.node, SceneKind::Font, saved.now)?,
                    face: face.0.clone(),
                    size: *size,
                    fill_rgb: *fill_rgb,
                    outline_rgb: *outline_rgb,
                    weight: *weight,
                    direction: *direction,
                    glyphs: restored_glyphs,
                })
            }
            SavedObjectPayload::Image { source } => {
                let image = restore_image_source(source, &vfs)?;
                Object::Image {
                    node: restore_node(&entry.node, SceneKind::Image, saved.now)?,
                    image,
                }
            }
            SavedObjectPayload::Mask {
                source,
                inherit_position,
            } => {
                let image = restore_image_source(source, &vfs)?;
                Object::Mask {
                    node: restore_node(&entry.node, SceneKind::Mask, saved.now)?,
                    image,
                    inherit_position: *inherit_position,
                }
            }
            SavedObjectPayload::Choice { state } => {
                let &static_state = CHOICE_STATES
                    .iter()
                    .find(|&&s| s == state.0.as_slice())
                    .with_context(|| {
                        format!("invalid saved choice state {:?}", display_bytes(&state.0))
                    })?;
                Object::Choice {
                    node: restore_node(&entry.node, SceneKind::Choice, saved.now)?,
                    state: static_state,
                }
            }
            SavedObjectPayload::Window {
                width,
                height,
                inherit_transform,
            } => {
                ensure!(*width >= 0 && *height >= 0, "invalid saved window size");
                Object::Window(Window {
                    node: restore_node(&entry.node, SceneKind::Window, saved.now)?,
                    width: *width,
                    height: *height,
                    inherit_transform: *inherit_transform,
                })
            }
            SavedObjectPayload::Group => {
                Object::Group(restore_node(&entry.node, SceneKind::Group, saved.now)?)
            }
            SavedObjectPayload::Process { function, active } => Object::Process {
                node: restore_node(&entry.node, SceneKind::Process, saved.now)?,
                function: function.0.clone(),
                active: *active,
            },
        };

        let index = managers.entry(entry.node.manager).or_default();
        if entry.node.parent.is_none() {
            index.roots.push(id);
        }
        let replaced = index.by_path.insert(entry.node.name.0.clone(), id);
        ensure!(
            replaced.is_none(),
            "duplicate snapshot object path {:?} in manager {}",
            display_bytes(&entry.node.name.0),
            entry.node.manager
        );
        objects.insert(id, object);
    }

    // Validate bidirectional parent/child links, uniqueness, manager isolation, acyclicity,
    // focus, links, and transitions.
    let object_count = objects.len();
    for obj in objects.values() {
        let node = obj.node();
        if let Some(pid) = node.parent {
            let parent = objects.get(&pid).with_context(|| {
                format!(
                    "snapshot object {} references missing parent {}",
                    node.id.0, pid.0
                )
            })?;
            ensure!(
                parent.node().manager == node.manager,
                "snapshot object {} manager {} does not match parent {} manager {}",
                node.id.0,
                node.manager,
                pid.0,
                parent.node().manager
            );
            ensure!(
                parent.node().children.contains(&node.id),
                "snapshot parent {} does not list child {}",
                pid.0,
                node.id.0
            );
            let mut ancestor = Some(pid);
            let mut depth = 0usize;
            while let Some(cur) = ancestor {
                depth += 1;
                ensure!(
                    cur != node.id && depth <= object_count,
                    "snapshot object {} has cyclic parent chain",
                    node.id.0
                );
                ancestor = objects.get(&cur).and_then(|o| o.node().parent);
            }
        }
        let mut seen_children = HashSet::with_capacity(node.children.len());
        for &cid in &node.children {
            ensure!(
                seen_children.insert(cid),
                "snapshot object {} lists duplicate child {}",
                node.id.0,
                cid.0
            );
            let child = objects.get(&cid).with_context(|| {
                format!(
                    "snapshot object {} references missing child {}",
                    node.id.0, cid.0
                )
            })?;
            ensure!(
                child.node().parent == Some(node.id),
                "snapshot child {} does not reference parent {}",
                cid.0,
                node.id.0
            );
            ensure!(
                child.node().manager == node.manager,
                "snapshot child {} manager {} does not match parent {} manager {}",
                cid.0,
                child.node().manager,
                node.id.0,
                node.manager
            );
        }
    }

    let focus = saved.focus.map(ObjectId);
    if let Some(fid) = focus {
        ensure!(
            matches!(objects.get(&fid), Some(Object::Choice { .. })),
            "snapshot focus {} does not reference a Choice object",
            fid.0
        );
    }

    let mut links = HashMap::with_capacity(saved.links.len());
    for link in &saved.links {
        let from = ObjectId(link.from);
        let to = ObjectId(link.to);
        ensure!(
            objects.contains_key(&from) && objects.contains_key(&to),
            "snapshot focus link ({} -> {}) references missing object",
            from.0,
            to.0
        );
        links.insert((from, link.direction.0.clone()), to);
    }

    let mut transitions = HashMap::with_capacity(saved.transitions.len());
    for t in &saved.transitions {
        let id = ObjectId(t.target_id);
        let target = objects
            .get(&id)
            .with_context(|| format!("snapshot transition references missing object {}", id.0))?;
        ensure!(
            target.node().drawable(),
            "snapshot transition references non-drawable object {}",
            id.0
        );
        ensure!(
            (0..=1000).contains(&t.from)
                && (0..=1000).contains(&t.to)
                && (0..=1000).contains(&t.edge),
            "invalid snapshot transition range (from={}, to={}, edge={})",
            t.from,
            t.to,
            t.edge
        );
        let time = validate_tween1(&t.time, saved.now)?;
        let image = restore_image_source(&t.source, &vfs)?;
        transitions.insert(
            id,
            Transition {
                source: image.source,
                source_path: image.source_path,
                image: image.surface,
                time,
                edge: t.edge,
                from: t.from,
                to: t.to,
            },
        );
    }

    let mut scene = Scene::new(vfs);
    scene.objects = objects;
    scene.managers = managers;
    scene.last_order = max_order;
    scene.last_glyph_handle = max_glyph;
    scene.now = saved.now;
    scene.focus = focus;
    scene.links = links;
    scene.transitions = transitions;
    Ok(scene)
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let bytes = input.as_bytes();
    ensure!(bytes.len().is_multiple_of(4), "invalid base64 length");
    let decode_char = |b: u8| -> Result<u32> {
        match b {
            b'A'..=b'Z' => Ok(u32::from(b - b'A')),
            b'a'..=b'z' => Ok(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Ok(u32::from(b - b'0' + 52)),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => bail!("invalid base64 byte {b:#04x}"),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let c0 = decode_char(chunk[0])?;
        let c1 = decode_char(chunk[1])?;
        if chunk[2] == b'=' {
            ensure!(is_last && chunk[3] == b'=', "invalid base64 padding");
            let triple = (c0 << 18) | (c1 << 12);
            out.push(((triple >> 16) & 0xff) as u8);
        } else if chunk[3] == b'=' {
            ensure!(is_last, "invalid base64 padding");
            let c2 = decode_char(chunk[2])?;
            let triple = (c0 << 18) | (c1 << 12) | (c2 << 6);
            out.push(((triple >> 16) & 0xff) as u8);
            out.push(((triple >> 8) & 0xff) as u8);
        } else {
            let c2 = decode_char(chunk[2])?;
            let c3 = decode_char(chunk[3])?;
            let triple = (c0 << 18) | (c1 << 12) | (c2 << 6) | c3;
            out.push(((triple >> 16) & 0xff) as u8);
            out.push(((triple >> 8) & 0xff) as u8);
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_bytes_round_trips_utf8_and_arbitrary_cp932() -> Result<()> {
        let ascii = GuestBytes(b"nss/boot.nss".to_vec());
        let json = serde_json::to_string(&ascii)?;
        assert_eq!(json, "\"nss/boot.nss\"");
        assert_eq!(serde_json::from_str::<GuestBytes>(&json)?, ascii);

        // Raw CP932 bytes including non-UTF-8 sequences and standalone 0xA0.
        let cp932 = GuestBytes(vec![0x94, 0x77, 0x8C, 0x69, 0xA0, 0xFF]);
        let json = serde_json::to_string(&cp932)?;
        assert!(json.contains("\"hex\""), "{json}");
        assert_eq!(serde_json::from_str::<GuestBytes>(&json)?, cp932);
        Ok(())
    }

    #[test]
    fn base64_round_trips_all_lengths_and_rejects_malformed() -> Result<()> {
        for len in 0..=16 {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let encoded = base64_encode(&data);
            assert_eq!(base64_decode(&encoded)?, data);
        }
        assert!(base64_decode("abc").is_err());
        assert!(base64_decode("ab=d").is_err());
        assert!(base64_decode("!!!!").is_err());
        Ok(())
    }

    #[test]
    fn snapshot_rejects_unknown_schema_version() {
        let bad = br#"{"schema_version":999,"guest_time_ms":0,"variables":{"scenario":[],"common":[],"random_seed":0},"backlog":{"word_in_row":30,"code_units":[],"current_col":0,"rows":0,"lines":0,"enabled":false,"dirty":false,"entries":[]},"vm":{"next_instance":1,"chapters":[],"processes":[],"locals":[],"running":0,"next_process":0,"pointer_position":null},"scene":null}"#;
        let err = Snapshot::from_json_bytes(bad).unwrap_err().to_string();
        assert!(err.contains("999"), "{err}");
    }
}
