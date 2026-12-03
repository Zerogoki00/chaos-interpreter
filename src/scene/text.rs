//! Dialogue & text layout/reveal engine (`SetFont`, `LoadText`, `CreateText`, `WaitText`).
//!
//! Mirrors native `0x40F5B0`, `0x409830`, `0x40B9C0`, `0x46A9D0`, `0x46B070`, `0x46CAB0`,
//! `0x46CF10`, `0x46D880`, `0x46BEB0`, `0x46F440`, `0x46F540`, `0x46F720`, `0x43BB40`,
//! `0x43BCA0`, and `0x443CC0`.

use super::color::read_color;
use super::effects::{
    apply_filter_op, apply_filter_sequence, apply_shade_pixels, apply_tone_pixels, FilterOp,
    ShadeLevel, ToneKind,
};
use super::{
    decimal, integer_token, sprite_position, Kind, Node, Object, ObjectId, Scene, SceneScope,
};
use crate::config::{contains_cp932_subslice, SystemConfig};
use crate::font::{allocate_text_surface, blit_glyph, FontEngine, FontStyle, RasterizedGlyph};
use crate::image::ImageSurface;
use crate::script::source::{closing_brace, comment};
use crate::sound::{find_asset, AudioBackend, Category, Playback, SoundId, SoundSource};
use crate::vfs::guest_char_width;
use anyhow::Result;
use std::ops::Deref;
use std::rc::Rc;

/// Native maximum slots per text object (`0x46B070`).
pub const MAX_TEXT_SLOTS: usize = 2048;

/// Sentinel coordinate indicating the text wait icon tracks the trailing glyph (`0x43BCA0`).
pub const ICON_FOLLOW_GLYPH: i32 = -32768;

/// Voice directive parsed from `<voice name=... class=... src=... mode=...>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextVoice {
    pub name: Vec<u8>,
    pub class: Vec<u8>,
    /// Full VFS asset path including `[ボイス] path` prefix.
    pub src: Vec<u8>,
    pub should_play: bool,
}

/// Placed ruby glyph revealed alongside a base slot (`0x46F540`).
#[derive(Clone, Debug)]
pub struct RubyGlyph {
    pub code: u16,
    pub style: FontStyle,
    pub x: i32,
    pub y: i32,
    pub glyph: Rc<RasterizedGlyph>,
}

/// One sequential slot in a `Text` object's reveal timeline.
#[derive(Clone, Debug, Default)]
pub struct TextSlot {
    pub code: Option<u16>,
    pub style: Option<FontStyle>,
    pub x: i32,
    pub y: i32,
    pub glyph: Option<Rc<RasterizedGlyph>>,
    pub ruby: Vec<RubyGlyph>,
    pub wait_ms: i32,
    pub interval_override: Option<i32>,
    /// `0` = none, `1` = line wait (`<k>`), `2` = page wait (blank line).
    pub input_wait_kind: u8,
    pub page_clear: bool,
    pub backlog_newline: bool,
    pub voice: Option<TextVoice>,
    /// File byte offset (`open_brace + 1`) of a `{...}` inline script block to execute.
    pub inline_body: Option<usize>,
    /// File byte offset recorded in per-file read-text tracking (`0x45DB10`).
    pub read_offset: Option<usize>,
}

/// Creation metadata retained so portable snapshots can reconstruct a `Text` object deterministically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextSource {
    LoadText {
        frame_name: Vec<u8>,
        box_name: Vec<u8>,
        text_id: Vec<u8>,
        /// Script basename (e.g. `ch00_001_インターミッション０１.nss`) for `ReadTextMap`
        /// and inline `{...}` worker resolution (`0x40B9C0:247`).
        source_file: Vec<u8>,
        /// Original raw markup bytes of the `[textNNN]` span (pre-`<VALUE>` expansion so
        /// file byte offsets stay exact).
        raw_bytes: Vec<u8>,
        /// Resolved `<VALUE name="...">` expansions keyed by byte offset in `raw_bytes`.
        value_expansions: Vec<(usize, Vec<u8>)>,
        file_base_offset: usize,
        box_w: i32,
        box_h: i32,
        x_spacing: i32,
        y_spacing: i32,
        initial_style: FontStyle,
    },
    CreateText {
        /// Original raw markup bytes.
        raw_bytes: Vec<u8>,
        /// Resolved `<VALUE name="...">` expansions keyed by byte offset in `raw_bytes`.
        value_expansions: Vec<(usize, Vec<u8>)>,
        box_w: i32,
        box_h: i32,
        auto_w: bool,
        auto_h: bool,
        initial_style: FontStyle,
    },
}

/// Active line/page prompt icon displayed by the scene compositor (`0x43BB40`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveTextIcon {
    pub owner: ObjectId,
    /// `1` = line icon (`<k>`), `2` = page icon (blank line).
    pub kind: u8,
    pub x: i32,
    pub y: i32,
    pub started_at: u64,
}

/// Runtime parameters forwarded from `Vm::system` into `Scene::advance_text_with`.
#[derive(Clone, Copy, Debug)]
pub struct TextTickParams<'a> {
    pub play_speed_mult: f64,
    pub text_speed: f64,
    pub text_interval: i32,
    pub skip: i32,
    pub text_auto: bool,
    pub text_auto_lock: bool,
    pub auto_wait_per_character: i32,
    pub auto_text_break_voice: bool,
    pub click_break_voice: bool,
    pub voice_enable_list: &'a [u8],
    pub voice_enable_another: i32,
    pub icon_pos_x: i32,
    pub icon_pos_y: i32,
}

/// Side-effect events emitted by text progression for the VM to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextEvent {
    SpawnInline {
        text_id: ObjectId,
        source_slot: Option<usize>,
        source_file: Option<Vec<u8>>,
        body_offset: usize,
    },
    BacklogVoice {
        path: Vec<u8>,
        class: Vec<u8>,
    },
    BacklogChar(u16),
    BacklogNewline,
    ClearTextErase,
}

/// Live dialogue or free-standing text drawable (`LoadText` / `CreateText`).
pub struct Text {
    pub(crate) node: Node,
    pub source: TextSource,
    /// Script slot in `Vm::sources.files` for `LoadText` objects (when known in this session).
    pub(crate) source_slot: Option<usize>,
    pub surface: ImageSurface,
    pub slots: Vec<TextSlot>,
    /// Next slot index to reveal (`0..=slots.len()`).
    pub slot_index: usize,
    /// Number of occupied glyph slots (returned by `Strlen`, `0x43A2B0`).
    pub glyph_count: usize,
    /// `0` = running, `1` = entering input wait, `2` = waiting for click/confirm/auto.
    pub waiting_state: u8,
    /// Active inline `{...}` block `body` offset while suspended on inline script execution.
    pub active_inline: Option<usize>,
    /// Pending wait delay in guest ms (`<wait>`, `.`, `,`, or auto-mode character delay).
    pub pending_wait_ms: u64,
    /// Current `<interval time=n>` override (`0` = use global `text_interval * text_speed`).
    pub interval_override_ms: i32,
    /// Accumulated fractional elapsed time for per-character reveal pacing.
    pub reveal_accum_ms: f64,
    /// Last guest timestamp at which this text object ticked.
    pub last_tick_ms: u64,
    /// Characters revealed since the last page clear.
    pub revealed_chars: u32,
    /// Characters revealed since the last `<k>` / blank-line prompt (`*(text + 8300)` in `0x46BEB0`).
    pub(crate) prompt_revealed_chars: u32,
    /// True once auto-mode's character countdown timer has been armed for the current prompt.
    pub(crate) auto_timer_armed: bool,
    /// Trailing glyph screen-local `(end_x, y)` for default icon placement.
    pub last_glyph_pos: (i32, i32),
    /// Whether `Request(..., NoLog)` has been applied (default `true` = log enabled).
    pub log_enabled: bool,
    /// Whether `Request(..., NoIcon)` has been applied (default `true` = icon enabled).
    pub icon_enabled: bool,
    /// Whether `Request(..., PushText)` forces instant glyph reveal.
    pub push_text: bool,
    /// User click requested instant flush of the current reveal segment (`*(text + 4)`).
    pub flush_requested: bool,
    /// User click requested advancing past an active `<k>` / blank-line prompt.
    pub advance_requested: bool,
    /// True once all slots, waits, and inline blocks have completed (`WaitText` idle).
    pub finished: bool,
    /// Most recently triggered `<voice>` metadata (used by 2-arg `SoundAmplitude(target, class)`).
    pub active_voice: Option<TextVoice>,
    /// Whether a voice audio track is currently attached to `SoundId(self.node.id.0)`.
    pub voice_audio_active: bool,
    /// Saved voice cursor position used during `Snapshot` restore.
    pub(crate) restored_voice_pos_ms: u64,
    pub(crate) restored_voice_playing: bool,
    /// Pending `read_offset` already processed on the current slot so pauses don't re-check it.
    pub(crate) slot_read_checked: bool,
    /// Whether the current slot's `<voice>` / `backlog_newline` / `<interval>` / `<wait>` pre-step ran.
    pub(crate) slot_header_applied: bool,
    /// Optional non-destructive `SetTone`/`SetShade` filters applied to the text surface.
    pub(crate) original_surface: Option<ImageSurface>,
    pub(crate) tone: Option<ToneKind>,
    pub(crate) shade: Option<ShadeLevel>,
    pub(crate) shade_first: bool,
    pub(crate) filter_ops: Vec<FilterOp>,
    /// `slot_index` at which each entry in `filter_ops` was applied (for exact mid-reveal replay).
    pub(crate) filter_op_slots: Vec<usize>,
}

impl Deref for Text {
    type Target = Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}

impl Text {
    pub fn sound_id(&self) -> SoundId {
        SoundId(self.node.id.0)
    }

    pub fn tone(&self) -> Option<ToneKind> {
        self.tone
    }

    pub fn shade(&self) -> Option<ShadeLevel> {
        self.shade
    }

    pub(crate) fn source_file(&self) -> Option<&[u8]> {
        match &self.source {
            TextSource::LoadText { source_file, .. } if !source_file.is_empty() => {
                Some(source_file.as_slice())
            }
            _ => None,
        }
    }

    pub fn is_busy(&self) -> bool {
        !self.finished && !self.node.erased
    }

