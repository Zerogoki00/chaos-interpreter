use super::{Action, Activation, FrameId, Kind, ScriptContext, ScriptFile, Vm};
use crate::scene::SceneScope;
use crate::script::source::{space, spaces, width};
use crate::vfs::{normalize_guest_path, AssetKey, Vfs};
use anyhow::{bail, ensure, Result};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

/// A new external call gets fresh frame locals even when it reuses indexed source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Chapter {
    pub instance: u64,
    pub(crate) first: usize,
    pub(crate) end: usize,
}

impl Chapter {
    pub fn slots(self) -> Range<usize> {
        self.first..self.end
    }
}

pub(crate) struct Sources {
    pub files: Vec<Arc<ScriptFile>>,
    roots: HashMap<AssetKey, Range<usize>>,
    initial_root_path: Vec<u8>,
    initial_slots: Range<usize>,
    pub(crate) next_instance: u64,
}

impl Sources {
    pub fn new(root: &ScriptContext) -> (Self, Chapter) {
        let slots = 0..root.files.len();
        let chapter = Chapter {
            instance: 0,
            first: 0,
            end: slots.end,
        };
        (
            Self {
                files: root.files.clone(),
                roots: HashMap::new(),
                initial_root_path: normalize_guest_path(&root.files[0].path),
                initial_slots: slots,
                next_instance: 1,
            },
            chapter,
        )
    }

    pub fn with_vfs(root: &ScriptContext, vfs: &Vfs) -> (Self, Chapter) {
        let (mut sources, chapter) = Self::new(root);
        if let Ok(Some(asset)) = vfs.find(&root.files[0].path) {
            sources
                .roots
                .insert(asset.cache_key(), sources.initial_slots.clone());
        }
        (sources, chapter)
    }

    pub(crate) fn open(
        &mut self,
        vfs: Option<&Vfs>,
        path: &[u8],
        name: &[u8],
    ) -> Result<Option<(FrameId, Chapter)>> {
        let (slots, entry) = if let Some(vfs) = vfs {
            let Some(asset) = vfs.find(path)? else {
                return Ok(None);
            };
            let key = asset.cache_key();
            if let Some(slots) = self.roots.get(&key) {
                let Some(entry) = ScriptContext::entry(&self.files[slots.clone()], name) else {
                    return Ok(None);
                };
                (slots.clone(), entry)
            } else {
                let files = ScriptContext::read_files(vfs, path, asset)?;
                let Some(entry) = ScriptContext::entry(&files, name) else {
                    return Ok(None);
                };
                let slots = self.files.len()..self.files.len() + files.len();
                self.files.extend(files);
                self.roots.insert(key, slots.clone());
                (slots, entry)
            }
        } else if normalize_guest_path(path) == self.initial_root_path {
            let Some(entry) = ScriptContext::entry(&self.files[self.initial_slots.clone()], name)
            else {
                return Ok(None);
            };
            (self.initial_slots.clone(), entry)
        } else {
            bail!("external chapter requires a mounted game");
        };
        let chapter = Chapter {
            instance: self.next_instance,
            first: slots.start,
            end: slots.end,
        };
        self.next_instance += 1;
        Ok(Some((
            FrameId {
                slot: slots.start + entry.slot,
                frame: entry.frame,
            },
            chapter,
        )))
    }

    pub(crate) fn root_path_of(&self, chapter: Chapter) -> &[u8] {
        &self.files[chapter.first].path
    }

