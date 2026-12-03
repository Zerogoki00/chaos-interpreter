use super::codec::validate_finite_vars;
use super::scene::restore_scene;
use super::schema::*;
use super::SCHEMA_VERSION;
use crate::backlog::{Backlog, BacklogEntry, MAX_BACKLOG_CODE_UNITS, MAX_WORD_IN_ROW};
use crate::font::FontEngine;
use crate::scene::{ActionMask, Object, ObjectId};
use crate::script::vm::{
    Activation, Chapter, Process, ReadTextMap, Selection, Value, Variables, Vm, Wait, Wake,
};
use crate::script::{FrameId, Kind};
use crate::vfs::{display_bytes, normalize_guest_path};
use anyhow::{bail, ensure, Context, Result};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

impl CommonSnapshot {
    pub fn restore(&self, variables: &mut Variables, read_text: &mut ReadTextMap) -> Result<()> {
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
        )?;
        if !self.read_text.is_empty() {
            let entries: Vec<_> = self
                .read_text
                .iter()
                .map(|e| (e.file.0.clone(), e.file_len, e.spans.clone()))
                .collect();
            read_text.merge_spans(&entries);
        }
        Ok(())
    }
}

impl Snapshot {
    /// Transactionally restore `self` into `vm`'s primary gameplay context, tearing down any
    /// active overlay context.
    ///
    /// Live `#` common variables and global `ReadTextMap` progress are preserved, `$` scenario
    /// variables, `random_seed`, and saved `SystemState` are restored, reactive `SYSTEM_*` hooks
    /// are replayed, native `0x468F30` post-`Load` flags are cleared, and the audio backend is
    /// re-synced. On any error, `vm` (including both gameplay and overlay contexts) is left intact.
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
            self.backlog.rows >= 0 && self.backlog.lines >= -self.backlog.rows,
            "invalid snapshot backlog counters (rows={}, lines={})",
            self.backlog.rows,
            self.backlog.lines
        );
        ensure!(
            self.backlog.code_units.len() <= MAX_BACKLOG_CODE_UNITS,
            "snapshot backlog exceeds {MAX_BACKLOG_CODE_UNITS} code units ({})",
            self.backlog.code_units.len()
        );
        ensure!(
            self.backlog.entries.len() <= MAX_BACKLOG_CODE_UNITS,
            "snapshot backlog exceeds {MAX_BACKLOG_CODE_UNITS} entries ({})",
            self.backlog.entries.len()
        );
        let max_entry_bytes = MAX_BACKLOG_CODE_UNITS * 4;
        let entry_bytes: usize = self.backlog.entries.iter().fold(0usize, |acc, e| {
            acc.saturating_add(e.text.0.len())
                .saturating_add(e.voice_path.as_ref().map_or(0, |v| v.0.len()))
                .saturating_add(e.voice_class.as_ref().map_or(0, |v| v.0.len()))
        });
        ensure!(
            entry_bytes <= max_entry_bytes,
            "snapshot backlog entries exceed {max_entry_bytes} bytes ({entry_bytes})"
        );
        if let Some(saved_scene) = &self.scene {
            ensure!(
                saved_scene.now == self.guest_time_ms,
                "snapshot scene time {} does not match guest_time_ms {}",
                saved_scene.now,
                self.guest_time_ms
            );
        }

        let restored_system = self
            .system
            .as_ref()
            .map(SavedSystemState::to_system_state)
            .transpose()?;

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

        // 2. Reconstruct Scene reusing `vm.config` and the existing `FontEngine` cache.
        let mut restored_scene = match (&self.scene, &vm.vfs) {
            (Some(saved_scene), Some(vfs)) => {
                let font_engine = vm
                    .gameplay
                    .scene
                    .as_ref()
                    .map(|s| Rc::clone(&s.font_engine))
                    .unwrap_or_else(|| Rc::new(RefCell::new(FontEngine::new(Arc::clone(vfs)))));
                Some(restore_scene(
                    saved_scene,
                    Arc::clone(vfs),
                    &vm.config,
                    font_engine,
                )?)
            }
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

        // 3. Load or reuse every chapter referenced in the snapshot into `vm.sources`.
        let mut chapter_map: HashMap<u64, Chapter> = HashMap::with_capacity(self.vm.chapters.len());
        let mut extra_slots_map: HashMap<u64, Vec<usize>> = HashMap::new();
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
            let mut extra = Vec::with_capacity(saved.extra_file_paths.len());
            for extra_path in &saved.extra_file_paths {
                let norm = normalize_guest_path(&extra_path.0);
                let slot = if let Some(found) = vm
                    .sources
                    .files
                    .iter()
                    .position(|f| normalize_guest_path(&f.path) == norm)
                {
                    found
                } else {
                    vm.sources
                        .load_chapter_slots(vm.vfs.as_deref(), &extra_path.0)
                        .with_context(|| {
                            format!(
                                "loading extra scene file {} for restore",
                                display_bytes(&extra_path.0)
                            )
                        })?
                        .start
                };
                extra.push(slot);
            }
            if !extra.is_empty() {
                extra_slots_map.insert(saved.instance, extra);
            }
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

        let resolve_frame =
            |instance: u64, slot_offset: usize, frame: usize| -> Result<(Chapter, FrameId)> {
                let &chapter = chapter_map
                    .get(&instance)
                    .with_context(|| format!("unknown snapshot chapter instance {instance}"))?;
                let base_len = chapter.end - chapter.first;
                let slot = if slot_offset < base_len {
                    chapter.first + slot_offset
                } else {
                    extra_slots_map
                        .get(&instance)
                        .and_then(|v| v.get(slot_offset - base_len))
                        .copied()
                        .with_context(|| {
                            format!(
                            "snapshot file slot {slot_offset} out of range for chapter {instance}"
                        )
                        })?
                };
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
                        Some((s, sel.choice.as_ref().map(|c| c.0.clone())))
                    }
                    None => None,
                };
                let owns_group = act
                    .owns_group
                    .unwrap_or_else(|| frame.kind == Kind::Scene && act.prefix.is_some());
                stack.push(Activation {
                    id,
                    pc: act.pc,
                    chapter: act_chapter,
                    prefix: act.prefix.as_ref().map(|p| Rc::from(p.0.as_slice())),
                    owns_group,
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
                    let sel = validate_selection(selection, body, end, file_len)?;
                    if let Some(top) = stack.last_mut() {
                        if top.selecting.is_none() {
                            top.selecting = Some((sel, None));
                        }
                    }
                    Some(Wait::Choice(sel))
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

        // 6. Reconstruct Backlog with active config's kinsoku rules.
        let mut backlog = Backlog::from_restored(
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
        backlog.set_kinsoku_units(vm.config.bad_start.clone(), vm.config.bad_end.clone());

        // 7. Transactionally tear down BOTH gameplay and overlay audio BEFORE committing:
        //    if syncing the restored scene fails, roll back both scenes' audio intact.
        let had_overlay = vm.overlay.is_some();
        let old_host_time = vm.host_time_ms;
        if let Some(ov) = &mut vm.overlay {
            if let Some(ov_scene) = &mut ov.scene {
                ov_scene.snapshot_audio_positions(vm.host.audio());
                ov_scene.clear_all_audio(vm.host.audio_mut());
            }
        }
        if let Some(gp_scene) = &mut vm.gameplay.scene {
            gp_scene.snapshot_audio_positions(vm.host.audio());
            gp_scene.clear_all_audio(vm.host.audio_mut());
        }
        if let Some(new_scene) = &mut restored_scene {
            if let Err(err) = new_scene.sync_all_audio(self.guest_time_ms, vm.host.audio_mut()) {
                if let Some(gp_scene) = &mut vm.gameplay.scene {
                    let _ = gp_scene.sync_all_audio(old_host_time, vm.host.audio_mut());
                    if had_overlay {
                        gp_scene.suspend_for_overlay(vm.host.audio_mut());
                    }
                }
                if let Some(ov) = &mut vm.overlay {
                    if let Some(ov_scene) = &mut ov.scene {
                        let _ = ov_scene.sync_all_audio(old_host_time, vm.host.audio_mut());
                    }
                }
                return Err(err);
            }
        }

        // 8. Commit infallibly: drop overlay, replace gameplay context, preserve global
        //    `ReadTextMap` (merging any legacy slot spans), reconcile `SystemState`, and
        //    apply native `0x468F30` post-`Load` flag reset.
        vm.overlay = None;
        vm.sources.clear_all_extra_slots();
        for (instance, slots) in extra_slots_map {
            vm.sources.set_extra_slots(instance, slots);
        }
        vm.sources.next_instance = vm.sources.next_instance.max(max_instance);
        vm.gameplay.processes = processes;
        vm.gameplay.locals = locals;
        vm.gameplay.running = self.vm.running;
        vm.gameplay.next_process = self.vm.next_process;
        vm.gameplay.clock_ms = self.guest_time_ms;
        vm.gameplay.pointer_position = self.vm.pointer_position;
        vm.gameplay.last_cursor = self.vm.pointer_position.unwrap_or(self.vm.last_cursor);
        vm.video_capture = restored_scene.as_ref().and_then(|s| s.video_capture_rc());
        vm.gameplay.scene = restored_scene;
        vm.gameplay.needs_present_process_sync = self.vm.needs_present_process_sync;
        vm.host_time_ms = self.guest_time_ms;
        vm.backlog = backlog;
        if let Some(scene) = vm.gameplay.scene.as_mut() {
            scene.sync_backlog_views(&mut vm.backlog);
        }
        vm.sync_backlog_enabled();
        if !self.read_text.is_empty() {
            let entries: Vec<_> = self
                .read_text
                .iter()
                .map(|e| (e.file.0.clone(), e.file_len, e.spans.clone()))
                .collect();
            vm.read_text.merge_spans(&entries);
        }
        vm.variables.replace_scenario_map(restored_scenario);
        if had_overlay || vm.variables.get(b"$SYSTEM_intrude").is_some() {
            let _ = vm.variables.set(b"$SYSTEM_intrude", Value::Number(0.0));
        }
        vm.variables.set_random_seed(self.variables.random_seed);
        vm.host.set_guest_time_ms(vm.host_time_ms);
        vm.restore_system_state_and_reconcile_host(restored_system.as_ref());
        vm.reset_post_load_flags();
        Ok(())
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