    pub fn is_waiting_for_input(&self) -> bool {
        !self.finished && !self.node.erased && self.waiting_state == 2 && !self.auto_timer_armed
    }

    /// True if `active_voice` matches an optional `SoundAmplitude` class substring filter.
    pub fn matches_voice_class(&self, class_filter: Option<&[u8]>) -> bool {
        if !self.voice_audio_active {
            return false;
        }
        let Some(filter) = class_filter else {
            return true;
        };
        if filter.is_empty()
            || filter
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"NULL"))
        {
            return true;
        }
        let Some(voice) = &self.active_voice else {
            return false;
        };
        contains_cp932_subslice(&voice.class, filter)
    }

    /// Reset surface pixels and replay revealed glyphs (and any interleaved `SetTone`/`SetShade`
    /// ops at their recorded slot indices) up to `self.slot_index` (for snapshot restore).
    pub(crate) fn rebuild_surface_up_to_slot(&mut self) {
        self.surface.pixels.fill(0);
        self.original_surface = None;
        let end = self.slot_index.min(self.slots.len());
        let mut start = 0;
        for (i, slot) in self.slots[..end].iter().enumerate() {
            if slot.page_clear {
                // Blank-line clear runs when advancing past `i`; box-overflow clear runs before `i`.
                start = if slot.input_wait_kind != 0 { i + 1 } else { i };
            }
        }
        if self.slot_header_applied
            && end < self.slots.len()
            && self.slots[end].page_clear
            && self.slots[end].input_wait_kind == 0
        {
            start = end;
        }
        self.last_glyph_pos = (0, 0);

        let has_slot_schedule =
            !self.filter_ops.is_empty() && self.filter_op_slots.len() == self.filter_ops.len();
        if has_slot_schedule {
            let mut next_op = 0;
            // Ops applied before the active page's `page_clear` had their pixels wiped, while
            // `original_surface` remained active so subsequent glyphs populate both surfaces.
            while next_op < self.filter_ops.len() && self.filter_op_slots[next_op] < start {
                if self.original_surface.is_none() {
                    self.original_surface = Some(self.surface.clone_fresh());
                }
                next_op += 1;
            }
            for idx in start..end {
                while next_op < self.filter_ops.len() && self.filter_op_slots[next_op] <= idx {
                    if self.original_surface.is_none() {
                        self.original_surface = Some(self.surface.clone_fresh());
                    }
                    apply_filter_op(&mut self.surface, self.filter_ops[next_op]);
                    next_op += 1;
                }
                let slot = &self.slots[idx];
                for ruby in &slot.ruby {
                    blit_glyph(&mut self.surface, ruby.x, ruby.y, &ruby.glyph);
                    if let Some(orig) = &mut self.original_surface {
                        blit_glyph(orig, ruby.x, ruby.y, &ruby.glyph);
                    }
                }
                if let Some(glyph) = &slot.glyph {
                    blit_glyph(&mut self.surface, slot.x, slot.y, glyph);
                    if let Some(orig) = &mut self.original_surface {
                        blit_glyph(orig, slot.x, slot.y, glyph);
                    }
                    self.last_glyph_pos = (slot.x.saturating_add(glyph.cell_inc_x), slot.y);
                }
            }
            while next_op < self.filter_ops.len() {
                if self.original_surface.is_none() {
                    self.original_surface = Some(self.surface.clone_fresh());
                }
                apply_filter_op(&mut self.surface, self.filter_ops[next_op]);
                next_op += 1;
            }
            self.surface.mark_dirty();
            return;
        }

        for slot in &self.slots[start..end] {
            for ruby in &slot.ruby {
                blit_glyph(&mut self.surface, ruby.x, ruby.y, &ruby.glyph);
            }
            if let Some(glyph) = &slot.glyph {
                blit_glyph(&mut self.surface, slot.x, slot.y, glyph);
                self.last_glyph_pos = (slot.x.saturating_add(glyph.cell_inc_x), slot.y);
            }
        }
        self.surface.mark_dirty();
        if !self.filter_ops.is_empty() || self.tone.is_some() || self.shade.is_some() {
            self.apply_filters();
        }
    }

    fn push_text_filter_op(&mut self, op: FilterOp) {
        let cur = self.slot_index;
        // Collapse 3 consecutive `NegaPosi` inversions to 1 ONLY when no glyphs were blitted
        // between them (all three share the same `slot_index`).
        if op == FilterOp::Tone(ToneKind::NegaPosi)
            && self.filter_ops.len() >= 2
            && self.filter_ops[self.filter_ops.len() - 1] == op
            && self.filter_ops[self.filter_ops.len() - 2] == op
            && self.filter_op_slots.len() == self.filter_ops.len()
            && self.filter_op_slots[self.filter_op_slots.len() - 1] == cur
            && self.filter_op_slots[self.filter_op_slots.len() - 2] == cur
        {
            self.filter_ops.pop();
            self.filter_op_slots.pop();
            return;
        }
        self.filter_ops.push(op);
        self.filter_op_slots.push(cur);
    }

    pub(crate) fn set_tone(&mut self, tone: Option<ToneKind>) {
        match tone {
            None => {
                self.tone = None;
                self.shade_first = false;
                self.filter_ops.clear();
                self.filter_op_slots.clear();
                if let Some(orig) = self.original_surface.take() {
                    self.surface = orig;
                    if let Some(shade) = self.shade {
                        self.set_shade(Some(shade));
                    }
                }
            }
            Some(kind) => {
                if self.tone.is_none() && self.shade.is_some() {
                    self.shade_first = true;
                }
                self.tone = Some(kind);
                self.push_text_filter_op(FilterOp::Tone(kind));
                if self.original_surface.is_none() {
                    self.original_surface = Some(self.surface.clone_fresh());
                }
                apply_tone_pixels(&mut self.surface.pixels, kind);
                self.surface.mark_dirty();
            }
        }
    }

    pub(crate) fn set_shade(&mut self, shade: Option<ShadeLevel>) {
        match shade {
            None => {
                self.shade = None;
                self.shade_first = false;
                self.filter_ops.clear();
                self.filter_op_slots.clear();
                if let Some(orig) = self.original_surface.take() {
                    self.surface = orig;
                    if let Some(tone) = self.tone {
                        self.set_tone(Some(tone));
                    }
                }
            }
            Some(level) => {
                if self.shade.is_none() && self.tone.is_some() {
                    self.shade_first = false;
                }
                self.shade = Some(level);
                self.push_text_filter_op(FilterOp::Shade(level));
                if self.original_surface.is_none() {
                    self.original_surface = Some(self.surface.clone_fresh());
                }
                let width = self.surface.width as usize;
                let height = self.surface.height as usize;
                let stride = self.surface.stride;
                apply_shade_pixels(
                    &mut self.surface.pixels,
                    width,
                    height,
                    stride,
                    level.passes(),
                );
                self.surface.mark_dirty();
            }
        }
    }

    fn clear_surface_pixels(&mut self) {
        self.surface.pixels.fill(0);
        self.surface.mark_dirty();
        if let Some(orig) = &mut self.original_surface {
            orig.pixels.fill(0);
            orig.mark_dirty();
        }
        // Mark any ops applied prior to this `page_clear` strictly before the new page start
        // (preserving non-decreasing order) so snapshot rebuild skips their wiped pixel effect.
        if self.slot_index > 0 {
            let before = self.slot_index - 1;
            for slot in &mut self.filter_op_slots {
                if *slot > before {
                    *slot = before;
                }
            }
        }
    }

    fn apply_filters(&mut self) {
        if self.filter_ops.is_empty() && self.tone.is_none() && self.shade.is_none() {
            if let Some(orig) = self.original_surface.take() {
                self.surface = orig;
            }
            return;
        }
        if self.original_surface.is_none() {
            self.original_surface = Some(self.surface.clone_fresh());
        }
        let mut out = self.original_surface.as_ref().unwrap().clone_fresh();
        apply_filter_sequence(
            &mut out,
            &self.filter_ops,
            self.tone,
            self.shade,
            self.shade_first,
        );
        self.surface = out;
    }

    /// Estimate the next guest timestamp when this `Text` object needs another tick, or `None`
    /// if waiting indefinitely for user input or an active inline worker.
    pub fn next_deadline(
        &self,
        now: u64,
        params: &TextTickParams<'_>,
        audio: &dyn AudioBackend,
    ) -> Option<u64> {
        if self.finished || self.node.erased || self.active_inline.is_some() {
            return None;
        }
        if self.advance_requested || self.flush_requested {
            return Some(now);
        }
        if self.waiting_state == 2 {
            if params.skip != 0 {
                return Some(now);
            }
            if params.text_auto && !params.text_auto_lock {
                if !self.auto_timer_armed {
                    return Some(now);
                }
                if self.pending_wait_ms > 0 {
                    let mult = params.play_speed_mult.max(0.1);
                    let wait_scaled = ((self.pending_wait_ms as f64) / mult).ceil().max(1.0) as u64;
                    return Some(self.last_tick_ms.saturating_add(wait_scaled).max(now));
                }
                if !params.auto_text_break_voice
                    && self.voice_audio_active
                    && audio.is_playing(self.sound_id())
                {
                    return audio
                        .time_until_eof_ms(self.sound_id())
                        .map(|rem| now.saturating_add(rem.max(1)))
                        .or(Some(now.saturating_add(16)));
                }
                return Some(now);
            }
            return None;
        }
        if self.pending_wait_ms > 0 {
            if params.skip != 0 {
                return Some(now);
            }
            let mult = params.play_speed_mult.max(0.1);
            let wait_scaled = ((self.pending_wait_ms as f64) / mult).ceil().max(1.0) as u64;
            return Some(self.last_tick_ms.saturating_add(wait_scaled).max(now));
        }
        let eff = self.effective_char_interval_ms(params);
        if eff <= 0.0 || self.push_text || params.skip != 0 {
            return Some(now);
        }
        let rem = (eff - self.reveal_accum_ms).max(1.0);
        let mult = params.play_speed_mult.max(0.1);
        let delta = (rem / mult).ceil().max(1.0) as u64;
        Some(self.last_tick_ms.saturating_add(delta).max(now))
    }

    fn effective_char_interval_ms(&self, params: &TextTickParams<'_>) -> f64 {
        if self.interval_override_ms > 0 {
            f64::from(self.interval_override_ms)
        } else {
            let base = params.text_interval.max(0) as f64;
            let speed = params.text_speed.max(0.0);
            base * speed
        }
    }
}

