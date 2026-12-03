mod layout;
mod markup;
mod reveal;

pub(crate) use layout::{layout_create_text, layout_text, load_text_surface_size};
pub(crate) use markup::{parse_set_font, resolve_value_tags};

use super::effects::{
    apply_filter_op, apply_filter_sequence, apply_shade_pixels, apply_tone_pixels, FilterOp,
    ShadeLevel, ToneKind,
};
use super::{decimal, sprite_position, Kind, Node, Object, ObjectId, Scene, SceneScope};
use crate::config::contains_cp932_subslice;
use crate::font::{allocate_text_surface, blit_glyph, FontStyle, RasterizedGlyph};
use crate::image::ImageSurface;
use crate::sound::{AudioBackend, SoundId};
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

/// Runtime parameters forwarded from `Vm::system` into `Scene::advance_texts`.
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
    LastTextClear,
    LastTextChar(u16),
    ClearTextErase,
}

/// Live dialogue or free-standing text drawable (`LoadText` / `CreateText`).
pub struct Text {
    pub(crate) node: Node,
    pub(crate) sound_id: SoundId,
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
    /// Whether a voice audio track is currently attached to `self.sound_id`.
    pub voice_audio_active: bool,
    /// True while this text's live voice track is paused by overlay mode `400` (`0x43A640`).
    pub(crate) voice_menu_suspended: bool,
    /// True once the current page's `$SYSTEM_last_text` string was pushed (`*(text + 24)` in `0x46BEB0`).
    pub(crate) page_last_text_captured: bool,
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
        self.sound_id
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

    pub(super) fn clear_surface_pixels(&mut self) {
        self.surface.pixels.fill(0);
        self.surface.mark_dirty();
        if let Some(orig) = &mut self.original_surface {
            orig.pixels.fill(0);
            orig.mark_dirty();
        }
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

    pub(super) fn effective_char_interval_ms(&self, params: &TextTickParams<'_>) -> f64 {
        if self.interval_override_ms > 0 {
            f64::from(self.interval_override_ms)
        } else {
            let base = params.text_interval.max(0) as f64;
            let speed = params.text_speed.max(0.0);
            base * speed
        }
    }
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
        let (layout, surf_w, surf_h) = {
            let mut engine = self.font_engine.borrow_mut();
            layout_create_text(
                raw_text,
                &value_expansions,
                req_w,
                req_h,
                auto_w,
                auto_h,
                &initial_style,
                &self.config,
                &mut engine,
            )
        };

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
                    sound_id: SoundId::next(),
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
                    voice_menu_suspended: false,
                    page_last_text_captured: false,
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
        let layout = {
            let mut engine = self.font_engine.borrow_mut();
            layout_text(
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
                &mut engine,
            )
        };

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
                    sound_id: SoundId::next(),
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
                    voice_menu_suspended: false,
                    page_last_text_captured: false,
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
        // Native `0x40B9C0` automatically binds alias `<text_id>` so `@text001` targets it.
        self.set_alias(
            SceneScope::new(target_manager, None),
            &full_name,
            Some(text_id),
        )?;
        Ok(())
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
