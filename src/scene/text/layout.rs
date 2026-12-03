use super::super::{decimal, integer_token};
use super::markup::{bytes_to_code, parse_tag_attr, parse_tag_color, skip_one_newline};
use super::{RubyGlyph, TextSlot, TextVoice, MAX_TEXT_SLOTS};
use crate::config::SystemConfig;
use crate::font::{FontEngine, FontStyle, DEFAULT_GDI_HEIGHT};
use crate::script::source::{closing_brace, comment};
use crate::vfs::guest_char_width;
use std::rc::Rc;

/// Native `0x46A9D0` (`CreateText`) hardcoded line step (`0x10`) and post-layout Y shift (`0x46b012`).
const CREATE_TEXT_Y_STEP: i32 = 16;
const CREATE_TEXT_Y_SHIFT: i32 = 16;

fn ruby_height_for(cfg: &SystemConfig, sz: i32) -> i32 {
    if cfg.ruby_rate <= 0.0 {
        10
    } else {
        let eff = if sz == 0 {
            DEFAULT_GDI_HEIGHT
        } else {
            sz.unsigned_abs().min(i32::MAX as u32) as i32
        };
        ((cfg.ruby_rate * eff as f32) as i32).max(1)
    }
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

/// Shared two-pass `CreateText` layout matching native `0x409830` + `0x46CAB0` (`Auto` `ruby_h` +
/// `+32 px` padding) + `0x46A9D0` (`0x46b012` `+16 px` vertical shift on emitted glyphs), used by
/// both live `CreateText` and portable `Snapshot` restore.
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
    // Native `0x46A9D0` / `0x46CAB0` advance X by `cell_inc_x` only (`x_spacing = 0`) and reset
    // `line_h` to hardcoded `16` (`0x10`) on each line.
    let x_sp = 0;
    let y_sp = CREATE_TEXT_Y_STEP;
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
    // Native `0x46CAB0` measures `Auto` height starting from `ruby_height_for(lfHeight)` and adds
    // `+32 px` padding (`0x46ced4` / `0x46cee0`). When `ruby_rate <= 0`, `layout_text` already
    // started at `10`, so only add `ruby_height_for` when `ruby_rate > 0`.
    let auto_ruby_h = if cfg.ruby_rate <= 0.0 {
        0
    } else {
        ruby_height_for(cfg, initial_style.size)
    };
    let surf_w = if auto_w {
        layout.measured_width.saturating_add(32).max(1)
    } else {
        req_w.max(1)
    };
    let surf_h = if auto_h {
        layout
            .measured_height
            .saturating_add(auto_ruby_h)
            .saturating_add(32)
            .max(1)
    } else {
        req_h.max(1)
    };
    let mut layout = if (auto_w || auto_h) && (layout.used_center || layout.used_middle) {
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
    // Native `0x46A9D0` (`0x46b007..0x46b02b`) shifts every emitted `CreateText` glyph down by
    // `+16 px` (`add [eax+0x10], 0x10`), aligning `extra_tips.nss` (`$txt_y = $y - 16`),
    // `sys_save.nss` / `sys_load.nss` box labels, and `ch01_002` `Middle` `Auto` monologues.
    if !layout.used_middle {
        for slot in &mut layout.slots {
            if slot.glyph.is_some() {
                slot.y = slot.y.saturating_add(CREATE_TEXT_Y_SHIFT);
            }
            for r in &mut slot.ruby {
                r.y = r.y.saturating_add(CREATE_TEXT_Y_SHIFT).max(0);
            }
        }
    } else {
        for slot in &mut layout.slots {
            for r in &mut slot.ruby {
                r.y = r.y.max(0);
            }
        }
    }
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

    // Native `0x46B070` (`LoadText`) calls `0x432810` before computing `ruby_height`, whereas
    // `0x46A9D0` (`CreateText`) computes `ruby_height` before `0x432810` (yielding `10` when
    // `ruby_rate <= 0`, `0` when `ruby_rate > 0`, followed by the `+16 px` shift at `0x46b012`).
    let start_y = if is_load_text {
        ruby_height_for(cfg, style.size)
    } else if cfg.ruby_rate <= 0.0 {
        10
    } else {
        0
    };

    let mut pen_x: i32 = 0;
    let mut pen_y: i32 = start_y;
    // Native `0x46B070` / `0x46CF10` initialize `line_step` (`v105`) to `y_spacing` (`a7`, e.g.
    // 28 px for 24 px font in `SetText`, 16 px in `CreateText`) and grow it only when a rendered
    // glyph's `tmHeight` (`glyph.line_height`) exceeds `line_h`.
    let base_y_step = y_spacing.max(0);
    let mut line_h: i32 = base_y_step;
    let step_for_line = |cur_h: i32, cur_style: &FontStyle, eng: &mut FontEngine| -> i32 {
        if cur_h > 0 {
            cur_h
        } else {
            eng.line_height(cur_style)
        }
    };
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

        // 2. Inline `{ ... }` script block in `LoadText`.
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
                pen_y = pen_y.saturating_add(step_for_line(line_h, &style, engine));
                max_y = max_y.max(pen_y);
                line_h = base_y_step;
                line_start_slot = slots.len();
                overflowed_kinsoku = false;
                just_pushed_k = false;
                advance(next_p, &mut p, &mut val_buf);
                continue;
            }

            if just_ended_line {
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
                    pen_y = ruby_height_for(cfg, style.size);
                    page_start_slot = slots.len();
                }
                suppress_page_clear = false;
                line_start_slot = slots.len();
                line_h = base_y_step;
                let mut skip_p = next_p;
                while skip_p < cur_raw.len() && matches!(cur_raw[skip_p], b'\r' | b'\n') {
                    skip_p += 1;
                }
                advance(skip_p, &mut p, &mut val_buf);
                continue;
            }

            if center_mode {
                center_line(&mut slots, line_start_slot, box_w);
            }
            let next_y = pen_y.saturating_add(step_for_line(line_h, &style, engine));
            max_y = max_y.max(next_y);
            pen_x = 0;
            pen_y = next_y;
            line_h = base_y_step;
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
                current.page_clear = !suppress_page_clear;
                pen_y = ruby_height_for(cfg, style.size);
                page_start_slot = slots.len();
                line_start_slot = slots.len();
                suppress_page_clear = false;
            }
            advance(next_p, &mut p, &mut val_buf);
            continue;
        }

        // 4. Tags (`<...>`).
        if cur_raw[cur_p] == b'<' {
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
                        pen_y = pen_y.saturating_add(step_for_line(line_h, &style, engine));
                        max_y = max_y.max(pen_y);
                        line_h = base_y_step;
                        overflowed_kinsoku = false;
                        just_pushed_k = false;
                        line_start_slot = slots.len();
                        if is_load_text {
                            current.backlog_newline = true;
                            if box_h > 0 && pen_y >= box_h {
                                current.page_clear = !suppress_page_clear;
                                pen_y = ruby_height_for(cfg, style.size);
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
                        current.backlog_newline = true;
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
                        let eff_h = step_for_line(line_h, &style, engine);
                        middle_page(
                            &mut slots,
                            page_start_slot,
                            box_h,
                            pen_y.saturating_add(eff_h),
                        );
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
                        let attr_slice = &tag[4..];
                        if let Some(face) = parse_tag_attr(attr_slice, b"face") {
                            if !face.is_empty() {
                                style.face = face;
                            }
                        }
                        if let Some(sz) = parse_tag_attr(attr_slice, b"size") {
                            if let Some(n) = integer_token(&sz) {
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
                                ruby_height_for(cfg, style.size),
                                is_load_text,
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
                        let next_p = skip_one_newline(cur_raw, after_tag);
                        advance(next_p, &mut p, &mut val_buf);
                        continue;
                    }
                }
            }
        }

        // 5. Invisible punctuation pauses (`.` = +100 ms, `,` = +500 ms outside `<PRE>`).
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
                pen_y = pen_y.saturating_add(step_for_line(line_h, &style, engine));
                max_y = max_y.max(pen_y);
                line_h = base_y_step;
                line_start_slot = prev_end_idx;
                overflowed_kinsoku = false;
                if is_load_text && box_h > 0 && pen_y >= box_h {
                    if pull_prev {
                        slots[prev_end_idx].page_clear = !suppress_page_clear;
                    } else {
                        current.page_clear = !suppress_page_clear;
                    }
                    pen_y = ruby_height_for(cfg, style.size);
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
    clamp_y: bool,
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
    let raw_ry = actual_base_y.saturating_sub(ruby_size);
    let ry = if clamp_y { raw_ry.max(0) } else { raw_ry };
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
    slots[anchor_idx].ruby.extend(placed);
}