    /// Load or reuse the indexed file slots for a chapter root path (used during save restore).
    pub(crate) fn load_chapter_slots(
        &mut self,
        vfs: Option<&Vfs>,
        path: &[u8],
    ) -> Result<Range<usize>> {
        if let Some(vfs) = vfs {
            if let Some(asset) = vfs.find(path)? {
                let key = asset.cache_key();
                if let Some(slots) = self.roots.get(&key) {
                    return Ok(slots.clone());
                }
                let files = ScriptContext::read_files(vfs, path, asset)?;
                let slots = self.files.len()..self.files.len() + files.len();
                self.files.extend(files);
                self.roots.insert(key, slots.clone());
                return Ok(slots);
            }
            if normalize_guest_path(path) == self.initial_root_path {
                return Ok(self.initial_slots.clone());
            }
            vfs.resolve(path)?;
            unreachable!()
        } else if normalize_guest_path(path) == self.initial_root_path {
            Ok(self.initial_slots.clone())
        } else {
            bail!("restoring external chapter requires a mounted game");
        }
    }

    pub fn process_frame(&self, chapter: Chapter, name: &[u8]) -> Option<FrameId> {
        chapter.slots().find_map(|slot| {
            let frame = self.files[slot]
                .frames
                .iter()
                .position(|f| matches!(f.kind, Kind::Cut | Kind::Function) && f.name == name)?;
            Some(FrameId { slot, frame })
        })
    }
}

impl Vm {
    pub(super) fn enter_chapter_or_scene(
        &mut self,
        keyword: &[u8],
        s: &[u8],
        start: usize,
    ) -> Result<Action> {
        let (operand, resume) = target_token(s, start);
        let expanded = self.variables.get(operand).map(|value| value.token());
        let operand = expanded.as_deref().unwrap_or(operand);
        let (path, label) = operand
            .windows(2)
            .position(|bytes| bytes == b"->")
            .map_or((operand, &[][..]), |i| (&operand[..i], &operand[i + 2..]));
        let (running, caller_slot, local, caller_prefix) = {
            let ctx = self.active_ctx();
            let process = &ctx.processes[ctx.running];
            let caller = process.stack.last().unwrap();
            (
                ctx.running,
                caller.id.slot,
                caller.chapter,
                caller.prefix.clone(),
            )
        };
        let scene_call = keyword == b"call_scene";
        let destination = if scene_call {
            ensure!(
                path.starts_with(b"@"),
                "file-qualified call_scene is pending"
            );
            let name = if label.is_empty() { b"Main" } else { label };
            self.sources.files[caller_slot]
                .frames
                .iter()
                .position(|f| f.kind == Kind::Scene && f.name == name)
                .map(|frame| {
                    (
                        FrameId {
                            slot: caller_slot,
                            frame,
                        },
                        local,
                    )
                })
        } else if path.starts_with(b"@") {
            local.slots().find_map(|slot| {
                let frame = self.sources.files[slot]
                    .frames
                    .iter()
                    .position(|f| f.kind == Kind::Chapter && f.name == label)?;
                Some((FrameId { slot, frame }, local))
            })
        } else if path.is_empty() {
            None
        } else {
            ensure!(
                running == 0,
                "external call_chapter from a worker is pending"
            );
            self.sources.open(
                self.vfs.as_deref(),
                path,
                if label.is_empty() { b"main" } else { label },
            )?
        };
        let Some((id, chapter)) = destination else {
            let ctx = self.active_ctx_mut();
            ctx.processes[ctx.running].stack.last_mut().unwrap().pc = resume;
            return Ok(Action::Skip);
        };
        let (frame_name, frame_body) = {
            let frame = &self.sources.files[id.slot].frames[id.frame];
            (frame.name.clone(), frame.body)
        };
        let prefix = if scene_call {
            let name = self.active_ctx().processes[running].qualify(frame_name);
            let scope = SceneScope::new(local.instance, caller_prefix.as_deref());
            let (scene, host) = self.active_scene_and_host_mut();
            if let Some(scene) = scene {
                scene.execute_command_in(
                    scope,
                    b"CreateName",
                    std::slice::from_ref(&name),
                    host.audio_mut(),
                )?;
            }
            Some(Rc::from(name))
        } else {
            None
        };
        let activation = Activation::new(id, frame_body, chapter, prefix);
        let ctx = self.active_ctx_mut();
        let process = &mut ctx.processes[running];
        process.stack.last_mut().unwrap().pc = resume;
        process.stack.push(activation);
        if running == 0 {
            ctx.needs_present_process_sync = true;
        }
        Ok(if scene_call {
            Action::CallScene(id)
        } else {
            Action::CallChapter(id)
        })
    }

