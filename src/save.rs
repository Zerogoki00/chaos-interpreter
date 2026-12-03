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
use crate::font::{allocate_text_surface, FontStyle};
use crate::image::{decode_image, ImageSurface};
use crate::movie::MovieDecoder;
use crate::render::{BlendMode, QuadCornersMode, Rect};
use crate::scene::{
    text::{layout_create_text, layout_text, load_text_surface_size},
    ActionMask, ActiveTextIcon, BezierMove, BezierSegment, BlurState, Camera, ColorRect, Cube,
    DrawEffectState, Ease, FilterOp, Font, FontGlyph, ForegroundMovie, Kind as SceneKind,
    LensEffect, LoadedImage, ManagerIndex, Movie, MovieClock, Node, Object, ObjectId, Scene,
    ShadeLevel, ShakeState, SolidSurface, SplitKind, SplitShard, SplitState, SurfaceFilter, Text,
    TextSource, TextVoice, Texture, TextureSource, ToneKind, Transition, Tween, WaveKind,
    WaveState, Window, CHOICE_STATES,
};
use crate::script::vm::{
    Activation, Chapter, Process, ReadTextMap, Selection, Value, Variables, Vm, Wait, Wake,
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedReadTextEntry {
    pub file: GuestBytes,
    pub file_len: usize,
    pub spans: Vec<(usize, usize)>,
}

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
    #[serde(default)]
    pub streaming_entry_open: bool,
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

/// Safety caps for stacked in-place `SetTone`/`SetShade` ops decoded from untrusted snapshot JSON.
const MAX_FILTER_OPS: usize = 64;
const MAX_FILTER_SHADE_PASSES: u32 = 256;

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
    fn from_filter(f: &SurfaceFilter) -> Self {
        Self {
            tone: f.tone.map(Into::into),
            shade: f.shade.map(Into::into),
            shade_first: f.shade_first,
            ops: f.ops.iter().copied().map(Into::into).collect(),
        }
    }

    fn to_surface_filter(&self) -> Result<SurfaceFilter> {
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

    fn apply_to_loaded(&self, image: &mut LoadedImage) -> Result<()> {
        let filter = self.to_surface_filter()?;
        if filter.is_empty() {
            return Ok(());
        }
        image.filter = filter;
        image.filter.rebuild(&mut image.surface);
        Ok(())
    }

    fn apply_to_texture(&self, tex: &mut Texture) -> Result<()> {
        let filter = self.to_surface_filter()?;
        if filter.is_empty() {
            return Ok(());
        }
        tex.filter = filter;
        tex.filter.rebuild(&mut tex.surface);
        Ok(())
    }

    fn apply_to_movie(&self, movie: &mut Movie) -> Result<()> {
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
                inline_owner: process.inline_owner.map(|id| id.0),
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
            streaming_entry_open: vm.backlog.streaming_entry_open(),
        };

        let scene = vm
            .scene
            .as_ref()
            .map(|scene| capture_scene(scene, vm.host.audio()))
            .transpose()?;

        let read_text = vm
            .read_text
            .to_spans()
            .into_iter()
            .map(|(file, file_len, spans)| SavedReadTextEntry {
                file: GuestBytes(file),
                file_len,
                spans,
            })
            .collect();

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
            read_text,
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
            if let Some(raw_owner) = saved.inline_owner {
                let owner = ObjectId(raw_owner);
                let scene = restored_scene.as_ref().with_context(|| {
                    format!(
                        "snapshot inline worker {proc_idx} references Text {raw_owner} without a scene"
                    )
                })?;
                ensure!(
                    matches!(scene.objects.get(&owner), Some(Object::Text(_))),
                    "snapshot inline worker {proc_idx} owner {raw_owner} does not reference a Text object"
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
                inline_owner: saved.inline_owner.map(ObjectId),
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
        let backlog = Backlog::from_restored(
            self.backlog.word_in_row,
            self.backlog.code_units.clone(),
            self.backlog.current_col,
            self.backlog.rows,
            self.backlog.lines,
            self.backlog.enabled,
            self.backlog.dirty,
            self.backlog
                .entries
                .iter()
                .map(|e| BacklogEntry {
                    text: e.text.0.clone(),
                    voice_path: e.voice_path.as_ref().map(|v| v.0.clone()),
                    voice_class: e.voice_class.as_ref().map(|v| v.0.clone()),
                })
                .collect(),
            self.backlog.streaming_entry_open,
        );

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
        vm.read_text = ReadTextMap::from_spans(
            &self
                .read_text
                .iter()
                .map(|e| (e.file.0.clone(), e.file_len, e.spans.clone()))
                .collect::<Vec<_>>(),
        );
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
                Wake::Movie => SavedWake::Movie,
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
        SavedWake::Movie => Wake::Movie,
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

fn validate_tween3(tween: &SavedTween3, now: u64) -> Result<Tween<3>> {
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

fn capture_bezier(b: &BezierMove) -> SavedBezierMove {
    SavedBezierMove {
        start: b.start,
        end: b.end,
        ease: b.ease.into(),
        segments: b
            .segments
            .iter()
            .map(|s| SavedBezierSegment {
                p0: s.p0,
                c1: s.c1,
                c2: s.c2,
                p3: s.p3,
            })
            .collect(),
    }
}

fn restore_bezier(saved: &SavedBezierMove, now: u64) -> Result<BezierMove> {
    ensure!(
        saved.start <= saved.end && saved.start <= now && !saved.segments.is_empty(),
        "invalid snapshot bezier bounds ({}..={}) at time {now}",
        saved.start,
        saved.end
    );
    Ok(BezierMove {
        start: saved.start,
        end: saved.end,
        ease: validate_ease(saved.ease)?,
        segments: saved
            .segments
            .iter()
            .map(|s| BezierSegment {
                p0: s.p0,
                c1: s.c1,
                c2: s.c2,
                p3: s.p3,
            })
            .collect(),
    })
}

fn capture_shake(s: &ShakeState) -> SavedShake {
    SavedShake {
        start: s.start,
        end: s.end,
        from: s.from,
        to: s.to,
        period: s.period,
        ease: s.ease.into(),
        interval_ms: s.interval_ms,
        last_flip_ms: s.last_flip_ms,
        sign: s.sign,
        offset: s.offset,
    }
}

fn restore_shake(saved: &SavedShake, now: u64) -> Result<ShakeState> {
    ensure!(
        saved.start <= saved.end
            && saved.start <= now
            && saved.last_flip_ms <= now
            && (0..=1000).contains(&saved.period)
            && matches!(saved.sign, -1 | 1),
        "invalid snapshot shake state at time {now}"
    );
    Ok(ShakeState {
        start: saved.start,
        end: saved.end,
        from: saved.from,
        to: saved.to,
        period: saved.period,
        ease: validate_ease(saved.ease)?,
        interval_ms: saved.interval_ms,
        last_flip_ms: saved.last_flip_ms,
        sign: saved.sign,
        offset: saved.offset,
    })
}

fn capture_blur(b: &BlurState) -> SavedBlur {
    SavedBlur {
        samples: b.samples,
        level: b.level,
        delay_ms: b.delay_ms,
        last_move: b.last_move.map(Into::into),
        last_bezier: b.last_bezier.as_ref().map(capture_bezier),
        last_rotate: b.last_rotate.map(Into::into),
        last_zoom: b.last_zoom.map(Into::into),
    }
}

fn restore_blur(saved: &SavedBlur, now: u64) -> Result<BlurState> {
    ensure!(
        (1..=3).contains(&saved.samples) && (1..=1000).contains(&saved.level),
        "invalid snapshot blur parameters (samples={}, level={})",
        saved.samples,
        saved.level
    );
    Ok(BlurState {
        samples: saved.samples,
        level: saved.level,
        delay_ms: saved.delay_ms,
        last_move: saved
            .last_move
            .as_ref()
            .map(|t| validate_tween3(t, now))
            .transpose()?,
        last_bezier: saved
            .last_bezier
            .as_ref()
            .map(|b| restore_bezier(b, now))
            .transpose()?,
        last_rotate: saved
            .last_rotate
            .as_ref()
            .map(|t| validate_tween3(t, now))
            .transpose()?,
        last_zoom: saved
            .last_zoom
            .as_ref()
            .map(|t| validate_tween2(t, now))
            .transpose()?,
    })
}

fn capture_draw_effect(e: &DrawEffectState) -> SavedDrawEffect {
    match e {
        DrawEffectState::Wave(w) => SavedDrawEffect::Wave {
            wave_kind: match w.kind {
                WaveKind::LowWave => SavedWaveKind::LowWave,
                WaveKind::MiddleWave => SavedWaveKind::MiddleWave,
                WaveKind::HighWave => SavedWaveKind::HighWave,
                WaveKind::SuperWave => SavedWaveKind::SuperWave,
            },
            tween: w.tween.into(),
            from: w.from,
            to: w.to,
            current_amp: w.current_amp,
            phase_offset: w.phase_offset,
            last_step_ms: w.last_step_ms,
        },
        DrawEffectState::Split(s) => SavedDrawEffect::Split {
            split_kind: match s.kind {
                SplitKind::SoftSplit => SavedSplitKind::SoftSplit,
                SplitKind::Split => SavedSplitKind::Split,
                SplitKind::HardSplit => SavedSplitKind::HardSplit,
            },
            tween: s.tween.into(),
            from: s.from,
            to: s.to,
            start_y: s.start_y,
            last_step_ms: s.last_step_ms,
            settled: s.settled,
            shards: s
                .shards
                .iter()
                .map(|sh| SavedSplitShard {
                    local_xy: sh.local_xy,
                    uv: sh.uv,
                    offset: sh.offset,
                    rot_deg: sh.rot_deg,
                    speed: sh.speed,
                    alt_sign: sh.alt_sign,
                })
                .collect(),
        },
    }
}

fn restore_draw_effect(saved: &SavedDrawEffect, now: u64) -> Result<DrawEffectState> {
    match saved {
        SavedDrawEffect::Wave {
            wave_kind,
            tween,
            from,
            to,
            current_amp,
            phase_offset,
            last_step_ms,
        } => {
            ensure!(
                (0..=1000).contains(from) && (0..=1000).contains(to) && *last_step_ms <= now,
                "invalid snapshot wave effect parameters"
            );
            Ok(DrawEffectState::Wave(WaveState {
                kind: match wave_kind {
                    SavedWaveKind::LowWave => WaveKind::LowWave,
                    SavedWaveKind::MiddleWave => WaveKind::MiddleWave,
                    SavedWaveKind::HighWave => WaveKind::HighWave,
                    SavedWaveKind::SuperWave => WaveKind::SuperWave,
                },
                tween: validate_tween1(tween, now)?,
                from: *from,
                to: *to,
                current_amp: *current_amp,
                phase_offset: *phase_offset,
                last_step_ms: *last_step_ms,
            }))
        }
        SavedDrawEffect::Split {
            split_kind,
            tween,
            from,
            to,
            start_y,
            last_step_ms,
            settled,
            shards,
        } => {
            ensure!(
                (0..=1000).contains(from)
                    && (0..=1000).contains(to)
                    && *last_step_ms <= now
                    && shards.len() <= 300,
                "invalid snapshot split effect parameters"
            );
            Ok(DrawEffectState::Split(SplitState {
                kind: match split_kind {
                    SavedSplitKind::SoftSplit => SplitKind::SoftSplit,
                    SavedSplitKind::Split => SplitKind::Split,
                    SavedSplitKind::HardSplit => SplitKind::HardSplit,
                },
                tween: validate_tween1(tween, now)?,
                from: *from,
                to: *to,
                start_y: *start_y,
                last_step_ms: *last_step_ms,
                settled: *settled,
                shards: shards
                    .iter()
                    .map(|sh| SplitShard {
                        local_xy: sh.local_xy,
                        uv: sh.uv,
                        offset: sh.offset,
                        rot_deg: sh.rot_deg,
                        speed: sh.speed,
                        alt_sign: sh.alt_sign,
                    })
                    .collect(),
            }))
        }
    }
}

fn capture_node(node: &Node) -> SavedNode {
    let (movement, movement_z) = match node.movement {
        Some(m) => (
            Some(SavedTween2 {
                start: m.start,
                end: m.end,
                from: [m.from[0], m.from[1]],
                to: [m.to[0], m.to[1]],
                ease: m.ease.into(),
            }),
            (m.from[2] != 0 || m.to[2] != 0).then_some((m.from[2], m.to[2])),
        ),
        None => (None, None),
    };
    SavedNode {
        id: node.id.0,
        manager: node.manager,
        parent: node.parent.map(|id| id.0),
        children: node.children.iter().map(|id| id.0).collect(),
        name: GuestBytes(node.name.clone()),
        alias: node.alias.clone().map(GuestBytes),
        locked: node.locked,
        disused: node.disused,
        hideable: node.hideable,
        priority: node.priority,
        x: node.x,
        y: node.y,
        z: node.z,
        camera_z_offset: node.camera_z_offset,
        inherit_position: Some(node.inherit_position),
        parent_origin: node.parent_origin,
        opacity: node.opacity,
        pivot: node.pivot,
        corners_mode: Some(node.corners_mode.into()),
        smoothing: node.smoothing,
        rotation: node.rotation,
        rot_int: node.rot_int,
        zoom: node.zoom,
        mode: node.mode.into(),
        erased: node.erased,
        fade: node.fade.map(Into::into),
        movement,
        movement_z,
        scaling: node.scaling.map(Into::into),
        rotation_tween: node.rotation_tween.map(Into::into),
        bezier: node.bezier.as_ref().map(capture_bezier),
        shake: node.shake.as_ref().map(capture_shake),
        chip: node.chip.map(|c| SavedRect {
            x: c.x,
            y: c.y,
            width: c.width,
            height: c.height,
        }),
        blur: node.blur.as_ref().map(capture_blur),
        draw_effect: node.draw_effect.as_ref().map(capture_draw_effect),
    }
}

fn restore_node(
    saved: &SavedNode,
    kind: SceneKind,
    default_inherit_position: bool,
    now: u64,
) -> Result<Node> {
    for &angle in &saved.rotation {
        ensure!(angle.is_finite(), "snapshot node rotation is not finite");
    }
    let movement = saved
        .movement
        .as_ref()
        .map(|t| {
            let m2 = validate_tween2(t, now)?;
            let (fz, tz) = saved.movement_z.unwrap_or((0, 0));
            Ok::<_, anyhow::Error>(Tween {
                start: m2.start,
                end: m2.end,
                from: [m2.from[0], m2.from[1], fz],
                to: [m2.to[0], m2.to[1], tz],
                ease: m2.ease,
            })
        })
        .transpose()?;
    let chip = saved
        .chip
        .map(|c| {
            ensure!(
                c.x >= 0 && c.y >= 0 && c.width > 0 && c.height > 0,
                "invalid snapshot chip rect"
            );
            Ok::<_, anyhow::Error>(Rect {
                x: c.x,
                y: c.y,
                width: c.width,
                height: c.height,
            })
        })
        .transpose()?;
    let corners_mode = match saved.corners_mode {
        Some(m) => m.into(),
        None if chip.is_some() => QuadCornersMode::Chip,
        None if saved.pivot.is_some() => QuadCornersMode::Vertex,
        None => QuadCornersMode::Default,
    };
    Ok(Node {
        id: ObjectId(saved.id),
        manager: saved.manager,
        parent: saved.parent.map(ObjectId),
        children: saved.children.iter().copied().map(ObjectId).collect(),
        name: saved.name.0.clone(),
        alias: saved.alias.as_ref().map(|a| a.0.clone()),
        locked: saved.locked,
        disused: saved.disused,
        hideable: saved.hideable,
        priority: saved.priority,
        x: saved.x,
        y: saved.y,
        z: saved.z,
        camera_z_offset: saved.camera_z_offset,
        inherit_position: saved.inherit_position.unwrap_or(default_inherit_position),
        parent_origin: saved.parent_origin,
        opacity: saved.opacity,
        pivot: saved.pivot,
        corners_mode,
        smoothing: saved.smoothing,
        rotation: saved.rotation,
        rot_int: saved.rot_int,
        kind,
        zoom: saved.zoom,
        mode: saved.mode.into(),
        erased: saved.erased,
        fade: saved
            .fade
            .as_ref()
            .map(|t| validate_tween1(t, now))
            .transpose()?,
        movement,
        scaling: saved
            .scaling
            .as_ref()
            .map(|t| validate_tween2(t, now))
            .transpose()?,
        rotation_tween: saved
            .rotation_tween
            .as_ref()
            .map(|t| validate_tween3(t, now))
            .transpose()?,
        bezier: saved
            .bezier
            .as_ref()
            .map(|b| restore_bezier(b, now))
            .transpose()?,
        shake: saved
            .shake
            .as_ref()
            .map(|s| restore_shake(s, now))
            .transpose()?,
        chip,
        blur: saved
            .blur
            .as_ref()
            .map(|b| restore_blur(b, now))
            .transpose()?,
        draw_effect: saved
            .draw_effect
            .as_ref()
            .map(|e| restore_draw_effect(e, now))
            .transpose()?,
        span_cache: Vec::new(),
        trail_span_cache: Vec::new(),
    })
}

fn encode_inline_surface(surface: &ImageSurface) -> Result<String> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    let row_bytes = (surface.width.max(0) as usize) * 4;
    if surface.stride == row_bytes {
        encoder
            .write_all(&surface.pixels)
            .context("compressing inline snapshot image")?;
    } else {
        // Pack rows tightly when `surface.stride` includes native 4-pixel alignment padding
        // (e.g. odd-width `ImageSurface::crop` surfaces), matching `decode_inline_surface`.
        for y in 0..surface.height.max(0) as usize {
            let start = y * surface.stride;
            encoder
                .write_all(&surface.pixels[start..start + row_bytes])
                .context("compressing inline snapshot image row")?;
        }
    }
    let compressed = encoder
        .finish()
        .context("finalizing inline snapshot image")?;
    Ok(base64_encode(&compressed))
}

fn decode_inline_surface(
    width: i32,
    height: i32,
    has_alpha: bool,
    pixels_zlib_b64: &str,
) -> Result<ImageSurface> {
    ensure!(
        width > 0 && height > 0 && width <= MAX_INLINE_IMAGE_DIM && height <= MAX_INLINE_IMAGE_DIM,
        "invalid inline image dimensions ({width}x{height})"
    );
    let byte_len = u64::from(width as u32)
        .saturating_mul(u64::from(height as u32))
        .saturating_mul(4);
    ensure!(
        byte_len <= MAX_INLINE_IMAGE_BYTES,
        "inline image size ({width}x{height}) exceeds safety limit"
    );
    let mut surface = ImageSurface::allocate(width, height, i64::from(width), has_alpha)?;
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
    Ok(surface)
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
        (TextureSource::Color(argb), _) => Ok(SavedImageSource::Color {
            width: surface.width,
            height: surface.height,
            argb: *argb,
        }),
        (
            TextureSource::Clip {
                origin,
                origin_path: Some(path),
                src_x,
                src_y,
                width,
                height,
            },
            _,
        ) if matches!(origin.as_ref(), TextureSource::Asset(_)) => Ok(SavedImageSource::Clip {
            origin: Box::new(SavedImageSource::Asset {
                path: GuestBytes(path.clone()),
            }),
            src_x: *src_x,
            src_y: *src_y,
            width: *width,
            height: *height,
        }),
        (TextureSource::Video, _) => Ok(SavedImageSource::Video {
            width: surface.width,
            height: surface.height,
            has_alpha: surface.has_alpha,
            pixels_zlib_b64: encode_inline_surface(surface)?,
        }),
        _ => Ok(SavedImageSource::Screen {
            width: surface.width,
            height: surface.height,
            has_alpha: surface.has_alpha,
            pixels_zlib_b64: encode_inline_surface(surface)?,
        }),
    }
}

const MAX_CLIP_SOURCE_DEPTH: usize = 32;

fn restore_image_source(saved: &SavedImageSource, vfs: &crate::vfs::Vfs) -> Result<LoadedImage> {
    restore_image_source_inner(saved, vfs, 0)
}

fn restore_image_source_inner(
    saved: &SavedImageSource,
    vfs: &crate::vfs::Vfs,
    depth: usize,
) -> Result<LoadedImage> {
    ensure!(
        depth <= MAX_CLIP_SOURCE_DEPTH,
        "snapshot nested clip source depth exceeds limit ({MAX_CLIP_SOURCE_DEPTH})"
    );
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
                filter: SurfaceFilter::default(),
            })
        }
        SavedImageSource::Screen {
            width,
            height,
            has_alpha,
            pixels_zlib_b64,
        } => {
            let surface = decode_inline_surface(*width, *height, *has_alpha, pixels_zlib_b64)?;
            Ok(LoadedImage {
                source: TextureSource::Screen,
                source_path: None,
                surface: Rc::new(surface),
                filter: SurfaceFilter::default(),
            })
        }
        SavedImageSource::Video {
            width,
            height,
            has_alpha,
            pixels_zlib_b64,
        } => {
            let surface = decode_inline_surface(*width, *height, *has_alpha, pixels_zlib_b64)?;
            Ok(LoadedImage {
                source: TextureSource::Video,
                source_path: None,
                surface: Rc::new(surface),
                filter: SurfaceFilter::default(),
            })
        }
        SavedImageSource::Color {
            width,
            height,
            argb,
        } => {
            ensure!(
                *width > 0
                    && *height > 0
                    && *width <= MAX_INLINE_IMAGE_DIM
                    && *height <= MAX_INLINE_IMAGE_DIM,
                "invalid saved LoadColor dimensions ({width}x{height})"
            );
            let surface = ImageSurface::solid(*width, *height, *argb)?;
            Ok(LoadedImage {
                source: TextureSource::Color(*argb),
                source_path: None,
                surface: Rc::new(surface),
                filter: SurfaceFilter::default(),
            })
        }
        SavedImageSource::Clip {
            origin,
            src_x,
            src_y,
            width,
            height,
        } => {
            let base = restore_image_source_inner(origin, vfs, depth + 1)?;
            let cropped = base
                .surface
                .crop(*src_x, *src_y, *width, *height)?
                .with_context(|| {
                    format!(
                        "snapshot clip rect ({src_x}, {src_y}, {width}, {height}) out of bounds"
                    )
                })?;
            Ok(LoadedImage {
                source: TextureSource::Clip {
                    origin: Box::new(base.source),
                    origin_path: base.source_path,
                    src_x: *src_x,
                    src_y: *src_y,
                    width: *width,
                    height: *height,
                },
                source_path: None,
                surface: Rc::new(cropped),
                filter: SurfaceFilter::default(),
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
                original_argb: r.original_argb,
                tone: r.tone.map(Into::into),
            },
            Object::Texture(t) => SavedObjectPayload::Texture {
                source: capture_image_source(
                    &t.source,
                    t.source_path.as_deref(),
                    t.filter.original.as_deref().unwrap_or(&t.surface),
                )?,
                filter: SavedSurfaceFilter::from_filter(&t.filter),
            },
            Object::Movie(m) => SavedObjectPayload::Movie {
                path: GuestBytes(m.guest_path.clone()),
                looping: m.looping,
                packed_alpha: m.packed_alpha,
                clock: m.clock.into(),
                last_copy: m.last_copy,
                seek_offset_ms: m.seek_offset_ms,
                finished: m.is_finished(),
                filter: SavedSurfaceFilter::from_filter(&m.filter),
            },
            Object::Sound(s) => {
                let (playing, raw_pos) = audio.playback_state(s.sound_id());
                let finished_on_backend = s.playback == Playback::Playing
                    && (s.backend_playing || audio.tracks_playback())
                    && !playing;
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
            Object::Text(t) => {
                let (voice_playing, voice_position_ms) = if t.voice_audio_active {
                    audio.playback_state(t.sound_id())
                } else {
                    (false, 0)
                };
                let source = match &t.source {
                    TextSource::LoadText {
                        frame_name,
                        box_name,
                        text_id,
                        source_file,
                        raw_bytes,
                        value_expansions,
                        file_base_offset,
                        box_w,
                        box_h,
                        x_spacing,
                        y_spacing,
                        initial_style,
                    } => SavedTextSource::LoadText {
                        frame_name: GuestBytes(frame_name.clone()),
                        box_name: GuestBytes(box_name.clone()),
                        text_id: GuestBytes(text_id.clone()),
                        source_file: GuestBytes(source_file.clone()),
                        raw_bytes: GuestBytes(raw_bytes.clone()),
                        value_expansions: value_expansions
                            .iter()
                            .map(|(off, v)| (*off, GuestBytes(v.clone())))
                            .collect(),
                        file_base_offset: *file_base_offset,
                        box_w: *box_w,
                        box_h: *box_h,
                        x_spacing: *x_spacing,
                        y_spacing: *y_spacing,
                        initial_style: SavedFontStyle::from(initial_style),
                    },
                    TextSource::CreateText {
                        raw_bytes,
                        value_expansions,
                        box_w,
                        box_h,
                        auto_w,
                        auto_h,
                        initial_style,
                    } => SavedTextSource::CreateText {
                        raw_bytes: GuestBytes(raw_bytes.clone()),
                        value_expansions: value_expansions
                            .iter()
                            .map(|(off, v)| (*off, GuestBytes(v.clone())))
                            .collect(),
                        box_w: *box_w,
                        box_h: *box_h,
                        auto_w: *auto_w,
                        auto_h: *auto_h,
                        initial_style: SavedFontStyle::from(initial_style),
                    },
                };
                SavedObjectPayload::Text {
                    source: Box::new(source),
                    slot_index: t.slot_index,
                    waiting_state: t.waiting_state,
                    active_inline: t.active_inline,
                    pending_wait_ms: t.pending_wait_ms,
                    interval_override_ms: t.interval_override_ms,
                    last_tick_ms: t.last_tick_ms,
                    revealed_chars: t.revealed_chars,
                    prompt_revealed_chars: Some(t.prompt_revealed_chars),
                    auto_timer_armed: t.auto_timer_armed,
                    log_enabled: t.log_enabled,
                    icon_enabled: t.icon_enabled,
                    push_text: t.push_text,
                    finished: t.finished,
                    active_voice: t.active_voice.as_ref().map(|v| SavedTextVoice {
                        name: GuestBytes(v.name.clone()),
                        class: GuestBytes(v.class.clone()),
                        src: GuestBytes(v.src.clone()),
                        should_play: v.should_play,
                    }),
                    voice_playing,
                    voice_position_ms,
                    slot_read_checked: t.slot_read_checked,
                    slot_header_applied: t.slot_header_applied,
                    filter: SavedSurfaceFilter {
                        tone: t.tone.map(Into::into),
                        shade: t.shade.map(Into::into),
                        shade_first: t.shade_first,
                        ops: t.filter_ops.iter().copied().map(Into::into).collect(),
                    },
                    filter_op_slots: if t.filter_op_slots.iter().any(|&s| s != t.slot_index) {
                        t.filter_op_slots.clone()
                    } else {
                        Vec::new()
                    },
                }
            }
            Object::Image { image, .. } => SavedObjectPayload::Image {
                source: capture_image_source(
                    &image.source,
                    image.source_path.as_deref(),
                    image.filter.original.as_deref().unwrap_or(&image.surface),
                )?,
                filter: SavedSurfaceFilter::from_filter(&image.filter),
            },
            Object::Mask {
                image,
                inherit_position,
                ..
            } => SavedObjectPayload::Mask {
                source: capture_image_source(
                    &image.source,
                    image.source_path.as_deref(),
                    image.filter.original.as_deref().unwrap_or(&image.surface),
                )?,
                inherit_position: *inherit_position,
                filter: SavedSurfaceFilter::from_filter(&image.filter),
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
            Object::Cube(cube) => {
                let mut faces = Vec::with_capacity(6);
                for face in &cube.faces {
                    faces.push(SavedCubeFace {
                        source: capture_image_source(
                            &face.source,
                            face.source_path.as_deref(),
                            face.filter.original.as_deref().unwrap_or(&face.surface),
                        )?,
                        filter: SavedSurfaceFilter::from_filter(&face.filter),
                    });
                }
                SavedObjectPayload::Cube {
                    faces,
                    fov_deg: cube.fov_deg,
                    scale: cube.scale,
                }
            }
            Object::Camera(cam) => SavedObjectPayload::Camera {
                orig_z: Some(cam.orig_z),
            },
            Object::Effect(lens) => SavedObjectPayload::Effect {
                width: lens.width,
                height: lens.height,
                curvature: lens.curvature,
                distance: lens.distance,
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
        active_font: Some(SavedFontStyle::from(&scene.active_font)),
        text_icon: scene.text_icon.map(|ic| SavedTextIcon {
            owner: ic.owner.0,
            kind: ic.kind,
            x: ic.x,
            y: ic.y,
            started_at: ic.started_at,
        }),
        foreground_movie: scene
            .foreground_movie
            .as_ref()
            .map(|fg| SavedForegroundMovie {
                path: GuestBytes(fg.guest_path.clone()),
                allow_interrupt: fg.allow_interrupt,
                saved_skip: fg.saved_skip,
                started_at: fg.started_at(),
                last_copy: fg.last_copy(),
                finished: fg.is_finished(),
            }),
        video_capture: scene
            .video_capture
            .as_ref()
            .map(|v| capture_image_source(&TextureSource::Video, None, v))
            .transpose()?,
    })
}

fn restore_scene(saved: &SavedScene, vfs: Arc<crate::vfs::Vfs>) -> Result<Scene> {
    let mut scene = Scene::new(Arc::clone(&vfs));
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
                original_argb,
                tone,
            } => {
                ensure!(*width > 0 && *height > 0, "invalid saved rectangle size");
                Object::Rectangle(ColorRect {
                    node: restore_node(&entry.node, SceneKind::Rectangle, true, saved.now)?,
                    surface: SolidSurface {
                        width: *width,
                        height: *height,
                        argb: *argb,
                    },
                    original_argb: *original_argb,
                    tone: tone.map(Into::into),
                })
            }
            SavedObjectPayload::Texture { source, filter } => {
                let image = restore_image_source(source, &vfs)?;
                let mut tex = Texture {
                    node: restore_node(&entry.node, SceneKind::Texture, true, saved.now)?,
                    source: image.source,
                    source_path: image.source_path,
                    surface: image.surface,
                    filter: SurfaceFilter::default(),
                };
                filter.apply_to_texture(&mut tex)?;
                Object::Texture(tex)
            }
            SavedObjectPayload::Movie {
                path,
                looping,
                packed_alpha,
                clock,
                last_copy,
                seek_offset_ms,
                finished,
                filter,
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
                let mut movie = Movie::from_restored(
                    restore_node(&entry.node, SceneKind::Movie, true, saved.now)?,
                    path.0.clone(),
                    *packed_alpha,
                    decoder,
                    *looping,
                    (*clock).into(),
                    *last_copy,
                    *seek_offset_ms,
                    *finished,
                    saved.now,
                )?;
                filter.apply_to_movie(&mut movie)?;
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
                    node: restore_node(&entry.node, SceneKind::Sound, true, saved.now)?,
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
                    node: restore_node(&entry.node, SceneKind::Font, true, saved.now)?,
                    face: face.0.clone(),
                    size: *size,
                    fill_rgb: *fill_rgb,
                    outline_rgb: *outline_rgb,
                    weight: *weight,
                    direction: *direction,
                    glyphs: restored_glyphs,
                })
            }
            SavedObjectPayload::Text {
                source,
                slot_index,
                waiting_state,
                active_inline,
                pending_wait_ms,
                interval_override_ms,
                last_tick_ms,
                revealed_chars,
                prompt_revealed_chars,
                auto_timer_armed,
                log_enabled,
                icon_enabled,
                push_text,
                finished,
                active_voice,
                voice_playing,
                voice_position_ms,
                slot_read_checked,
                slot_header_applied,
                filter,
                filter_op_slots,
            } => {
                let (restored_source, layout, surf_w, surf_h) = match source.as_ref() {
                    SavedTextSource::LoadText {
                        frame_name,
                        box_name,
                        text_id,
                        source_file,
                        raw_bytes,
                        value_expansions,
                        file_base_offset,
                        box_w,
                        box_h,
                        x_spacing,
                        y_spacing,
                        initial_style,
                    } => {
                        let style = FontStyle::from(initial_style);
                        let exps: Vec<(usize, Vec<u8>)> = value_expansions
                            .iter()
                            .map(|(off, v)| (*off, v.0.clone()))
                            .collect();
                        let layout = layout_text(
                            &raw_bytes.0,
                            &exps,
                            *file_base_offset,
                            *box_w,
                            *box_h,
                            *x_spacing,
                            *y_spacing,
                            &style,
                            true,
                            &scene.config,
                            &mut scene.font_engine,
                        );
                        let (sw, sh) = load_text_surface_size(&layout, *box_w, *box_h);
                        (
                            TextSource::LoadText {
                                frame_name: frame_name.0.clone(),
                                box_name: box_name.0.clone(),
                                text_id: text_id.0.clone(),
                                source_file: source_file.0.clone(),
                                raw_bytes: raw_bytes.0.clone(),
                                value_expansions: exps,
                                file_base_offset: *file_base_offset,
                                box_w: *box_w,
                                box_h: *box_h,
                                x_spacing: *x_spacing,
                                y_spacing: *y_spacing,
                                initial_style: style,
                            },
                            layout,
                            sw,
                            sh,
                        )
                    }
                    SavedTextSource::CreateText {
                        raw_bytes,
                        value_expansions,
                        box_w,
                        box_h,
                        auto_w,
                        auto_h,
                        initial_style,
                    } => {
                        let style = FontStyle::from(initial_style);
                        let exps: Vec<(usize, Vec<u8>)> = value_expansions
                            .iter()
                            .map(|(off, v)| (*off, v.0.clone()))
                            .collect();
                        let (layout, sw, sh) = layout_create_text(
                            &raw_bytes.0,
                            &exps,
                            *box_w,
                            *box_h,
                            *auto_w,
                            *auto_h,
                            &style,
                            &scene.config,
                            &mut scene.font_engine,
                        );
                        (
                            TextSource::CreateText {
                                raw_bytes: raw_bytes.0.clone(),
                                value_expansions: exps,
                                box_w: sw,
                                box_h: sh,
                                auto_w: *auto_w,
                                auto_h: *auto_h,
                                initial_style: style,
                            },
                            layout,
                            sw,
                            sh,
                        )
                    }
                };
                let restored_filter = filter.to_surface_filter()?;
                let clamped_slot = (*slot_index)
                    .min(crate::scene::text::MAX_TEXT_SLOTS)
                    .min(layout.slots.len());
                let restored_filter_op_slots = if filter_op_slots.is_empty() {
                    vec![clamped_slot; restored_filter.ops.len()]
                } else {
                    ensure!(
                        filter_op_slots.len() == restored_filter.ops.len(),
                        "snapshot text filter_op_slots length ({}) does not match filter ops ({})",
                        filter_op_slots.len(),
                        restored_filter.ops.len()
                    );
                    ensure!(
                        filter_op_slots.windows(2).all(|w| w[0] <= w[1])
                            && filter_op_slots.iter().all(|&s| s <= clamped_slot),
                        "snapshot text filter_op_slots must be non-decreasing and within slot_index ({clamped_slot})"
                    );
                    filter_op_slots.clone()
                };
                let surface = allocate_text_surface(surf_w, surf_h)?;
                let mut text = Text {
                    node: restore_node(&entry.node, SceneKind::Text, true, saved.now)?,
                    source: restored_source,
                    source_slot: None,
                    surface,
                    slots: layout.slots,
                    slot_index: clamped_slot,
                    glyph_count: layout.glyph_count,
                    waiting_state: *waiting_state,
                    active_inline: *active_inline,
                    pending_wait_ms: *pending_wait_ms,
                    interval_override_ms: *interval_override_ms,
                    reveal_accum_ms: 0.0,
                    last_tick_ms: (*last_tick_ms).min(saved.now),
                    revealed_chars: *revealed_chars,
                    prompt_revealed_chars: prompt_revealed_chars.unwrap_or(*revealed_chars),
                    auto_timer_armed: *auto_timer_armed,
                    last_glyph_pos: (0, 0),
                    log_enabled: *log_enabled,
                    icon_enabled: *icon_enabled,
                    push_text: *push_text,
                    flush_requested: false,
                    advance_requested: false,
                    finished: *finished,
                    active_voice: active_voice.as_ref().map(|v| TextVoice {
                        name: v.name.0.clone(),
                        class: v.class.0.clone(),
                        src: v.src.0.clone(),
                        should_play: v.should_play,
                    }),
                    voice_audio_active: false,
                    restored_voice_pos_ms: *voice_position_ms,
                    restored_voice_playing: *voice_playing,
                    slot_read_checked: *slot_read_checked,
                    slot_header_applied: *slot_header_applied,
                    original_surface: None,
                    tone: restored_filter.tone,
                    shade: restored_filter.shade,
                    shade_first: restored_filter.shade_first,
                    filter_ops: restored_filter.ops,
                    filter_op_slots: restored_filter_op_slots,
                };
                text.rebuild_surface_up_to_slot();
                Object::Text(Box::new(text))
            }
            SavedObjectPayload::Image { source, filter } => {
                let mut image = restore_image_source(source, &vfs)?;
                filter.apply_to_loaded(&mut image)?;
                Object::Image {
                    node: restore_node(&entry.node, SceneKind::Image, true, saved.now)?,
                    image,
                }
            }
            SavedObjectPayload::Mask {
                source,
                inherit_position,
                filter,
            } => {
                let mut image = restore_image_source(source, &vfs)?;
                filter.apply_to_loaded(&mut image)?;
                Object::Mask {
                    node: restore_node(&entry.node, SceneKind::Mask, *inherit_position, saved.now)?,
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
                    node: restore_node(&entry.node, SceneKind::Choice, false, saved.now)?,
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
                    node: restore_node(
                        &entry.node,
                        SceneKind::Window,
                        *inherit_transform,
                        saved.now,
                    )?,
                    width: *width,
                    height: *height,
                    inherit_transform: *inherit_transform,
                })
            }
            SavedObjectPayload::Group => Object::Group(restore_node(
                &entry.node,
                SceneKind::Group,
                false,
                saved.now,
            )?),
            SavedObjectPayload::Process { function, active } => Object::Process {
                node: restore_node(&entry.node, SceneKind::Process, true, saved.now)?,
                function: function.0.clone(),
                active: *active,
            },
            SavedObjectPayload::Cube {
                faces,
                fov_deg,
                scale,
            } => {
                ensure!(
                    faces.len() == 6,
                    "snapshot cube must have 6 faces, got {}",
                    faces.len()
                );
                let mut restored_faces = Vec::with_capacity(6);
                for f in faces {
                    let mut img = restore_image_source(&f.source, &vfs)?;
                    ensure!(
                        img.surface.width > 0 && img.surface.width == img.surface.height,
                        "snapshot cube face must be square"
                    );
                    if let Some(first) = restored_faces.first() {
                        let first: &LoadedImage = first;
                        ensure!(
                            img.surface.width == first.surface.width,
                            "snapshot cube faces must share dimensions"
                        );
                    }
                    f.filter.apply_to_loaded(&mut img)?;
                    restored_faces.push(img);
                }
                let arr: [LoadedImage; 6] = restored_faces.try_into().ok().expect("6 cube faces");
                let mut cube = Cube::new(
                    restore_node(&entry.node, SceneKind::Cube, true, saved.now)?,
                    arr,
                );
                cube.fov_deg = *fov_deg;
                cube.scale = *scale;
                Object::Cube(Box::new(cube))
            }
            SavedObjectPayload::Camera { orig_z } => {
                let node = restore_node(&entry.node, SceneKind::Camera, false, saved.now)?;
                let orig_z = orig_z.unwrap_or(node.z);
                Object::Camera(Camera::with_orig_z(node, orig_z))
            }
            SavedObjectPayload::Effect {
                width,
                height,
                curvature,
                distance,
            } => {
                ensure!(
                    *width > 0
                        && *width == *height
                        && *width <= MAX_INLINE_IMAGE_DIM as u32
                        && curvature.is_finite()
                        && distance.is_finite(),
                    "invalid snapshot lens effect parameters"
                );
                Object::Effect(Box::new(LensEffect::new(
                    restore_node(&entry.node, SceneKind::Effect, true, saved.now)?,
                    *width,
                    *curvature,
                    *distance,
                )))
            }
        };

        if let Some(chip) = object.node().chip {
            let dims = match &object {
                Object::Texture(t) => Some((t.surface.width, t.surface.height)),
                Object::Movie(m) => Some((m.surface().width, m.surface().height)),
                Object::Text(t) => Some((t.surface.width, t.surface.height)),
                Object::Rectangle(r) => Some((r.surface.width, r.surface.height)),
                _ => None,
            };
            if let Some((sw, sh)) = dims {
                ensure!(
                    i64::from(chip.x) + i64::from(chip.width) <= i64::from(sw)
                        && i64::from(chip.y) + i64::from(chip.height) <= i64::from(sh),
                    "snapshot chip rect ({}, {}, {}, {}) exceeds surface bounds ({sw}x{sh})",
                    chip.x,
                    chip.y,
                    chip.width,
                    chip.height
                );
            }
        }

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

    scene.objects = objects;
    scene.managers = managers;
    scene.last_order = max_order;
    scene.last_glyph_handle = max_glyph;
    scene.now = saved.now;
    scene.focus = focus;
    scene.links = links;
    scene.transitions = transitions;
    if let Some(font) = &saved.active_font {
        scene.active_font = FontStyle::from(font);
    }
    if let Some(ic) = saved.text_icon {
        let owner = ObjectId(ic.owner);
        if matches!(scene.objects.get(&owner), Some(Object::Text(_))) {
            scene.text_icon = Some(ActiveTextIcon {
                owner,
                kind: ic.kind,
                x: ic.x,
                y: ic.y,
                started_at: ic.started_at,
            });
        }
    }
    if let Some(fg) = &saved.foreground_movie {
        ensure!(
            fg.started_at <= saved.now && fg.last_copy <= saved.now,
            "snapshot foreground movie timestamps exceed scene time {}",
            saved.now
        );
        let file = vfs.find_loose(&fg.path.0)?.with_context(|| {
            format!(
                "missing foreground movie asset {:?}",
                display_bytes(&fg.path.0)
            )
        })?;
        scene.foreground_movie = Some(ForegroundMovie::from_restored(
            &file,
            fg.path.0.clone(),
            fg.allow_interrupt,
            fg.saved_skip,
            fg.started_at,
            fg.last_copy,
            fg.finished,
            saved.now,
        )?);
    }
    if let Some(video) = &saved.video_capture {
        let loaded = restore_image_source(video, &vfs)?;
        scene.video_capture = Some(loaded.surface);
    }
    scene.refresh_spans();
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