/// Active font setter (`SetFont`, native `0x40F5B0`).
pub(crate) fn parse_set_font(
    current: &FontStyle,
    face: Option<&[u8]>,
    size: Option<&[u8]>,
    fill: Option<&[u8]>,
    outline: Option<&[u8]>,
    weight: Option<&[u8]>,
    direction: Option<&[u8]>,
) -> Result<FontStyle> {
    let mut style = current.clone();
    if let Some(face) = face.filter(|f| !f.is_empty()) {
        style.face = face.to_vec();
    }
    if let Some(sz) = size.and_then(integer_token) {
        if sz > 0 {
            style.size = sz;
        }
    }
    if let Some(fill) = fill.filter(|f| !f.is_empty()) {
        let (rgb, _) = read_color(fill, false)?;
        style.fill_rgb = rgb;
    }
    if let Some(outline) = outline.filter(|o| !o.is_empty()) {
        let (rgb, _) = read_color(outline, false)?;
        style.outline_rgb = rgb;
    }
    if let Some(w) = weight.filter(|w| !w.is_empty()) {
        style.weight = super::font::parse_weight(w);
    }
    if let Some(d) = direction {
        style.direction = super::font::parse_direction(d);
    }
    style.italic = false;
    style.underline = false;
    style.strikeout = false;
    Ok(style)
}

/// Resolve `<VALUE name="var">` tags against the current VM variable table without altering
/// byte offsets in `raw`, returning `(tag_offset_in_raw, resolved_bytes)` pairs.
pub(crate) fn resolve_value_tags(
    raw: &[u8],
    is_load_text: bool,
    resolve_var: &dyn Fn(&[u8]) -> Option<Vec<u8>>,
) -> Vec<(usize, Vec<u8>)> {
    let mut out = Vec::new();
    let mut p = 0;
    let mut literal_pre = false;
    while p < raw.len() {
        if is_load_text && !literal_pre && raw[p] == b'/' {
            if let Some(end) = comment(raw, p) {
                p = skip_one_newline(raw, end);
                continue;
            }
        }
        if is_load_text && !literal_pre && raw[p] == b'{' {
            let close = closing_brace(raw, p).unwrap_or(raw.len().saturating_sub(1));
            p = (close + 1).min(raw.len());
            continue;
        }
        if raw[p] == b'<' {
            if let Some(close_rel) = raw[p..].iter().position(|&b| b == b'>') {
                let tag = raw[p + 1..p + close_rel].trim_ascii();
                if tag.eq_ignore_ascii_case(b"PRE") {
                    literal_pre = true;
                    p += close_rel + 1;
                    continue;
                }
                if tag.eq_ignore_ascii_case(b"/PRE") {
                    literal_pre = false;
                    p += close_rel + 1;
                    continue;
                }
                if !literal_pre && tag.len() >= 5 && tag[..5].eq_ignore_ascii_case(b"VALUE") {
                    let val = parse_tag_attr(&tag[5..], b"name")
                        .and_then(|var_name| resolve_var(&var_name))
                        .unwrap_or_default();
                    out.push((p, val));
                    p += close_rel + 1;
                    continue;
                }
            }
        }
        p += guest_char_width(raw, p);
    }
    out
}

/// Measured layout output from `layout_text`.
pub(crate) struct LayoutResult {
    pub slots: Vec<TextSlot>,
    pub glyph_count: usize,
    pub measured_width: i32,
    pub measured_height: i32,
    pub used_center: bool,
    pub used_middle: bool,
}

/// Compute `LoadText` surface dimensions matching native `0x40B9C0:233-234` + `0x46CF10`
/// (`measured + 1`), expanding to `box_w`/`box_h` only when `<CENTER>`/`<MIDDLE>` is used.
pub(crate) fn load_text_surface_size(layout: &LayoutResult, box_w: i32, box_h: i32) -> (i32, i32) {
    let measured_w = layout.measured_width.saturating_add(1).max(1);
    let measured_h = layout.measured_height.saturating_add(1).max(1);
    let surf_w = if layout.used_center {
        box_w.max(measured_w).max(1)
    } else {
        measured_w
    };
    let surf_h = if layout.used_middle {
        box_h.max(measured_h).max(1)
    } else {
        measured_h
    };
    (surf_w, surf_h)
}

