use super::codec::GuestBytes;
use super::scene::capture_scene;
use super::schema::*;
use super::SCHEMA_VERSION;
use crate::script::vm::{Chapter, ReadTextMap, Variables, Vm, Wait, Wake};
use anyhow::{Context, Result};
use std::collections::BTreeMap;

impl CommonSnapshot {
    pub fn capture(variables: &Variables, read_text: &ReadTextMap) -> Self {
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
            read_text: read_text
                .to_spans()
                .into_iter()
                .map(|(file, file_len, spans)| SavedReadTextEntry {
                    file: GuestBytes(file),
                    file_len,
                    spans,
                })
                .collect(),
        }
    }
}

impl Snapshot {
    /// Capture a portable snapshot of `vm`'s primary gameplay execution context.
    ///
    /// When `resume_pc` is `Some(pc)` (called from gameplay `Save(slot)`), the calling process's
    /// top activation records `pc` (the byte *after* `Save(slot)`). When called from an overlay
    /// menu (e.g. `sys_save.nss`), `resume_pc` is `None` and the paused gameplay state is captured.
    pub fn capture(vm: &Vm, resume_pc: Option<usize>) -> Result<Self> {
        let gp = &vm.gameplay;
        let mut chapter_map: BTreeMap<u64, Chapter> = BTreeMap::new();
        for process in &gp.processes {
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
                extra_file_paths: vm
                    .sources
                    .extra_file_paths(ch.instance)
                    .into_iter()
                    .map(GuestBytes)
                    .collect(),
            })
            .collect();

        let mut processes = Vec::with_capacity(gp.processes.len());
        for (proc_idx, process) in gp.processes.iter().enumerate() {
            let entry_slot = vm
                .sources
                .slot_offset(process.chapter, process.entry.slot)
                .context("process entry slot outside chapter range")?;
            let entry_name = vm.sources.files[process.entry.slot].frames[process.entry.frame]
                .name
                .clone();
            let stack_len = process.stack.len();
            let mut stack = Vec::with_capacity(stack_len);
            for (act_idx, act) in process.stack.iter().enumerate() {
                let chapter_slot = vm
                    .sources
                    .slot_offset(act.chapter, act.id.slot)
                    .context("activation slot outside chapter range")?;
                let frame_name = vm.sources.files[act.id.slot].frames[act.id.frame]
                    .name
                    .clone();
                let pc = if proc_idx == gp.running && act_idx + 1 == stack_len {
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
                    owns_group: Some(act.owns_group),
                    active_loop: act.active_loop,
                    selecting: act.selecting.as_ref().map(|(sel, choice)| SavedSelecting {
                        selection: SavedSelection {
                            pc: sel.pc,
                            body: sel.body,
                            close: sel.close,
                        },
                        choice: choice.as_ref().map(|c| GuestBytes(c.clone())),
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

        let mut locals: Vec<SavedLocal> = gp
            .locals
            .iter()
            .filter_map(|(&(instance, frame_id), values)| {
                let &ch = chapter_map.get(&instance)?;
                let chapter_slot = vm.sources.slot_offset(ch, frame_id.slot)?;
                Some(SavedLocal {
                    chapter_instance: instance,
                    chapter_slot,
                    frame: frame_id.frame,
                    values: values.iter().cloned().map(GuestBytes).collect(),
                })
            })
            .collect();
        locals.sort_by_key(|l| (l.chapter_instance, l.chapter_slot, l.frame));

        let next_process = if resume_pc.is_some() && !gp.processes.is_empty() {
            (gp.running + 1) % gp.processes.len()
        } else {
            gp.next_process.min(gp.processes.len().saturating_sub(1))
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
            enabled: vm.backlog.enabled
                && gp
                    .scene
                    .as_ref()
                    .is_some_and(crate::scene::Scene::has_backlog_view),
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

        let scene = gp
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
            guest_time_ms: gp.clock_ms,
            variables,
            backlog,
            vm: SavedVm {
                next_instance: vm.sources.next_instance,
                chapters,
                processes,
                locals,
                running: gp.running,
                next_process,
                pointer_position: gp.pointer_position,
                last_cursor: gp.last_cursor,
                needs_present_process_sync: gp.needs_present_process_sync,
            },
            scene,
            read_text,
            system: Some(SavedSystemState::from(&vm.system)),
        })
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
