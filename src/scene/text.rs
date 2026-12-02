//! Dialogue & text layout/reveal engine (`SetFont`, `LoadText`, `CreateText`, `WaitText`).
//!
//! Mirrors native `0x40F5B0`, `0x409830`, `0x40B9C0`, `0x46A9D0`, `0x46B070`, `0x46CAB0`,
//! `0x46CF10`, `0x46D880`, `0x46BEB0`, `0x46F440`, `0x46F540`, `0x46F720`, `0x43BB40`,
//! `0x43BCA0`, and `0x443CC0`.

use super::color::read_color;
use super::{
    decimal, exact_target, integer_token, sprite_position, Kind, Node, Object, ObjectId, Scene,
    SceneScope,
};
use crate::config::SystemConfig;
use crate::font::{allocate_text_surface, blit_glyph, FontEngine, FontStyle, RasterizedGlyph};
use crate::image::ImageSurface;
use crate::script::source::closing_brace;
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
        /// Post-`<VALUE>` raw markup bytes of the `[textNNN]` span.
        raw_bytes: Vec<u8>,
        file_base_offset: usize,
        box_w: i32,
        box_h: i32,
        x_spacing: i32,
        y_spacing: i32,
        initial_style: FontStyle,
    },
    CreateText {
        /// Post-`<VALUE>` raw markup bytes.
        raw_bytes: Vec<u8>,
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
    pub surface: ImageSurface,
    pub slots: Vec<TextSlot>,
    /// Next slot index to reveal (`0..=slots.len()`).
    pub slot_index: usize,
    /// Number of occupied glyph slots (returned by `Strlen`, `0x43A2B0`).
    pub glyph_count: usize,
    /// `0` = running, `1` = entering input wait, `2` = waiting for click/confirm.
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
    /// Characters revealed since the last page clear (used by auto mode wait calculation).
    pub revealed_chars: u32,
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

    pub fn is_busy(&self) -> bool {
        !self.finished && !self.node.erased
    }

    pub fn is_waiting_for_input(&self) -> bool {
        !self.finished && !self.node.erased && self.waiting_state == 2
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
        voice.class.windows(filter.len()).any(|w| w == filter)
    }

    /// Reset surface pixels and replay revealed glyphs up to `self.slot_index` (for snapshot restore).
    pub(crate) fn rebuild_surface_up_to_slot(&mut self) {
        self.surface.pixels.fill(0);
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
        if self.pending_wait_ms > 0 {
            if params.skip != 0 {
                return Some(now);
            }
            // If sitting in state 2 with auto mode disabled, wait indefinitely for click.
            if self.waiting_state == 2 && !(params.text_auto && !params.text_auto_lock) {
                return None;
            }
            let mult = params.play_speed_mult.max(0.1);
            let wait_scaled = ((self.pending_wait_ms as f64) / mult).ceil().max(1.0) as u64;
            return Some(self.last_tick_ms.saturating_add(wait_scaled).max(now));
        }
        if self.waiting_state == 2 {
            if params.skip != 0 {
                return Some(now);
            }
            if params.text_auto && !params.text_auto_lock {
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
        // Auto mode waiting for voice end before advancing past a prompt.
        if self.waiting_state == 1
            && params.text_auto
            && !params.text_auto_lock
            && !params.auto_text_break_voice
            && self.voice_audio_active
            && audio.is_playing(self.sound_id())
        {
            return audio
                .time_until_eof_ms(self.sound_id())
                .map(|rem| now.saturating_add(rem.max(1)))
                .or(Some(now.saturating_add(16)));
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

/// Expand `<VALUE name="var">` tags up front using `resolve_var`, preserving all other bytes.
pub(crate) fn expand_value_tags(
    raw: &[u8],
    resolve_var: &dyn Fn(&[u8]) -> Option<Vec<u8>>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut p = 0;
    let mut literal_pre = false;
    while p < raw.len() {
        if raw[p] == b'<' {
            if let Some(close_rel) = raw[p..].iter().position(|&b| b == b'>') {
                let tag = &raw[p + 1..p + close_rel];
                let tag_trim = tag.trim_ascii();
                if tag_trim.eq_ignore_ascii_case(b"PRE") {
                    literal_pre = true;
                } else if tag_trim.eq_ignore_ascii_case(b"/PRE") {
                    literal_pre = false;
                } else if !literal_pre
                    && tag_trim.len() >= 5
                    && tag_trim[..5].eq_ignore_ascii_case(b"VALUE")
                {
                    if let Some(var_name) = parse_tag_attr(tag_trim, b"name") {
                        if let Some(val) = resolve_var(&var_name) {
                            out.extend_from_slice(&val);
                        }
                    }
                    p += close_rel + 1;
                    continue;
                }
            }
        }
        let len = guest_char_width(raw, p);
        out.extend_from_slice(&raw[p..p + len]);
        p += len;
    }
    out
}

/// Measured layout output from `layout_text`.
pub(crate) struct LayoutResult {
    pub slots: Vec<TextSlot>,
    pub glyph_count: usize,
    pub measured_width: i32,
    pub measured_height: i32,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_text(
    raw: &[u8],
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

    let has_ruby = contains_ascii_ci(raw, b"<ruby");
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
    let mut literal_pre = false;
    let mut suppress_next_newline = false;
    let mut suppress_page_clear = false;
    let mut just_ended_line = false;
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
    // Skip leading blank lines in LoadText blocks (immediately after `[textNNN]\r\n`).
    if is_load_text {
        while p < raw.len() && matches!(raw[p], b'\r' | b'\n') {
            p += 1;
        }
    }

    while p < raw.len() {
        // 1. Comments inside `<PRE>` (outside literal `<PRE>` tag mode).
        if is_load_text && !literal_pre && raw[p] == b'/' {
            if raw.get(p + 1) == Some(&b'/') {
                p += 2;
                while p < raw.len() && raw[p] != b'\n' {
                    p += 1;
                }
                if raw.get(p) == Some(&b'\n') {
                    p += 1;
                }
                continue;
            }
            if raw.get(p + 1) == Some(&b'*') {
                p += 2;
                while p + 1 < raw.len() && !(raw[p] == b'*' && raw[p + 1] == b'/') {
                    p += 1;
                }
                p = (p + 2).min(raw.len());
                p = skip_one_newline(raw, p);
                continue;
            }
        }

        // 2. Inline `{ ... }` script block in `LoadText` (merging directly adjacent `{...}\r\n{...}`
        //    to match `index.rs::inline`).
        if is_load_text && !literal_pre && raw[p] == b'{' {
            let body_off = file_base_offset + p + 1;
            let mut open = p;
            let close = loop {
                let c = closing_brace(raw, open).unwrap_or(raw.len().saturating_sub(1));
                let mut next = c + 1;
                while matches!(raw.get(next), Some(b'\r' | b'\n')) {
                    next += 1;
                }
                if raw.get(next) == Some(&b'{') {
                    open = next;
                } else {
                    break c;
                }
            };
            let next_p = skip_one_newline(raw, (close + 1).min(raw.len()));
            if current.inline_body.is_some() || current.input_wait_kind != 0 {
                push_slot(&mut slots, &mut current);
            }
            current.inline_body = Some(body_off);
            current.read_offset = Some(file_base_offset + close);
            push_slot(&mut slots, &mut current);
            just_ended_line = false;
            p = next_p;
            continue;
        }

        // 3. Newlines (CR / LF).
        if raw[p] == b'\r' || raw[p] == b'\n' {
            let next_p = skip_one_newline(raw, p);
            if suppress_next_newline {
                suppress_next_newline = false;
                p = next_p;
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
                p = next_p;
                continue;
            }

            if just_ended_line {
                // Blank line -> paragraph / page break prompt (`0x46B070`!).
                just_ended_line = false;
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
                    current.read_offset = Some(file_base_offset + p);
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
                p = next_p;
                while p < raw.len() && matches!(raw[p], b'\r' | b'\n') {
                    p += 1;
                }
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
            if current.backlog_newline {
                push_slot(&mut slots, &mut current);
            }
            current.backlog_newline = true;
            if box_h > 0 && pen_y >= box_h {
                // Native `0x46B070` line 321: box height overflow sets page_clear ONLY (no input wait)
                // and wraps `pen_y` back to the top of the box.
                current.page_clear = !suppress_page_clear;
                pen_y = ruby_height_for(style.size);
                page_start_slot = slots.len();
                line_start_slot = slots.len();
                suppress_page_clear = false;
            }
            p = next_p;
            continue;
        }

        // 4. Tags (`<...>`).
        if raw[p] == b'<' {
            // Check literal `<PRE>` exit first.
            if literal_pre {
                if let Some(close_rel) = raw[p..].iter().position(|&b| b == b'>') {
                    let tag = raw[p + 1..p + close_rel].trim_ascii();
                    if tag.eq_ignore_ascii_case(b"/PRE") {
                        literal_pre = false;
                        p += close_rel + 1;
                        continue;
                    }
                }
            } else {
                // Handle `<<voice ...>` typo (seen in `ch07_146`): treat the first `<` as literal
                // and let the next iteration parse `<voice ...>`.
                let double_lt_voice = raw
                    .get(p + 1..p + 7)
                    .is_some_and(|s| s.eq_ignore_ascii_case(b"<voice"));
                if !double_lt_voice {
                    if let Some(close_rel) = raw[p..].iter().position(|&b| b == b'>') {
                        let tag = raw[p + 1..p + close_rel].trim_ascii();
                        let after_tag = p + close_rel + 1;

                        if tag == b"!" {
                            let skipped = skip_one_newline(raw, after_tag);
                            if skipped == after_tag {
                                suppress_next_newline = true;
                            }
                            p = skipped;
                            continue;
                        }
                        if tag == b"?" {
                            suppress_page_clear = true;
                            // If followed by a single newline (not a blank line), stay on same line.
                            let n1 = skip_one_newline(raw, after_tag);
                            if n1 > after_tag
                                && !raw.get(n1).is_some_and(|&b| b == b'\r' || b == b'\n')
                            {
                                p = n1;
                            } else {
                                p = after_tag;
                            }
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
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"K") {
                            if current.input_wait_kind != 0 || current.inline_body.is_some() {
                                push_slot(&mut slots, &mut current);
                            }
                            current.input_wait_kind = 1; // line icon
                            current.page_clear = false;
                            current.read_offset = Some(file_base_offset + p);
                            push_slot(&mut slots, &mut current);
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"PRE") {
                            literal_pre = true;
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"CENTER") {
                            center_mode = true;
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"/CENTER") {
                            center_line(&mut slots, line_start_slot, box_w);
                            center_mode = false;
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"MIDDLE") {
                            middle_mode = true;
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"/MIDDLE") {
                            middle_page(&mut slots, page_start_slot, box_h, pen_y + line_h);
                            middle_mode = false;
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"I") {
                            style.italic = true;
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"/I") {
                            style.italic = false;
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"U") {
                            style.underline = true;
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"/U") {
                            style.underline = false;
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"S") {
                            style.strikeout = true;
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"/S") {
                            style.strikeout = false;
                            p = after_tag;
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
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"/FONT") {
                            if let Some(prev) = font_stack.pop() {
                                style = prev;
                            }
                            p = after_tag;
                            continue;
                        }
                        if tag.len() >= 4 && tag[..4].eq_ignore_ascii_case(b"WAIT") {
                            if let Some(t) = parse_tag_attr(&tag[4..], b"time") {
                                let ms = decimal(&t).max(0);
                                current.wait_ms = current.wait_ms.saturating_add(ms);
                            }
                            p = after_tag;
                            continue;
                        }
                        if tag.len() >= 8 && tag[..8].eq_ignore_ascii_case(b"INTERVAL") {
                            if let Some(t) = parse_tag_attr(&tag[8..], b"time") {
                                let ms = decimal(&t).max(0);
                                current.interval_override = Some(ms);
                            }
                            p = after_tag;
                            continue;
                        }
                        if tag.eq_ignore_ascii_case(b"/INTERVAL") {
                            current.interval_override = Some(0);
                            p = after_tag;
                            continue;
                        }
                        if tag.len() >= 4 && tag[..4].eq_ignore_ascii_case(b"RUBY") {
                            if let Some(text) = parse_tag_attr(&tag[4..], b"text") {
                                ruby_text = Some(text);
                                ruby_span_start_slot = slots.len();
                                ruby_span_x0 = pen_x;
                                ruby_span_y = pen_y;
                            }
                            p = after_tag;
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
                            }
                            p = after_tag;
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
                            p = skip_one_newline(raw, after_tag);
                            continue;
                        }
                    }
                }
            }
        }

        // 5. Escapes (`&.`, `&,`, `\x`) and normal CP932 characters.
        just_ended_line = false;
        let mut post_wait_ms = 0i32;
        let code: u16;
        if !literal_pre && raw[p] == b'&' && matches!(raw.get(p + 1), Some(b'.' | b',')) {
            code = u16::from(raw[p + 1]);
            p += 2;
        } else if !literal_pre && raw[p] == b'\\' && p + 1 < raw.len() {
            p += 1;
            let len = guest_char_width(raw, p);
            code = bytes_to_code(&raw[p..p + len]);
            p += len;
        } else {
            let len = guest_char_width(raw, p);
            code = bytes_to_code(&raw[p..p + len]);
            if !literal_pre {
                if code == u16::from(b'.') {
                    post_wait_ms = 100;
                } else if code == u16::from(b',') {
                    post_wait_ms = 500;
                }
            }
            p += len;
        }

        let glyph = engine.rasterize(&style, code);
        let advance = glyph.cell_inc_x.saturating_add(x_spacing);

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
                        max_x = max_x.max(pen_x);
                        max_y = max_y.max(pen_y.saturating_add(line_h));
                    }
                }
            }
        }

        line_h = line_h.max(glyph.line_height);
        current.code = Some(code);
        current.style = Some(style.clone());
        current.x = pen_x;
        current.y = pen_y;
        current.glyph = Some(Rc::clone(&glyph));
        push_slot(&mut slots, &mut current);
        glyph_count += 1;

        pen_x = pen_x.saturating_add(advance);
        max_x = max_x.max(pen_x);
        max_y = max_y.max(pen_y.saturating_add(line_h));

        if post_wait_ms > 0 {
            current.wait_ms = current.wait_ms.saturating_add(post_wait_ms);
        }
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
        if let Some(text) = self.text_in(scope.manager, &qualified) {
            if text.matches_voice_class(class) {
                return audio.amplitude(text.sound_id());
            }
            return 0;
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
        exact_target(name)?;
        if !self.can_create(scope.manager, name) {
            return Ok(());
        }

        let auto_w = w_tok.eq_ignore_ascii_case(b"auto");
        let auto_h = h_tok.eq_ignore_ascii_case(b"auto");
        let req_w = if auto_w { 0 } else { decimal(w_tok) };
        let req_h = if auto_h { 0 } else { decimal(h_tok) };
        if (!auto_w && req_w <= 0) || (!auto_h && req_h <= 0) {
            return Ok(());
        }

        let expanded = expand_value_tags(raw_text, resolve_var);
        let initial_style = self.active_font.clone();
        let x_sp = self.config.margin_line;
        let y_sp = self.config.margin_row;

        // First layout pass measures bounds when `Auto` is requested (`0x46CAB0`).
        let layout_w = if auto_w { 0 } else { req_w };
        let layout_h = if auto_h { 0 } else { req_h };
        let layout = layout_text(
            &expanded,
            0,
            layout_w,
            layout_h,
            x_sp,
            y_sp,
            &initial_style,
            false,
            &self.config,
            &mut self.font_engine,
        );

        // Native `0x409830` adds +32 px padding to auto-sized dimensions.
        let surf_w = if auto_w {
            layout.measured_width.saturating_add(32).max(1)
        } else {
            req_w
        };
        let surf_h = if auto_h {
            layout.measured_height.saturating_add(32).max(1)
        } else {
            req_h
        };

        // Re-layout if `<CENTER>`/`<MIDDLE>` needs final box dimensions.
        let layout = if (auto_w || auto_h)
            && (contains_ascii_ci(&expanded, b"<center")
                || contains_ascii_ci(&expanded, b"<middle"))
        {
            layout_text(
                &expanded,
                0,
                surf_w,
                surf_h,
                x_sp,
                y_sp,
                &initial_style,
                false,
                &self.config,
                &mut self.font_engine,
            )
        } else {
            layout
        };

        let parent_origin = super::node::parent(name)
            .and_then(|p| self.node_at(scope.manager, p))
            .map(|n| (n.x, n.y));
        let Some((x, y)) = self.resolve_position(x_tok, y_tok, surf_w, surf_h, parent_origin)?
        else {
            self.remove_at(scope.manager, name, audio);
            return Ok(());
        };
        let surface = allocate_text_surface(surf_w, surf_h)?;
        let now = self.now;
        let finished = layout.slots.is_empty();
        let priority = decimal(priority_tok);
        let source = TextSource::CreateText {
            raw_bytes: expanded,
            box_w: surf_w,
            box_h: surf_h,
            auto_w,
            auto_h,
            initial_style,
        };

        self.insert_object(
            scope.manager,
            name,
            Kind::Text,
            priority,
            x,
            y,
            audio,
            |node| {
                Object::Text(Box::new(Text {
                    node,
                    source,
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
        let full_name = super::node::join(&qualified_box, text_id);
        exact_target(&full_name)?;
        if !self.can_create(scope.manager, &full_name) {
            return Ok(());
        }

        // Inherit parent window's priority and initial `(x, y)` (`0x434580` + `0x447830` "@0").
        let (parent_priority, parent_x, parent_y) = self
            .node_at(scope.manager, &qualified_box)
            .map_or((0, 0, 0), |p| (p.priority, p.x, p.y));

        let expanded = expand_value_tags(raw_bytes, resolve_var);
        let initial_style = self.active_font.clone();
        let layout = layout_text(
            &expanded,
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

        let surf_w = box_w.max(layout.measured_width).max(1);
        let surf_h = box_h.max(layout.measured_height).max(1);
        let surface = allocate_text_surface(surf_w, surf_h)?;
        let now = self.now;
        let finished = layout.slots.is_empty();
        let source = TextSource::LoadText {
            frame_name: frame_name.to_vec(),
            box_name: box_name.to_vec(),
            text_id: text_id.to_vec(),
            raw_bytes: expanded,
            file_base_offset,
            box_w,
            box_h,
            x_spacing,
            y_spacing,
            initial_style,
        };

        self.insert_object(
            scope.manager,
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
                }))
            },
        );
        // Native `0x40B9C0` automatically binds alias `<text_id>` so `@text001` targets it.
        self.set_alias(scope, &full_name, Some(text_id))?;
        Ok(())
    }

    fn resolve_position(
        &self,
        x_tok: &[u8],
        y_tok: &[u8],
        width: i32,
        height: i32,
        parent_origin: Option<(i32, i32)>,
    ) -> Result<Option<(i32, i32)>> {
        let Some((mut x, mut y)) = sprite_position(x_tok, y_tok, width, height)? else {
            return Ok(None);
        };
        if let Some((px, py)) = parent_origin {
            if x_tok.starts_with(b"@") {
                x = px.saturating_add(x);
            }
            if y_tok.starts_with(b"@") {
                y = py.saturating_add(y);
            }
        }
        Ok(Some((x, y)))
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
        check_read: &mut dyn FnMut(usize) -> bool,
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

                let dt_raw = now.saturating_sub(text.last_tick_ms);
                let dt_scaled = (dt_raw as f64) * params.play_speed_mult.max(0.1);
                text.last_tick_ms = now;

                // Drain pending wait delay (`<wait>`, `.`, `,`, or auto-mode delay).
                if text.pending_wait_ms > 0 {
                    if params.skip != 0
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
                            continue;
                        }
                    }
                } else {
                    text.reveal_accum_ms += dt_scaled;
                }

                // Step through slots until we pause (interval / wait / input / inline) or finish.
                for _ in 0..=MAX_TEXT_SLOTS {
                    if text.slot_index >= text.slots.len() {
                        text.finished = true;
                        text.flush_requested = false;
                        text.advance_requested = false;
                        clear_icon = true;
                        break;
                    }

                    // 1. Read-text checkpoint (`0x45DB10`): may cancel skip on unread lines!
                    if !text.slot_read_checked {
                        text.slot_read_checked = true;
                        if let Some(off) = text.slots[text.slot_index].read_offset {
                            let still_skip = check_read(off);
                            if !still_skip && params.skip != 0 {
                                params.skip = 0;
                            }
                        }
                    }

                    // 2. If paused in input-wait state 2 (waiting for click/confirm):
                    if text.waiting_state == 2 {
                        let auto_ready = params.text_auto
                            && !params.text_auto_lock
                            && (params.auto_text_break_voice
                                || !text.voice_audio_active
                                || !audio.is_playing(text.sound_id()));
                        let advance_now = text.advance_requested || params.skip != 0 || auto_ready;
                        if !advance_now {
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

                        // Advance past the prompt!
                        text.waiting_state = 0;
                        text.advance_requested = false;
                        text.flush_requested = false;
                        clear_icon = true;
                        if params.click_break_voice && text.voice_audio_active {
                            audio.set_playback(text.sound_id(), Playback::Stopped);
                        }
                        events.push(TextEvent::ClearTextErase);
                        if text.slots[text.slot_index].page_clear {
                            text.surface.pixels.fill(0);
                            text.surface.mark_dirty();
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
                        let slot = &text.slots[text.slot_index];
                        if slot.page_clear && slot.input_wait_kind == 0 {
                            text.surface.pixels.fill(0);
                            text.surface.mark_dirty();
                            text.revealed_chars = 0;
                            text.last_glyph_pos = (0, 0);
                        }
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
                            text.waiting_state = 0;
                            text.advance_requested = false;
                            clear_icon = true;
                            if params.click_break_voice && text.voice_audio_active {
                                audio.set_playback(text.sound_id(), Playback::Stopped);
                            }
                            events.push(TextEvent::ClearTextErase);
                            if text.slots[text.slot_index].page_clear {
                                text.surface.pixels.fill(0);
                                text.surface.mark_dirty();
                                text.revealed_chars = 0;
                                text.last_glyph_pos = (0, 0);
                            }
                            text.slot_index += 1;
                            text.slot_read_checked = false;
                            text.slot_header_applied = false;
                            text.reveal_accum_ms = 0.0;
                            continue;
                        }
                        if params.text_auto && !params.text_auto_lock {
                            // Auto mode: wait for active voice if `!auto_text_break_voice`, then
                            // wait `max(1, auto_wait_per_character) * revealed_chars` ms!
                            if !params.auto_text_break_voice
                                && text.voice_audio_active
                                && audio.is_playing(text.sound_id())
                            {
                                text.waiting_state = 1;
                                break;
                            }
                            let per_char = params.auto_wait_per_character.max(1) as u64;
                            let delay =
                                per_char.saturating_mul(u64::from(text.revealed_chars.max(1)));
                            text.waiting_state = 2;
                            text.pending_wait_ms = delay;
                            text.reveal_accum_ms = 0.0;
                            break;
                        }
                        // Normal interactive mode: enter state 2 and show line/page icon.
                        text.waiting_state = 2;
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
                        }
                        if let Some(glyph) = &slot.glyph {
                            blit_glyph(&mut text.surface, slot.x, slot.y, glyph);
                            text.last_glyph_pos = (slot.x.saturating_add(glyph.cell_inc_x), slot.y);
                        }
                        if text.log_enabled {
                            if let Some(code) = slot.code {
                                events.push(TextEvent::BacklogChar(code));
                            }
                        }
                        text.revealed_chars = text.revealed_chars.saturating_add(1);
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
