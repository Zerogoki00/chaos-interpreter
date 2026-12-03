use super::{ActiveTextIcon, TextEvent, TextTickParams, ICON_FOLLOW_GLYPH, MAX_TEXT_SLOTS};
use crate::font::blit_glyph;
use crate::scene::{Object, ObjectId, Scene};
use crate::sound::{find_asset, AudioBackend, Category, Playback, SoundSource};
use anyhow::Result;

impl Scene {
    /// Notify a `Text` object that its active inline `{...}` worker finished (`0x46BEB0`).
    pub(crate) fn complete_text_inline(&mut self, text_id: ObjectId, now: u64) {
        if let Some(Object::Text(text)) = self.objects.get_mut(&text_id) {
            if text.active_inline.is_some() {
                text.active_inline = None;
                text.slot_index = text.slot_index.saturating_add(1).min(text.slots.len());
                text.slot_read_checked = false;
                text.slot_header_applied = false;
                text.page_last_text_captured = false;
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

                    // 1. Read-text checkpoint (`0x45DB10`): may cancel skip on unread lines.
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

                        // Advance past the prompt.
                        text.waiting_state = 0;
                        text.advance_requested = false;
                        text.flush_requested = false;
                        text.auto_timer_armed = false;
                        text.prompt_revealed_chars = 0;
                        text.page_last_text_captured = false;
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

                    // 3. Apply per-slot non-glyph header actions once.
                    if !text.slot_header_applied {
                        text.slot_header_applied = true;
                        if text.slots[text.slot_index].page_clear
                            && text.slots[text.slot_index].input_wait_kind == 0
                        {
                            text.clear_surface_pixels();
                            text.revealed_chars = 0;
                            text.prompt_revealed_chars = 0;
                            text.page_last_text_captured = false;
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
                            if text.voice_audio_active {
                                audio.remove(text.sound_id());
                                text.voice_audio_active = false;
                                text.voice_menu_suspended = false;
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
                            text.page_last_text_captured = false;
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

                    // 6. Glyph reveal (`0x46BEB0:277-299`, `0x46F440`, `0x46F540`).
                    let has_glyph = text.slots[text.slot_index].glyph.is_some();
                    if has_glyph {
                        // Capture full page text into `$SYSTEM_last_text` on first glyph of page
                        // (`0x46BEB0:280-299`). VM suppresses this in overlay mode (`400`).
                        if !text.page_last_text_captured && text.log_enabled {
                            events.push(TextEvent::LastTextClear);
                            let mut i = text.slot_index;
                            while i < text.slots.len() {
                                let s = &text.slots[i];
                                if (i > text.slot_index && s.page_clear)
                                    || s.input_wait_kind != 0
                                    || s.inline_body.is_some()
                                {
                                    break;
                                }
                                if let Some(code) = s.code {
                                    events.push(TextEvent::LastTextChar(code));
                                }
                                i += 1;
                            }
                            text.page_last_text_captured = true;
                        }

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