/// Shared two-pass `CreateText` layout (`Auto` +32 px sizing + `<CENTER>`/`<MIDDLE>` re-layout)
/// used by both live `CreateText` and portable `Snapshot` restore.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_create_text(
    raw: &[u8],
    value_expansions: &[(usize, Vec<u8>)],
    req_w: i32,
    req_h: i32,
    auto_w: bool,
    auto_h: bool,
    initial_style: &FontStyle,
    cfg: &SystemConfig,
    engine: &mut FontEngine,
) -> (LayoutResult, i32, i32) {
    let x_sp = cfg.margin_line;
    let y_sp = cfg.margin_row;
    let layout_w = if auto_w { 0 } else { req_w };
    let layout_h = if auto_h { 0 } else { req_h };
    let layout = layout_text(
        raw,
        value_expansions,
        0,
        layout_w,
        layout_h,
        x_sp,
        y_sp,
        initial_style,
        false,
        cfg,
        engine,
    );
    // Native `0x409830` adds +32 px padding to auto-sized dimensions.
    let surf_w = if auto_w {
        layout.measured_width.saturating_add(32).max(1)
    } else {
        req_w.max(1)
    };
    let surf_h = if auto_h {
        layout.measured_height.saturating_add(32).max(1)
    } else {
        req_h.max(1)
    };
    let layout = if (auto_w || auto_h) && (layout.used_center || layout.used_middle) {
        layout_text(
            raw,
            value_expansions,
            0,
            surf_w,
            surf_h,
            x_sp,
            y_sp,
            initial_style,
            false,
            cfg,
            engine,
        )
    } else {
        layout
    };
    (layout, surf_w, surf_h)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_text(
    raw: &[u8],
    value_expansions: &[(usize, Vec<u8>)],
    file_base_offset: usize,
    box_w: i32,
    box_h: i32,
    x_spacing: i32,
    y_spacing: i32,
    initial_style: &FontStyle,
    is_load_text: bool,
    cfg: &SystemConfig,
    engine: &mut FontEngine,
) -> LayoutResult {
    let mut slots: Vec<TextSlot> = Vec::new();
    let mut current = TextSlot::default();
    let mut style = initial_style.clone();
    let mut font_stack: Vec<FontStyle> = Vec::new();

    let ruby_height_for = |sz: i32| -> i32 {
        if cfg.ruby_rate <= 0.0 {
            10
        } else {
            ((cfg.ruby_rate * sz as f32) as i32).max(1)
        }
    };

    let has_ruby = contains_ascii_ci(raw, b"<ruby")
        || value_expansions
            .iter()
            .any(|(_, v)| contains_ascii_ci(v, b"<ruby"));
    let start_y = if is_load_text || has_ruby {
        ruby_height_for(style.size)
    } else {
        0
    };

    let mut pen_x: i32 = 0;
    let mut pen_y: i32 = start_y;
    // Native `0x46B070` initializes `line_step` (`v105`) to `y_spacing` (`a7`, e.g. 28 px for 24 px
    // font in `SetText`) and grows it only if a glyph exceeds `y_spacing`.
    let mut line_h: i32 = y_spacing.max(engine.line_height(&style));
    let mut max_x: i32 = 0;
    let mut max_y: i32 = start_y;

    let mut center_mode = false;
    let mut middle_mode = false;
    let mut used_center = false;
    let mut used_middle = false;
    let mut literal_pre = false;
    let mut suppress_next_newline = false;
    let mut suppress_page_clear = false;
    let mut just_ended_line = false;
    let mut just_pushed_k = false;
    let mut overflowed_kinsoku = false;
    let mut line_start_slot: usize = 0;
    let mut page_start_slot: usize = 0;
    let mut ruby_text: Option<Vec<u8>> = None;
    let mut ruby_span_start_slot: usize = 0;
    let mut ruby_span_x0: i32 = 0;
    let mut ruby_span_y: i32 = 0;
    let mut glyph_count: usize = 0;

    let push_slot = |slots: &mut Vec<TextSlot>, slot: &mut TextSlot| {
        if slots.len() < MAX_TEXT_SLOTS {
            slots.push(std::mem::take(slot));
        } else {
            *slot = TextSlot::default();
        }
    };

    let center_line = |slots: &mut [TextSlot], start: usize, limit_w: i32| {
        if limit_w <= 0 || start >= slots.len() {
            return;
        }
        let mut right = 0i32;
        let mut any = false;
        for s in &slots[start..] {
            if let Some(g) = &s.glyph {
                right = right.max(s.x.saturating_add(g.cell_inc_x));
                any = true;
            }
        }
        if any && limit_w > right {
            let shift = (limit_w - right) / 2;
            for s in &mut slots[start..] {
                if s.glyph.is_some() {
                    s.x = s.x.saturating_add(shift);
                }
                for r in &mut s.ruby {
                    r.x = r.x.saturating_add(shift);
                }
            }
        }
    };

    let middle_page = |slots: &mut [TextSlot], start: usize, limit_h: i32, bottom_y: i32| {
        if limit_h <= 0 || start >= slots.len() || bottom_y >= limit_h {
            return;
        }
        let shift = (limit_h - bottom_y) / 2;
        for s in &mut slots[start..] {
            if s.glyph.is_some() {
                s.y = s.y.saturating_add(shift);
            }
            for r in &mut s.ruby {
                r.y = r.y.saturating_add(shift);
            }
        }
    };

    let mut p = 0;
    // Temporary inline `<VALUE>` expansion buffer matching native `0x46B070` `Buffer`/`Val` so
    // `file_base_offset + p` in `raw` is never shifted by variable substitution.
    let mut val_buf: Option<(Vec<u8>, usize)> = None;
    // Skip leading blank lines in LoadText blocks (immediately after `[textNNN]\r\n`).
    if is_load_text {
        while p < raw.len() && matches!(raw[p], b'\r' | b'\n') {
            p += 1;
        }
    }

    loop {
        let in_buf = match &mut val_buf {
            Some((b, bp)) if *bp < b.len() => true,
            Some(_) => {
                val_buf = None;
                false
            }
            None => false,
        };
        let (cur_raw, cur_p) = if in_buf {
            let (b, bp) = val_buf.as_ref().unwrap();
            (b.as_slice(), *bp)
        } else {
            if p >= raw.len() {
                break;
            }
            (raw, p)
        };
        let advance = |next_pos: usize, p: &mut usize, val_buf: &mut Option<(Vec<u8>, usize)>| {
            if in_buf {
                val_buf.as_mut().unwrap().1 = next_pos;
            } else {
                *p = next_pos;
            }
        };

        // 1. Comments inside `<PRE>` (outside literal `<PRE>` tag mode), supporting nested `/* */`.
        if is_load_text && !in_buf && !literal_pre && cur_raw[cur_p] == b'/' {
            if let Some(end) = comment(cur_raw, cur_p) {
                let next_p = skip_one_newline(cur_raw, end);
                advance(next_p, &mut p, &mut val_buf);
                continue;
            }
        }

        // 2. Inline `{ ... }` script block in `LoadText` (merging directly adjacent `{...}\r\n{...}`
        //    to match `index.rs::inline`, and consuming all trailing CR/LF per `0x46B070`).
        if is_load_text && !in_buf && !literal_pre && cur_raw[cur_p] == b'{' {
            let body_off = file_base_offset + cur_p + 1;
            let mut open = cur_p;
            let close = loop {
                let c = closing_brace(cur_raw, open).unwrap_or(cur_raw.len().saturating_sub(1));
                let mut next = c + 1;
                while matches!(cur_raw.get(next), Some(b'\r' | b'\n')) {
                    next += 1;
                }
                if cur_raw.get(next) == Some(&b'{') {
                    open = next;
                } else {
                    break c;
                }
            };
            let mut next_p = (close + 1).min(cur_raw.len());
            while matches!(cur_raw.get(next_p), Some(b'\r' | b'\n')) {
                next_p += 1;
            }
            if current.inline_body.is_some() || current.input_wait_kind != 0 {
                push_slot(&mut slots, &mut current);
            }
            current.inline_body = Some(body_off);
            current.read_offset = Some(file_base_offset + close);
            push_slot(&mut slots, &mut current);
            just_ended_line = false;
            just_pushed_k = false;
            advance(next_p, &mut p, &mut val_buf);
            continue;
        }

        // 3. Newlines (CR / LF).
        if cur_raw[cur_p] == b'\r' || cur_raw[cur_p] == b'\n' {
            let next_p = skip_one_newline(cur_raw, cur_p);
            if suppress_next_newline {
                suppress_next_newline = false;
                just_pushed_k = false;
                advance(next_p, &mut p, &mut val_buf);
                continue;
            }
            if !is_load_text {
                if center_mode {
                    center_line(&mut slots, line_start_slot, box_w);
                }
                pen_x = 0;
                pen_y = pen_y.saturating_add(line_h.max(y_spacing).max(style.size));
                max_y = max_y.max(pen_y);
                line_h = y_spacing.max(engine.line_height(&style));
                line_start_slot = slots.len();
                overflowed_kinsoku = false;
                just_pushed_k = false;
                advance(next_p, &mut p, &mut val_buf);
                continue;
            }

            if just_ended_line {
                // Blank line -> paragraph / page break prompt (`0x46B070`!).
                just_ended_line = false;
                just_pushed_k = false;
                overflowed_kinsoku = false;
                if middle_mode {
                    middle_page(&mut slots, page_start_slot, box_h, pen_y);
                }
                if !slots.is_empty() || current.voice.is_some() || current.wait_ms > 0 {
                    if current.input_wait_kind != 0 || current.inline_body.is_some() {
                        push_slot(&mut slots, &mut current);
                    }
                    current.input_wait_kind = 2; // page icon
                    current.page_clear = !suppress_page_clear;
                    current.read_offset = (!in_buf).then_some(file_base_offset + cur_p);
                    current.backlog_newline = true;
                    push_slot(&mut slots, &mut current);
                }
                if !suppress_page_clear {
                    pen_x = 0;
                    pen_y = ruby_height_for(style.size);
                    page_start_slot = slots.len();
                }
                suppress_page_clear = false;
                line_start_slot = slots.len();
                line_h = y_spacing.max(engine.line_height(&style));
                // Consume consecutive blank lines.
                let mut skip_p = next_p;
                while skip_p < cur_raw.len() && matches!(cur_raw[skip_p], b'\r' | b'\n') {
                    skip_p += 1;
                }
                advance(skip_p, &mut p, &mut val_buf);
                continue;
            }

            // Single newline -> end current line.
            if center_mode {
                center_line(&mut slots, line_start_slot, box_w);
            }
            let next_y = pen_y.saturating_add(line_h.max(y_spacing).max(style.size));
            max_y = max_y.max(next_y);
            pen_x = 0;
            pen_y = next_y;
            line_h = y_spacing.max(engine.line_height(&style));
            just_ended_line = true;
            overflowed_kinsoku = false;
            line_start_slot = slots.len();
            if !just_pushed_k {
                if current.backlog_newline {
                    push_slot(&mut slots, &mut current);
                }
                current.backlog_newline = true;
            }
            just_pushed_k = false;
            if box_h > 0 && pen_y >= box_h {
                // Native `0x46B070` line 321: box height overflow sets page_clear ONLY (no input wait)
                // and wraps `pen_y` back to the top of the box.
                current.page_clear = !suppress_page_clear;
                pen_y = ruby_height_for(style.size);
                page_start_slot = slots.len();
                line_start_slot = slots.len();
                suppress_page_clear = false;
            }
            advance(next_p, &mut p, &mut val_buf);
            continue;
        }

        // 4. Tags (`<...>`).
        if cur_raw[cur_p] == b'<' {
            // Check literal `<PRE>` exit first.
            if literal_pre {
                if let Some(close_rel) = cur_raw[cur_p..].iter().position(|&b| b == b'>') {
                    let tag = cur_raw[cur_p + 1..cur_p + close_rel].trim_ascii();
                    if tag.eq_ignore_ascii_case(b"/PRE") {
                        literal_pre = false;
                        advance(cur_p + close_rel + 1, &mut p, &mut val_buf);
                        continue;
                    }
                }
            } else {
                // Native `0x46D880` skips extra `<` in `<<voice ...>` typos (seen in `ch07_146`)
                // without rendering a bogus `<` glyph.
                if cur_raw
                    .get(cur_p + 1..cur_p + 7)
                    .is_some_and(|s| s.eq_ignore_ascii_case(b"<voice"))
                {
                    advance(cur_p + 1, &mut p, &mut val_buf);
                    continue;
                }
                if let Some(close_rel) = cur_raw[cur_p..].iter().position(|&b| b == b'>') {
                    let tag = cur_raw[cur_p + 1..cur_p + close_rel].trim_ascii();
                    let after_tag = cur_p + close_rel + 1;

                    if !in_buf && tag.len() >= 5 && tag[..5].eq_ignore_ascii_case(b"VALUE") {
                        let expanded = value_expansions
                            .iter()
                            .find(|(off, _)| *off == cur_p)
                            .map(|(_, v)| v.clone())
                            .unwrap_or_default();
                        p = after_tag;
                        if !expanded.is_empty() {
                            val_buf = Some((expanded, 0));
                        }
                        continue;
                    }
                    if tag == b"!" {
                        let skipped = skip_one_newline(cur_raw, after_tag);
                        if skipped == after_tag {
                            suppress_next_newline = true;
                        }
                        advance(skipped, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag == b"?" {
                        suppress_page_clear = true;
                        // If followed by a single newline (not a blank line), stay on same line.
                        let n1 = skip_one_newline(cur_raw, after_tag);
                        let next_p = if n1 > after_tag
                            && !cur_raw.get(n1).is_some_and(|&b| b == b'\r' || b == b'\n')
                        {
                            n1
                        } else {
                            after_tag
                        };
                        advance(next_p, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"BR") {
                        if center_mode {
                            center_line(&mut slots, line_start_slot, box_w);
                        }
                        pen_x = 0;
                        pen_y = pen_y.saturating_add(line_h.max(y_spacing).max(style.size));
                        max_y = max_y.max(pen_y);
                        line_h = y_spacing.max(engine.line_height(&style));
                        overflowed_kinsoku = false;
                        just_pushed_k = false;
                        line_start_slot = slots.len();
                        if is_load_text {
                            current.backlog_newline = true;
                            if box_h > 0 && pen_y >= box_h {
                                current.page_clear = !suppress_page_clear;
                                pen_y = ruby_height_for(style.size);
                                page_start_slot = slots.len();
                                line_start_slot = slots.len();
                                suppress_page_clear = false;
                            }
                        }
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"K") {
                        if current.input_wait_kind != 0 || current.inline_body.is_some() {
                            push_slot(&mut slots, &mut current);
                        }
                        current.input_wait_kind = 1; // line icon
                        current.page_clear = false;
                        current.backlog_newline = true; // Native `0x46D880:787`.
                        current.read_offset = (!in_buf).then_some(file_base_offset + cur_p);
                        push_slot(&mut slots, &mut current);
                        just_pushed_k = true;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"PRE") {
                        literal_pre = true;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"CENTER") {
                        center_mode = true;
                        used_center = true;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"/CENTER") {
                        center_line(&mut slots, line_start_slot, box_w);
                        center_mode = false;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"MIDDLE") {
                        middle_mode = true;
                        used_middle = true;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"/MIDDLE") {
                        middle_page(&mut slots, page_start_slot, box_h, pen_y + line_h);
                        middle_mode = false;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"I") {
                        style.italic = true;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"/I") {
                        style.italic = false;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"U") {
                        style.underline = true;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"/U") {
                        style.underline = false;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"S") {
                        style.strikeout = true;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"/S") {
                        style.strikeout = false;
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.len() >= 4 && tag[..4].eq_ignore_ascii_case(b"FONT") {
                        font_stack.push(style.clone());
                        // Native 0x46D880 matches `<FONT` without requiring whitespace,
                        // supporting `<FONTincolor="#88abda">`.
                        let attr_slice = &tag[4..];
                        if let Some(face) = parse_tag_attr(attr_slice, b"face") {
                            if !face.is_empty() {
                                style.face = face;
                            }
                        }
                        if let Some(sz) = parse_tag_attr(attr_slice, b"size") {
                            let n = decimal(&sz);
                            if n > 0 {
                                style.size = n;
                            }
                        }
                        if let Some(incolor) = parse_tag_attr(attr_slice, b"incolor") {
                            if let Some(rgb) = parse_tag_color(&incolor) {
                                style.fill_rgb = rgb;
                            }
                        }
                        if let Some(outcolor) = parse_tag_attr(attr_slice, b"outcolor") {
                            if let Some(rgb) = parse_tag_color(&outcolor) {
                                style.outline_rgb = rgb;
                            }
                        }
                        line_h = line_h.max(engine.line_height(&style));
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"/FONT") {
                        if let Some(prev) = font_stack.pop() {
                            style = prev;
                        }
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.len() >= 4 && tag[..4].eq_ignore_ascii_case(b"WAIT") {
                        if let Some(t) = parse_tag_attr(&tag[4..], b"time") {
                            let ms = decimal(&t).max(0);
                            current.wait_ms = current.wait_ms.saturating_add(ms);
                        }
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.len() >= 8 && tag[..8].eq_ignore_ascii_case(b"INTERVAL") {
                        if let Some(t) = parse_tag_attr(&tag[8..], b"time") {
                            let ms = decimal(&t).max(0);
                            current.interval_override = Some(ms);
                        }
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"/INTERVAL") {
                        current.interval_override = Some(0);
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.len() >= 4 && tag[..4].eq_ignore_ascii_case(b"RUBY") {
                        if let Some(text) = parse_tag_attr(&tag[4..], b"text") {
                            ruby_text = Some(text);
                            ruby_span_start_slot = slots.len();
                            ruby_span_x0 = pen_x;
                            ruby_span_y = pen_y;
                        }
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.eq_ignore_ascii_case(b"/RUBY") {
                        if let Some(rbytes) = ruby_text.take() {
                            attach_ruby_run(
                                &mut slots,
                                ruby_span_start_slot,
                                ruby_span_x0,
                                pen_x,
                                ruby_span_y,
                                &rbytes,
                                &style,
                                ruby_height_for(style.size),
                                engine,
                            );
                            if let Some(anchor) = slots.get(ruby_span_start_slot) {
                                for r in &anchor.ruby {
                                    max_x = max_x.max(
                                        r.x.saturating_add(r.glyph.origin_x.max(0))
                                            .saturating_add(r.glyph.width),
                                    );
                                }
                            }
                        }
                        advance(after_tag, &mut p, &mut val_buf);
                        continue;
                    }
                    if tag.len() >= 5 && tag[..5].eq_ignore_ascii_case(b"VOICE") {
                        let attrs = &tag[5..];
                        let name = parse_tag_attr(attrs, b"name").unwrap_or_default();
                        let class = parse_tag_attr(attrs, b"class").unwrap_or_default();
                        let raw_src = parse_tag_attr(attrs, b"src").unwrap_or_default();
                        let mode = parse_tag_attr(attrs, b"mode").unwrap_or_default();
                        let should_play = !mode.eq_ignore_ascii_case(b"off");
                        if !raw_src.is_empty() {
                            let mut full_src =
                                Vec::with_capacity(cfg.voice_path.len() + raw_src.len());
                            full_src.extend_from_slice(&cfg.voice_path);
                            full_src.extend_from_slice(&raw_src);
                            if current.voice.is_some()
                                || current.input_wait_kind != 0
                                || current.inline_body.is_some()
                            {
                                push_slot(&mut slots, &mut current);
                            }
                            current.voice = Some(TextVoice {
                                name,
                                class,
                                src: full_src,
                                should_play,
                            });
                        }
                        // `<voice ...>` on its own line consumes its trailing newline.
                        let next_p = skip_one_newline(cur_raw, after_tag);
                        advance(next_p, &mut p, &mut val_buf);
                        continue;
                    }
                }
            }
        }

        // 5. Invisible punctuation pauses (`.` = +100 ms, `,` = +500 ms outside `<PRE>` literal
        //    mode, native `0x46B070` / `0x46CAB0` — emits NO glyph, NO `Strlen`, NO backlog char).
        if !literal_pre && cur_raw[cur_p] == b'.' {
            current.wait_ms = current.wait_ms.saturating_add(100);
            just_ended_line = false;
            advance(cur_p + 1, &mut p, &mut val_buf);
            continue;
        }
        if !literal_pre && cur_raw[cur_p] == b',' {
            current.wait_ms = current.wait_ms.saturating_add(500);
            just_ended_line = false;
            advance(cur_p + 1, &mut p, &mut val_buf);
            continue;
        }

        // 6. Escapes (`&.`, `&,`, `\x`) and normal CP932 characters.
        just_ended_line = false;
        just_pushed_k = false;
        let code: u16;
        let next_p: usize;
        if !literal_pre
            && cur_raw[cur_p] == b'&'
            && matches!(cur_raw.get(cur_p + 1), Some(b'.' | b','))
        {
            code = u16::from(cur_raw[cur_p + 1]);
            next_p = cur_p + 2;
        } else if !literal_pre && cur_raw[cur_p] == b'\\' && cur_p + 1 < cur_raw.len() {
            let len = guest_char_width(cur_raw, cur_p + 1);
            code = bytes_to_code(&cur_raw[cur_p + 1..cur_p + 1 + len]);
            next_p = cur_p + 1 + len;
        } else {
            let len = guest_char_width(cur_raw, cur_p);
            code = bytes_to_code(&cur_raw[cur_p..cur_p + len]);
            next_p = cur_p + len;
        }
        advance(next_p, &mut p, &mut val_buf);

        let glyph = engine.rasterize(&style, code);
        let advance_x = glyph.cell_inc_x.saturating_add(x_spacing);

        // Line wrap + kinsoku (`bad_start` / `bad_end`, `0x46B070`).
        if box_w > 0 && pen_x > 0 && pen_x.saturating_add(glyph.cell_inc_x) > box_w {
            let allow_kinsoku = !overflowed_kinsoku
                && cfg.bad_start.contains(&code)
                && !cfg.bad_end.contains(&code);
            if allow_kinsoku {
                overflowed_kinsoku = true;
            } else {
                // `bad_end` kinsoku: avoid stranding opening brackets/quotes at the end of a line.
                let pull_prev = slots.len() > line_start_slot
                    && slots
                        .last()
                        .and_then(|s| s.code)
                        .is_some_and(|c| cfg.bad_end.contains(&c));
                let prev_end_idx = if pull_prev {
                    slots.len() - 1
                } else {
                    slots.len()
                };
                if center_mode {
                    center_line(&mut slots[..prev_end_idx], line_start_slot, box_w);
                }
                pen_x = 0;
                pen_y = pen_y.saturating_add(line_h.max(y_spacing).max(style.size));
                max_y = max_y.max(pen_y);
                line_h = y_spacing.max(engine.line_height(&style));
                line_start_slot = prev_end_idx;
                overflowed_kinsoku = false;
                if is_load_text && box_h > 0 && pen_y >= box_h {
                    if pull_prev {
                        slots[prev_end_idx].page_clear = !suppress_page_clear;
                    } else {
                        current.page_clear = !suppress_page_clear;
                    }
                    pen_y = ruby_height_for(style.size);
                    page_start_slot = prev_end_idx;
                    line_start_slot = prev_end_idx;
                    suppress_page_clear = false;
                }
                if pull_prev {
                    let prev = &mut slots[prev_end_idx];
                    let dx = -prev.x;
                    let dy = pen_y - prev.y;
                    prev.x = 0;
                    prev.y = pen_y;
                    for r in &mut prev.ruby {
                        r.x = r.x.saturating_add(dx);
                        r.y = r.y.saturating_add(dy);
                    }
                    if let Some(pg) = &prev.glyph {
                        pen_x = pg.cell_inc_x.saturating_add(x_spacing);
                        line_h = line_h.max(pg.line_height);
                        max_x = max_x
                            .max(pen_x)
                            .max(pg.origin_x.max(0).saturating_add(pg.width));
                        max_y = max_y.max(pen_y.saturating_add(line_h)).max(
                            pen_y
                                .saturating_add(pg.top_offset.max(0))
                                .saturating_add(pg.height),
                        );
                    }
                }
            }
        }

        line_h = line_h.max(glyph.line_height);
        let glyph_right = pen_x
            .saturating_add(glyph.origin_x.max(0))
            .saturating_add(glyph.width);
        let glyph_bottom = pen_y
            .saturating_add(glyph.top_offset.max(0))
            .saturating_add(glyph.height);
        current.code = Some(code);
        current.style = Some(style.clone());
        current.x = pen_x;
        current.y = pen_y;
        current.glyph = Some(Rc::clone(&glyph));
        push_slot(&mut slots, &mut current);
        glyph_count += 1;

        pen_x = pen_x.saturating_add(advance_x);
        max_x = max_x.max(pen_x).max(glyph_right);
        max_y = max_y.max(pen_y.saturating_add(line_h)).max(glyph_bottom);
    }

    // Flush any remaining trailing wait/voice/newline/inline slot.
    let has_pending = current.wait_ms > 0
        || current.voice.is_some()
        || current.inline_body.is_some()
        || current.input_wait_kind != 0
        || current.interval_override.is_some()
        || current.backlog_newline;
    if has_pending {
        push_slot(&mut slots, &mut current);
    }

    if center_mode {
        center_line(&mut slots, line_start_slot, box_w);
    }
    if middle_mode {
        middle_page(&mut slots, page_start_slot, box_h, max_y);
    }

    LayoutResult {
        slots,
        glyph_count,
        measured_width: max_x,
        measured_height: max_y,
        used_center,
        used_middle,
    }
}

#[allow(clippy::too_many_arguments)]
fn attach_ruby_run(
    slots: &mut [TextSlot],
    span_start: usize,
    x0: i32,
    x1: i32,
    base_y: i32,
    ruby_bytes: &[u8],
    base_style: &FontStyle,
    ruby_size: i32,
    engine: &mut FontEngine,
) {
    if ruby_bytes.is_empty() || span_start >= slots.len() {
        return;
    }
    let ruby_style = FontStyle {
        size: ruby_size.max(1),
        ..base_style.clone()
    };
    let mut ruby_glyphs = Vec::new();
    let mut total_w = 0i32;
    let mut p = 0;
    while p < ruby_bytes.len() {
        let len = guest_char_width(ruby_bytes, p);
        let code = bytes_to_code(&ruby_bytes[p..p + len]);
        let g = engine.rasterize(&ruby_style, code);
        total_w = total_w.saturating_add(g.cell_inc_x);
        ruby_glyphs.push((code, g));
        p += len;
    }
    let first_glyph_idx = (span_start..slots.len()).find(|&i| slots[i].glyph.is_some());
    let Some(anchor_idx) = first_glyph_idx else {
        return;
    };
    let anchor_y = slots[anchor_idx].y;
    let (mut span_x0, mut span_x1) = (i32::MAX, i32::MIN);
    for s in &slots[anchor_idx..] {
        if let Some(g) = &s.glyph {
            if s.y == anchor_y {
                span_x0 = span_x0.min(s.x);
                span_x1 = span_x1.max(s.x.saturating_add(g.cell_inc_x));
            }
        }
    }
    let (base_x0, base_x1, actual_base_y) = if span_x0 <= span_x1 {
        (span_x0, span_x1, anchor_y)
    } else {
        (x0, x1, base_y)
    };
    let span_w = (base_x1 - base_x0).max(0);
    let mut rx = base_x0 + (span_w - total_w) / 2;
    let ry = (actual_base_y - ruby_size).max(0);
    let placed: Vec<RubyGlyph> = ruby_glyphs
        .into_iter()
        .map(|(code, glyph)| {
            let x = rx;
            rx = rx.saturating_add(glyph.cell_inc_x);
            RubyGlyph {
                code,
                style: ruby_style.clone(),
                x,
                y: ry,
                glyph,
            }
        })
        .collect();
    // Attach ruby glyphs onto the first base glyph slot of the span (`0x46F540`).
    slots[anchor_idx].ruby.extend(placed);
}

fn bytes_to_code(bytes: &[u8]) -> u16 {
    match bytes {
        [hi, lo] => u16::from_be_bytes([*hi, *lo]),
        [single] => u16::from(*single),
        _ => 0,
    }
}

fn skip_one_newline(raw: &[u8], p: usize) -> usize {
    match raw.get(p) {
        Some(b'\r') if raw.get(p + 1) == Some(&b'\n') => p + 2,
        Some(b'\r' | b'\n') => p + 1,
        _ => p,
    }
}

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn parse_tag_attr(attrs: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    let mut p = 0;
    while p < attrs.len() {
        if attrs[p] == b'"' {
            p += 1;
            while p < attrs.len() && attrs[p] != b'"' {
                p += guest_char_width(attrs, p);
            }
            if p < attrs.len() {
                p += 1;
            }
            continue;
        }
        // Match key case-insensitively on a word boundary (or immediately after tag name).
        let boundary = p == 0 || !attrs[p - 1].is_ascii_alphanumeric();
        if boundary
            && p + key.len() <= attrs.len()
            && attrs[p..p + key.len()].eq_ignore_ascii_case(key)
        {
            let mut q = p + key.len();
            while q < attrs.len() && attrs[q].is_ascii_whitespace() {
                q += 1;
            }
            if attrs.get(q) == Some(&b'=') {
                q += 1;
                while q < attrs.len() && attrs[q].is_ascii_whitespace() {
                    q += 1;
                }
                if attrs.get(q) == Some(&b'"') {
                    q += 1;
                    let start = q;
                    while q < attrs.len() && attrs[q] != b'"' {
                        q += guest_char_width(attrs, q);
                    }
                    return Some(attrs[start..q].to_vec());
                } else {
                    let start = q;
                    while q < attrs.len()
                        && !attrs[q].is_ascii_whitespace()
                        && attrs[q] != b','
                        && attrs[q] != b'>'
                    {
                        q += guest_char_width(attrs, q);
                    }
                    return Some(attrs[start..q].to_vec());
                }
            }
        }
        p += guest_char_width(attrs, p);
    }
    None
}

fn parse_tag_color(raw: &[u8]) -> Option<u32> {
    if let Ok((rgb, _)) = read_color(raw, false) {
        return Some(rgb);
    }
    let s = std::str::from_utf8(raw.trim_ascii()).ok()?;
    let hex = s
        .strip_prefix('#')
        .or_else(|| s.strip_prefix("0x"))
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    u32::from_str_radix(hex, 16).ok().map(|v| v & 0x00FF_FFFF)
}

impl Scene {
    pub fn set_font(
        &mut self,
        face: Option<&[u8]>,
        size: Option<&[u8]>,
        fill: Option<&[u8]>,
        outline: Option<&[u8]>,
        weight: Option<&[u8]>,
        direction: Option<&[u8]>,
    ) -> Result<()> {
        self.active_font = parse_set_font(
            &self.active_font,
            face,
            size,
            fill,
            outline,
            weight,
            direction,
        )?;
        Ok(())
    }

    pub fn active_font(&self) -> &FontStyle {
        &self.active_font
    }

    pub fn text(&self, target: &[u8]) -> Option<&Text> {
        self.objects.values().find_map(|obj| match obj {
            Object::Text(t) if self.matches(&t.node, target, None) => Some(t.as_ref()),
            _ => None,
        })
    }

    pub fn texts(&self) -> Vec<&Text> {
        self.objects
            .values()
            .filter_map(|obj| match obj {
                Object::Text(t) => Some(t.as_ref()),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn text_in(&self, manager: u64, target: &[u8]) -> Option<&Text> {
        if !target.starts_with(b"@") && !target.contains(&b'*') {
            return match self
                .id_at(manager, target)
                .and_then(|id| self.objects.get(&id))
            {
                Some(Object::Text(text)) => Some(text.as_ref()),
                _ => None,
            };
        }
        self.objects.values().find_map(|obj| match obj {
            Object::Text(text) if self.matches(&text.node, target, Some(manager)) => {
                Some(text.as_ref())
            }
            _ => None,
        })
    }

    /// `Strlen(target)` (`0x42F4C9` -> `0x43A2B0`): returns glyph slot count of matching `Text`.
    pub fn text_strlen(&self, scope: SceneScope<'_>, target: &[u8]) -> usize {
        let qualified = super::qualify(scope, target);
        self.text_in(scope.manager, &qualified)
            .map_or(0, |t| t.glyph_count)
    }

    /// `SoundAmplitude(target, class)` helper covering both `Object::Sound` and `Object::Text` voices.
    pub fn voice_or_sound_amplitude(
        &self,
        scope: SceneScope<'_>,
        target: &[u8],
        class: Option<&[u8]>,
        audio: &dyn AudioBackend,
    ) -> u32 {
        let qualified = super::qualify(scope, target);
        // Check Sound first when no class filter is specified (native checks Sound, then Text).
        if class.is_none()
            || class.is_some_and(|c| {
                c.is_empty() || c.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(b"NULL"))
            })
        {
            if let Some(sound) = self.sound_in(scope.manager, &qualified) {
                return audio.amplitude(sound.sound_id());
            }
        }
        if let Some(text) = self.objects.values().find_map(|obj| match obj {
            Object::Text(text)
                if self.matches(&text.node, &qualified, Some(scope.manager))
                    && text.matches_voice_class(class) =>
            {
                Some(text.as_ref())
            }
            _ => None,
        }) {
            return audio.amplitude(text.sound_id());
        }
        // Native also falls back to Sound even with a class arg only if target is a Sound with NULL class.
        0
    }

    /// `CreateText(name, priority, x, y, w, h, text)` (`0x409830`, `0x46CAB0`, `0x46A9D0`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_text(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority_tok: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
        w_tok: &[u8],
        h_tok: &[u8],
        raw_text: &[u8],
        resolve_var: &dyn Fn(&[u8]) -> Option<Vec<u8>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        if name.is_empty() {
            return Ok(());
        }
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }

        let auto_w = w_tok.eq_ignore_ascii_case(b"auto");
        let auto_h = h_tok.eq_ignore_ascii_case(b"auto");
        let req_w = if auto_w { 0 } else { decimal(w_tok) };
        let req_h = if auto_h { 0 } else { decimal(h_tok) };
        if (!auto_w && req_w <= 0) || (!auto_h && req_h <= 0) {
            return Ok(());
        }

        let value_expansions = resolve_value_tags(raw_text, false, resolve_var);
        let initial_style = self.active_font.clone();
        let (layout, surf_w, surf_h) = layout_create_text(
            raw_text,
            &value_expansions,
            req_w,
            req_h,
            auto_w,
            auto_h,
            &initial_style,
            &self.config,
            &mut self.font_engine,
        );

        let parent = self.parent_placement(target_manager, &canonical_name);
        let Some((x, y)) = sprite_position(x_tok, y_tok, surf_w, surf_h, parent, true)? else {
            self.remove_at(target_manager, &canonical_name, audio);
            return Ok(());
        };
        let surface = allocate_text_surface(surf_w, surf_h)?;
        let now = self.now;
        let finished = layout.slots.is_empty();
        let priority = decimal(priority_tok);
        let source = TextSource::CreateText {
            raw_bytes: raw_text.to_vec(),
            value_expansions,
            box_w: surf_w,
            box_h: surf_h,
            auto_w,
            auto_h,
            initial_style,
        };

        self.insert_object(
            target_manager,
            &canonical_name,
            Kind::Text,
            priority,
            x,
            y,
            audio,
            |node| {
                Object::Text(Box::new(Text {
                    node,
                    source,
                    source_slot: None,
                    surface,
                    slots: layout.slots,
                    slot_index: 0,
                    glyph_count: layout.glyph_count,
                    waiting_state: 0,
                    active_inline: None,
                    pending_wait_ms: 0,
                    interval_override_ms: 0,
                    reveal_accum_ms: 0.0,
                    last_tick_ms: now,
                    revealed_chars: 0,
                    prompt_revealed_chars: 0,
                    auto_timer_armed: false,
                    last_glyph_pos: (0, 0),
                    log_enabled: true,
                    icon_enabled: true,
                    push_text: false,
                    flush_requested: false,
                    advance_requested: false,
                    finished,
                    active_voice: None,
                    voice_audio_active: false,
                    restored_voice_pos_ms: 0,
                    restored_voice_playing: false,
                    slot_read_checked: false,
                    slot_header_applied: false,
                    original_surface: None,
                    tone: None,
                    shade: None,
                    shade_first: false,
                    filter_ops: Vec::new(),
                    filter_op_slots: Vec::new(),
                }))
            },
        );
        self.refresh_spans();
        Ok(())
    }

    /// `LoadText` registration for one matched `[textNNN]` label (`0x40B9C0`, `0x434580`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn load_text_label(
        &mut self,
        scope: SceneScope<'_>,
        frame_name: &[u8],
        box_name: &[u8],
        text_id: &[u8],
        source_file: &[u8],
        source_slot: usize,
        raw_bytes: &[u8],
        file_base_offset: usize,
        box_w: i32,
        box_h: i32,
        x_spacing: i32,
        y_spacing: i32,
        resolve_var: &dyn Fn(&[u8]) -> Option<Vec<u8>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let qualified_box = super::qualify(scope, box_name);
        let requested_name = super::node::join(&qualified_box, text_id);
        let Some((target_manager, full_name)) =
            self.resolve_creation_target(scope.manager, &requested_name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &full_name) {
            return Ok(());
        }

        // Inherit parent window's priority and (when `inherit_transform` is true, `0x43CF90`)
        // initial `(x, y)` (`0x434580` + `0x447830` "@0").
        let (parent_priority, parent_x, parent_y) = super::node::parent(&full_name)
            .map_or((0, 0, 0), |p| self.parent_inheritance(target_manager, p));

        let value_expansions = resolve_value_tags(raw_bytes, true, resolve_var);
        let initial_style = self.active_font.clone();
        let layout = layout_text(
            raw_bytes,
            &value_expansions,
            file_base_offset,
            box_w,
            box_h,
            x_spacing,
            y_spacing,
            &initial_style,
            true,
            &self.config,
            &mut self.font_engine,
        );

        let (surf_w, surf_h) = load_text_surface_size(&layout, box_w, box_h);
        let surface = allocate_text_surface(surf_w, surf_h)?;
        let now = self.now;
        let finished = layout.slots.is_empty();
        let source = TextSource::LoadText {
            frame_name: frame_name.to_vec(),
            box_name: box_name.to_vec(),
            text_id: text_id.to_vec(),
            source_file: source_file.to_vec(),
            raw_bytes: raw_bytes.to_vec(),
            value_expansions,
            file_base_offset,
            box_w,
            box_h,
            x_spacing,
            y_spacing,
            initial_style,
        };

        self.insert_object(
            target_manager,
            &full_name,
            Kind::Text,
            parent_priority,
            parent_x,
            parent_y,
            audio,
            |node| {
                Object::Text(Box::new(Text {
                    node,
                    source,
                    source_slot: Some(source_slot),
                    surface,
                    slots: layout.slots,
                    slot_index: 0,
                    glyph_count: layout.glyph_count,
                    waiting_state: 0,
                    active_inline: None,
                    pending_wait_ms: 0,
                    interval_override_ms: 0,
                    reveal_accum_ms: 0.0,
                    last_tick_ms: now,
                    revealed_chars: 0,
                    prompt_revealed_chars: 0,
                    auto_timer_armed: false,
                    last_glyph_pos: (0, 0),
                    log_enabled: true,
                    icon_enabled: true,
                    push_text: false,
                    flush_requested: false,
                    advance_requested: false,
                    finished,
                    active_voice: None,
                    voice_audio_active: false,
                    restored_voice_pos_ms: 0,
                    restored_voice_playing: false,
                    slot_read_checked: false,
                    slot_header_applied: false,
                    original_surface: None,
                    tone: None,
                    shade: None,
                    shade_first: false,
                    filter_ops: Vec::new(),
                    filter_op_slots: Vec::new(),
                }))
            },
        );
        self.refresh_spans();
        // Native `0x40B9C0` automatically binds alias `<text_id>` so `@text001` targets it.
        self.set_alias(
            SceneScope::new(target_manager, None),
            &full_name,
            Some(text_id),
        )?;
        Ok(())
    }

    /// Notify a `Text` object that its active inline `{...}` worker finished (`0x46BEB0`).
    pub(crate) fn complete_text_inline(&mut self, text_id: ObjectId, now: u64) {
        if let Some(Object::Text(text)) = self.objects.get_mut(&text_id) {
            if text.active_inline.is_some() {
                text.active_inline = None;
                text.slot_index = text.slot_index.saturating_add(1).min(text.slots.len());
                text.slot_read_checked = false;
                text.slot_header_applied = false;
                text.last_tick_ms = now;
                text.reveal_accum_ms = 0.0;
                if text.slot_index >= text.slots.len() {
                    text.finished = true;
                }
            }
        }
    }

    /// Deliver a user click / confirm input to active `Text` objects (`0x46BEB0`).
    /// Returns `true` if any text object consumed the click (either advancing a prompt or flushing).
    pub(crate) fn handle_text_click(&mut self) -> bool {
        let mut consumed = false;
        for obj in self.objects.values_mut() {
            let Object::Text(text) = obj else {
                continue;
            };
            if text.finished || text.node.erased || text.active_inline.is_some() {
                continue;
            }
            if text.waiting_state != 0 {
                text.advance_requested = true;
                consumed = true;
            } else {
                text.flush_requested = true;
                consumed = true;
            }
        }
        consumed
    }

    /// True if any active text object is waiting for user click/confirm at `<k>` or blank line.
    pub fn waiting_for_text_input(&self) -> bool {
        self.objects
            .values()
            .any(|obj| matches!(obj, Object::Text(t) if t.is_waiting_for_input()))
    }

    /// Earliest next guest wake timestamp needed by any active `Text` object.
    pub(crate) fn next_text_deadline(
        &self,
        now: u64,
        params: &TextTickParams<'_>,
        audio: &dyn AudioBackend,
    ) -> Option<u64> {
        self.objects
            .values()
            .filter_map(|obj| match obj {
                Object::Text(t) => t.next_deadline(now, params, audio),
                _ => None,
            })
            .min()
    }

    /// Advance all active `Object::Text` objects to `self.now`, emitting VM side effects.
    pub(crate) fn advance_texts(
        &mut self,
        mut params: TextTickParams<'_>,
        audio: &mut dyn AudioBackend,
        check_read: &mut dyn FnMut(Option<&[u8]>, usize) -> bool,
    ) -> Result<Vec<TextEvent>> {
        let now = self.now;
        let ids: Vec<ObjectId> = self
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Text(t) if !t.finished && !t.node.erased => Some(t.node.id),
                _ => None,
            })
            .collect();

        let mut events = Vec::new();
        for id in ids {
            let mut clear_icon = false;
            let mut set_icon: Option<ActiveTextIcon> = None;

            {
                let Some(Object::Text(text)) = self.objects.get_mut(&id) else {
                    continue;
                };
                if text.active_inline.is_some() {
                    text.last_tick_ms = now;
                    continue;
                }

                // Native `0x46BEB0:243`: skip mode stops any currently playing dialogue voice.
                if params.skip != 0 && text.voice_audio_active && audio.is_playing(text.sound_id())
                {
                    audio.set_playback(text.sound_id(), Playback::Stopped);
                }

                let dt_raw = now.saturating_sub(text.last_tick_ms);
                let dt_scaled = (dt_raw as f64) * params.play_speed_mult.max(0.1);
                text.last_tick_ms = now;

                let auto_active = params.text_auto && !params.text_auto_lock;
                let mut run_slots = true;

                // Drain pending wait delay (`<wait>`, `.`, `,`, or auto-mode character delay).
                if text.pending_wait_ms > 0 {
                    if text.waiting_state == 2 && !auto_active {
                        // Auto mode was toggled OFF during its countdown -> disarm and show icon.
                        text.pending_wait_ms = 0;
                        text.auto_timer_armed = false;
                    } else if params.skip != 0
                        || text.flush_requested
                        || (text.waiting_state != 0 && text.advance_requested)
                    {
                        text.pending_wait_ms = 0;
                    } else {
                        text.reveal_accum_ms += dt_scaled;
                        let sub = text.reveal_accum_ms.floor() as u64;
                        text.reveal_accum_ms -= sub as f64;
                        if sub >= text.pending_wait_ms {
                            text.pending_wait_ms = 0;
                        } else {
                            text.pending_wait_ms -= sub;
                            if text.waiting_state == 2 {
                                clear_icon = true;
                            }
                            run_slots = false;
                        }
                    }
                } else {
                    text.reveal_accum_ms += dt_scaled;
                }

                // Step through slots until we pause (interval / wait / input / inline) or finish.
                for _ in 0..=MAX_TEXT_SLOTS {
                    if !run_slots {
                        break;
                    }
                    if text.slot_index >= text.slots.len() {
                        text.finished = true;
                        text.flush_requested = false;
                        text.advance_requested = false;
                        text.auto_timer_armed = false;
                        clear_icon = true;
                        break;
                    }

                    // 1. Read-text checkpoint (`0x45DB10`): may cancel skip on unread lines!
                    if !text.slot_read_checked {
                        text.slot_read_checked = true;
                        if let Some(off) = text.slots[text.slot_index].read_offset {
                            let still_skip = check_read(text.source_file(), off);
                            if !still_skip && params.skip != 0 {
                                params.skip = 0;
                            }
                        }
                    }

                    // 2. If paused in input-wait state 2 (waiting for click/confirm/auto):
                    if text.waiting_state == 2 {
                        let skip_advance = params.skip != 0;
                        let click_advance = text.advance_requested;
                        let mut auto_advance = false;

                        if !skip_advance && !click_advance {
                            if auto_active {
                                // Native `0x46BEB0:146-152`: enabling auto while already sitting at
                                // `<k>` hides the icon and starts the character countdown timer
                                // instead of advancing in 0 ms.
                                if !text.auto_timer_armed {
                                    let per_char = params.auto_wait_per_character.max(1) as u64;
                                    let delay = per_char.saturating_mul(u64::from(
                                        text.prompt_revealed_chars.max(1),
                                    ));
                                    text.auto_timer_armed = true;
                                    text.pending_wait_ms = delay;
                                    text.reveal_accum_ms = 0.0;
                                    clear_icon = true;
                                    break;
                                }
                                // Countdown finished (`pending_wait_ms == 0`): also wait for voice
                                // EOF if `!auto_text_break_voice` (`max(char_delay, voice_rem)`).
                                let voice_still_playing = !params.auto_text_break_voice
                                    && text.voice_audio_active
                                    && audio.is_playing(text.sound_id());
                                if voice_still_playing {
                                    clear_icon = true;
                                    break;
                                }
                                auto_advance = true;
                            } else {
                                text.auto_timer_armed = false;
                                if text.icon_enabled {
                                    let kind = text.slots[text.slot_index].input_wait_kind;
                                    let (ix, iy) = compute_icon_pos(
                                        text.node.x,
                                        text.node.y,
                                        text.last_glyph_pos,
                                        params.icon_pos_x,
                                        params.icon_pos_y,
                                    );
                                    set_icon = Some(ActiveTextIcon {
                                        owner: id,
                                        kind,
                                        x: ix,
                                        y: iy,
                                        started_at: now,
                                    });
                                }
                                break;
                            }
                        }

                        // Advance past the prompt!
                        text.waiting_state = 0;
                        text.advance_requested = false;
                        text.flush_requested = false;
                        text.auto_timer_armed = false;
                        text.prompt_revealed_chars = 0;
                        clear_icon = true;
                        let break_voice = if skip_advance {
                            true
                        } else if click_advance {
                            params.click_break_voice
                        } else if auto_advance {
                            params.auto_text_break_voice
                        } else {
                            false
                        };
                        if break_voice && text.voice_audio_active {
                            audio.set_playback(text.sound_id(), Playback::Stopped);
                        }
                        events.push(TextEvent::ClearTextErase);
                        if text.slots[text.slot_index].page_clear {
                            text.clear_surface_pixels();
                            text.revealed_chars = 0;
                            text.last_glyph_pos = (0, 0);
                        }
                        text.slot_index += 1;
                        text.slot_read_checked = false;
                        text.slot_header_applied = false;
                        text.reveal_accum_ms = 0.0;
                        continue;
                    }

                    // 3. Apply per-slot non-glyph header actions once (backlog newline, page clear, interval, wait, voice).
                    if !text.slot_header_applied {
                        text.slot_header_applied = true;
                        if text.slots[text.slot_index].page_clear
                            && text.slots[text.slot_index].input_wait_kind == 0
                        {
                            text.clear_surface_pixels();
                            text.revealed_chars = 0;
                            text.prompt_revealed_chars = 0;
                            text.last_glyph_pos = (0, 0);
                        }
                        let slot = &text.slots[text.slot_index];
                        if slot.backlog_newline && text.log_enabled {
                            events.push(TextEvent::BacklogNewline);
                        }
                        if let Some(ov) = slot.interval_override {
                            text.interval_override_ms = ov;
                        }
                        if let Some(voice) = slot.voice.clone() {
                            if text.log_enabled {
                                events.push(TextEvent::BacklogVoice {
                                    path: voice.src.clone(),
                                    class: voice.class.clone(),
                                });
                            }
                            // Stop any prior voice on this text object before switching speakers so
                            // `mode="off"` or muted speakers do not inherit the previous track.
                            if text.voice_audio_active {
                                audio.remove(text.sound_id());
                                text.voice_audio_active = false;
                            }
                            text.active_voice = Some(voice.clone());
                            if voice.should_play
                                && params.skip == 0
                                && self.config.is_voice_enabled(
                                    &voice.name,
                                    params.voice_enable_list,
                                    params.voice_enable_another,
                                )
                            {
                                if let Some(asset) = find_asset(&self.vfs, &voice.src)? {
                                    let sid = text.sound_id();
                                    let source = SoundSource {
                                        category: Category::Voice,
                                        asset: Some(asset),
                                    };
                                    if audio.create(sid, &source).is_ok() {
                                        audio.set_volume(sid, 1000);
                                        audio.set_loop(sid, false);
                                        audio.set_playback(sid, Playback::Playing);
                                        text.voice_audio_active = true;
                                    }
                                }
                            }
                        }
                        if slot.wait_ms > 0 && params.skip == 0 && !text.flush_requested {
                            text.pending_wait_ms = slot.wait_ms as u64;
                            text.reveal_accum_ms = 0.0;
                            break;
                        }
                    }

                    // 4. Input wait (`<k>` or blank line).
                    let input_wait_kind = text.slots[text.slot_index].input_wait_kind;
                    if input_wait_kind != 0 {
                        text.flush_requested = false;
                        if params.skip != 0 || text.advance_requested {
                            let break_voice = params.skip != 0 || params.click_break_voice;
                            text.waiting_state = 0;
                            text.advance_requested = false;
                            text.auto_timer_armed = false;
                            text.prompt_revealed_chars = 0;
                            clear_icon = true;
                            if break_voice && text.voice_audio_active {
                                audio.set_playback(text.sound_id(), Playback::Stopped);
                            }
                            events.push(TextEvent::ClearTextErase);
                            if text.slots[text.slot_index].page_clear {
                                text.clear_surface_pixels();
                                text.revealed_chars = 0;
                                text.last_glyph_pos = (0, 0);
                            }
                            text.slot_index += 1;
                            text.slot_read_checked = false;
                            text.slot_header_applied = false;
                            text.reveal_accum_ms = 0.0;
                            continue;
                        }
                        if auto_active {
                            // Native `0x46BEB0:88-128`: start `max(1, auto_wait_per_character) *
                            // prompt_revealed_chars` timer immediately in parallel with any playing
                            // voice, then wait for voice EOF if `!auto_text_break_voice`.
                            let per_char = params.auto_wait_per_character.max(1) as u64;
                            let delay = per_char
                                .saturating_mul(u64::from(text.prompt_revealed_chars.max(1)));
                            text.waiting_state = 2;
                            text.auto_timer_armed = true;
                            text.pending_wait_ms = delay;
                            text.reveal_accum_ms = 0.0;
                            clear_icon = true;
                            break;
                        }
                        // Normal interactive mode: enter state 2 and show line/page icon.
                        text.waiting_state = 2;
                        text.auto_timer_armed = false;
                        if text.icon_enabled {
                            let (ix, iy) = compute_icon_pos(
                                text.node.x,
                                text.node.y,
                                text.last_glyph_pos,
                                params.icon_pos_x,
                                params.icon_pos_y,
                            );
                            set_icon = Some(ActiveTextIcon {
                                owner: id,
                                kind: input_wait_kind,
                                x: ix,
                                y: iy,
                                started_at: now,
                            });
                        }
                        break;
                    }

                    // 5. Inline `{ ... }` script block (`0x46F720`).
                    if let Some(body_offset) = text.slots[text.slot_index].inline_body {
                        text.active_inline = Some(body_offset);
                        text.flush_requested = false;
                        events.push(TextEvent::SpawnInline {
                            text_id: id,
                            source_slot: text.source_slot,
                            source_file: text.source_file().map(Vec::from),
                            body_offset,
                        });
                        break;
                    }

                    // 6. Glyph reveal (`0x46F440` + `0x46F540`).
                    let has_glyph = text.slots[text.slot_index].glyph.is_some();
                    if has_glyph {
                        let eff = text.effective_char_interval_ms(&params);
                        let instant = params.skip != 0
                            || text.push_text
                            || text.flush_requested
                            || eff <= 0.0;
                        if !instant {
                            if text.reveal_accum_ms < eff {
                                break;
                            }
                            text.reveal_accum_ms -= eff;
                        }

                        let slot = &text.slots[text.slot_index];
                        for ruby in &slot.ruby {
                            blit_glyph(&mut text.surface, ruby.x, ruby.y, &ruby.glyph);
                            if let Some(orig) = &mut text.original_surface {
                                blit_glyph(orig, ruby.x, ruby.y, &ruby.glyph);
                            }
                        }
                        if let Some(glyph) = &slot.glyph {
                            blit_glyph(&mut text.surface, slot.x, slot.y, glyph);
                            if let Some(orig) = &mut text.original_surface {
                                blit_glyph(orig, slot.x, slot.y, glyph);
                            }
                            text.last_glyph_pos = (slot.x.saturating_add(glyph.cell_inc_x), slot.y);
                        }
                        if text.log_enabled {
                            if let Some(code) = slot.code {
                                events.push(TextEvent::BacklogChar(code));
                            }
                        }
                        text.revealed_chars = text.revealed_chars.saturating_add(1);
                        text.prompt_revealed_chars = text.prompt_revealed_chars.saturating_add(1);
                    }

                    text.slot_index += 1;
                    text.slot_read_checked = false;
                    text.slot_header_applied = false;
                }
            }

            if clear_icon && self.text_icon.is_some_and(|ic| ic.owner == id) {
                self.text_icon = None;
            } else if let Some(icon) = set_icon {
                let keep_start = self
                    .text_icon
                    .filter(|prev| prev.owner == id && prev.kind == icon.kind)
                    .map(|prev| prev.started_at);
                self.text_icon = Some(ActiveTextIcon {
                    started_at: keep_start.unwrap_or(icon.started_at),
                    ..icon
                });
            }
        }

        Ok(events)
    }
}

fn compute_icon_pos(
    node_x: i32,
    node_y: i32,
    last_glyph_pos: (i32, i32),
    override_x: i32,
    override_y: i32,
) -> (i32, i32) {
    if override_x == ICON_FOLLOW_GLYPH || override_y == ICON_FOLLOW_GLYPH {
        (
            node_x.saturating_add(last_glyph_pos.0),
            node_y.saturating_add(last_glyph_pos.1),
        )
    } else {
        (override_x, override_y)
    }
}

/// Load animated line/page icon PNG frames matching native `0x46A040`.
pub(crate) fn load_icon_frames(
    vfs: &crate::vfs::Vfs,
    spec: Option<&crate::config::IconSpec>,
) -> Vec<ImageSurface> {
    let Some(spec) = spec else {
        return Vec::new();
    };
    let mut frames = Vec::with_capacity(spec.count);
    for i in 0..=spec.count {
        if frames.len() >= spec.count {
            break;
        }
        let path = spec.format_frame(i);
        if let Ok(Some(asset)) = vfs.find(&path) {
            if let Ok(bytes) = asset.read_all() {
                if let Ok(Some(surface)) = crate::image::decode_image(&bytes) {
                    frames.push(surface);
                }
            }
        }
    }
    frames
}