    pub(super) fn return_frame(&mut self) -> Result<()> {
        let (running, is_overlay, kind, external, has_caller, frame_chapter, frame_prefix) = {
            let ctx = self.active_ctx();
            let process = &ctx.processes[ctx.running];
            let frame = process.stack.last().unwrap();
            let kind = self.sources.files[frame.id.slot].frames[frame.id.frame].kind;
            let caller = process.stack.iter().rev().nth(1);
            let external = caller.is_some_and(|a| a.chapter != frame.chapter);
            (
                ctx.running,
                ctx.is_overlay,
                kind,
                external,
                caller.is_some(),
                frame.chapter,
                frame.prefix.clone(),
            )
        };

        let mut deleted_same_context_scene = false;
        if has_caller && matches!(kind, Kind::Chapter | Kind::Scene) {
            let (scene, host) = self.active_scene_and_host_mut();
            if let Some(scene) = scene {
                if external {
                    scene.drop_manager(frame_chapter.instance, host.audio_mut());
                } else {
                    let scope = SceneScope::new(frame_chapter.instance, frame_prefix.as_deref());
                    scene.execute_command_in(
                        scope,
                        b"Delete",
                        &[frame_prefix.as_deref().unwrap_or(b"*").into()],
                        host.audio_mut(),
                    )?;
                    deleted_same_context_scene = true;
                }
            }
        }
        if deleted_same_context_scene {
            self.reconcile_inline_workers();
        }

        let (chapter, stack_empty, finished_object, finished_inline, clock_ms) = {
            let ctx = self.active_ctx_mut();
            let clock_ms = ctx.clock_ms;
            let process = &mut ctx.processes[running];
            let chapter = process.stack.pop().unwrap().chapter;
            let stack_empty = process.stack.is_empty();
            let finished_object = stack_empty.then_some(process.object_id).flatten();
            let finished_inline = stack_empty.then(|| process.inline_owner.take()).flatten();
            if stack_empty {
                process.initializing = false;
            }
            (
                chapter,
                stack_empty,
                finished_object,
                finished_inline,
                clock_ms,
            )
        };

        if stack_empty {
            if is_overlay && running == 0 {
                // Overlay foreground script finished -> tear down overlay and resume gameplay (`0x45BF60`).
                self.close_overlay();
                self.restored_during_step = true;
                return Ok(());
            }
            if let Some(id) = finished_object {
                if let Some(scene) = self.active_ctx_mut().scene.as_mut() {
                    scene.set_process_active(id, false);
                }
            }
            if let Some(text_id) = finished_inline {
                if let Some(scene) = self.active_ctx_mut().scene.as_mut() {
                    scene.complete_text_inline(text_id, clock_ms);
                }
                self.tick_texts()?;
                self.wake_ready();
            }
        } else {
            let ctx = self.active_ctx_mut();
            if running == 0 {
                ctx.needs_present_process_sync = true;
            }
            if external {
                ctx.locals
                    .retain(|(instance, _), _| *instance != chapter.instance);
                for worker in &mut ctx.processes {
                    worker.retire_chapter(chapter);
                }
            }
        }
        Ok(())
    }
}

fn target_token(s: &[u8], mut start: usize) -> (&[u8], usize) {
    start += usize::from(s.get(start) == Some(&b'"'));
    let mut end = start;
    while end < s.len() && !space(s, end) && !matches!(s[end], b';' | b'}' | b'"') {
        end += width(s, end);
    }
    let mut resume = end + usize::from(s.get(end) == Some(&b'"'));
    resume += usize::from(s.get(resume) == Some(&b';'));
    (&s[start..end], spaces(s, resume))
}
