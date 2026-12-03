use super::read_text::script_basename;
use super::{Action, Activation, FrameId, Kind, ScriptContext, ScriptFile, Vm};
use crate::scene::SceneScope;
use crate::script::source::{space, spaces, width};
use crate::script::ScriptFileCache;
use crate::vfs::{normalize_guest_path, AssetKey, Vfs};
use anyhow::{bail, Result};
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
    /// Deduplicated `Arc<ScriptFile>` cache shared across chapters and overlays so repeated
    /// `#include "nss/function*.nss"` imports share one immutable parsed/indexed allocation.
    file_cache: ScriptFileCache,
    /// First loaded slot index per script basename (`ModuleFileName`) for O(1) read-text and
    /// inline-worker file lookup.
    by_basename: HashMap<Vec<u8>, usize>,
    /// Additional file slots attached to a chapter instance by file-qualified `call_scene` / `shift_scene`.
    extra_slots: HashMap<u64, Vec<usize>>,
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
        let mut by_basename = HashMap::with_capacity(root.files.len());
        for (slot, file) in root.files.iter().enumerate() {
            by_basename
                .entry(script_basename(&file.path).to_vec())
                .or_insert(slot);
        }
        (
            Self {
                files: root.files.clone(),
                roots: HashMap::new(),
                file_cache: ScriptFileCache::new(),
                by_basename,
                extra_slots: HashMap::new(),
                initial_root_path: normalize_guest_path(&root.files[0].path),
                initial_slots: slots,
                next_instance: 1,
            },
            chapter,
        )
    }

    pub fn with_vfs(root: &ScriptContext, vfs: &Vfs) -> (Self, Chapter) {
        let (mut sources, chapter) = Self::new(root);
        for (idx, file) in root.files.iter().enumerate() {
            if let Ok(Some(asset)) = vfs.find(&file.path) {
                let key = asset.cache_key();
                if idx == 0 {
                    sources
                        .roots
                        .insert(key.clone(), sources.initial_slots.clone());
                }
                sources
                    .file_cache
                    .entry((key, idx == 0))
                    .or_insert_with(|| Arc::clone(file));
            }
        }
        (sources, chapter)
    }

    fn extend_files(&mut self, loaded: Vec<Arc<ScriptFile>>) -> Range<usize> {
        let start = self.files.len();
        for (offset, file) in loaded.iter().enumerate() {
            let base = script_basename(&file.path);
            if !self.by_basename.contains_key(base) {
                self.by_basename.insert(base.to_vec(), start + offset);
            }
        }
        self.files.extend(loaded);
        start..self.files.len()
    }

    /// O(1) lookup of the first loaded slot whose script basename equals `basename`.
    pub(crate) fn first_slot_by_basename(&self, basename: &[u8]) -> Option<usize> {
        self.by_basename.get(basename).copied()
    }

    /// Allocation-free iterator over all file slots visible within `chapter`, starting with its
    /// base root/include slots and followed by any extra slots loaded via `call_scene`/`shift_scene`.
    pub(crate) fn iter_chapter_slots(&self, chapter: Chapter) -> impl Iterator<Item = usize> + '_ {
        let extra = self
            .extra_slots
            .get(&chapter.instance)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        chapter.slots().chain(extra.iter().copied())
    }

    /// All file slots visible within `chapter`, starting with its base root/include slots and
    /// followed by any extra slots loaded via file-qualified `call_scene` / `shift_scene`.
    pub(crate) fn chapter_slots(&self, chapter: Chapter) -> Vec<usize> {
        self.iter_chapter_slots(chapter).collect()
    }

    /// Convert an absolute `slot` index into a chapter-relative slot offset (covering base + extra slots).
    pub(crate) fn slot_offset(&self, chapter: Chapter, slot: usize) -> Option<usize> {
        if chapter.slots().contains(&slot) {
            return Some(slot - chapter.first);
        }
        let base_len = chapter.end - chapter.first;
        self.extra_slots
            .get(&chapter.instance)?
            .iter()
            .position(|&s| s == slot)
            .map(|pos| base_len + pos)
    }

    pub(crate) fn extra_file_paths(&self, instance: u64) -> Vec<Vec<u8>> {
        self.extra_slots
            .get(&instance)
            .map(|slots| slots.iter().map(|&s| self.files[s].path.clone()).collect())
            .unwrap_or_default()
    }

    pub(crate) fn set_extra_slots(&mut self, instance: u64, slots: Vec<usize>) {
        if slots.is_empty() {
            self.extra_slots.remove(&instance);
        } else {
            self.extra_slots.insert(instance, slots);
        }
    }

    pub(crate) fn remove_extra_slots(&mut self, instance: u64) {
        self.extra_slots.remove(&instance);
    }

    pub(crate) fn clear_all_extra_slots(&mut self) {
        self.extra_slots.clear();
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
                let files =
                    ScriptContext::read_files_cached(vfs, path, asset, &mut self.file_cache)?;
                let Some(entry) = ScriptContext::entry(&files, name) else {
                    return Ok(None);
                };
                let slots = self.extend_files(files);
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

    /// Load or reuse `path` (and its includes) inside the existing `chapter` for file-qualified
    /// `call_scene` / `shift_scene` (`0x463C50` -> `0x45BDE0`), returning the loaded root file's slot.
    pub(crate) fn open_scene_file(
        &mut self,
        vfs: Option<&Vfs>,
        chapter: Chapter,
        path: &[u8],
    ) -> Result<Option<usize>> {
        let norm = normalize_guest_path(path);
        for slot in self.chapter_slots(chapter) {
            if normalize_guest_path(&self.files[slot].path) == norm {
                return Ok(Some(slot));
            }
        }
        let Some(vfs) = vfs else {
            if norm == self.initial_root_path {
                return Ok(Some(self.initial_slots.start));
            }
            bail!("file-qualified scene transfer requires a mounted game");
        };
        let Some(asset) = vfs.find(path)? else {
            return Ok(None);
        };
        let key = asset.cache_key();
        let range = if let Some(existing) = self.roots.get(&key) {
            existing.clone()
        } else {
            let files = ScriptContext::read_files_cached(vfs, path, asset, &mut self.file_cache)?;
            let range = self.extend_files(files);
            self.roots.insert(key, range.clone());
            range
        };
        let root_slot = range.start;
        let existing_slots = self.chapter_slots(chapter);
        let extra = self.extra_slots.entry(chapter.instance).or_default();
        for s in range {
            if !existing_slots.contains(&s) && !extra.contains(&s) {
                extra.push(s);
            }
        }
        Ok(Some(root_slot))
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
                let files =
                    ScriptContext::read_files_cached(vfs, path, asset, &mut self.file_cache)?;
                let slots = self.extend_files(files);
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

    pub(crate) fn cached_root_count(&self) -> usize {
        self.roots.len()
    }

    pub(crate) fn extra_slot_chapter_count(&self) -> usize {
        self.extra_slots.len()
    }

    /// Count unique `Arc<ScriptFile>` allocations and their deduplicated raw byte footprint.
    pub(crate) fn unique_file_stats(&self) -> (usize, usize) {
        let mut seen = std::collections::HashSet::with_capacity(self.files.len());
        let mut total_bytes = 0usize;
        for f in &self.files {
            let ptr = Arc::as_ptr(f) as usize;
            if seen.insert(ptr) {
                total_bytes += f.bytes.len();
            }
        }
        (seen.len(), total_bytes)
    }

    pub fn process_frame(&self, chapter: Chapter, name: &[u8]) -> Option<FrameId> {
        self.iter_chapter_slots(chapter).find_map(|slot| {
            let frame = self.files[slot]
                .frames
                .iter()
                .position(|f| matches!(f.kind, Kind::Cut | Kind::Function) && f.name == name)?;
            Some(FrameId { slot, frame })
        })
    }
}

impl Vm {
    pub(super) fn enter_control_transfer(
        &mut self,
        keyword: &[u8],
        s: &[u8],
        start: usize,
    ) -> Result<Action> {
        let is_bare_call = keyword == b"call";
        let (raw_operand, resume) = if is_bare_call {
            bare_call_token(s, start)
        } else {
            target_token(s, start)
        };
        let expanded = if is_bare_call {
            None
        } else {
            self.variables.get(raw_operand).map(|value| value.token())
        };
        let operand = expanded.as_deref().unwrap_or(raw_operand);
        let (path, label) = operand
            .windows(2)
            .position(|bytes| bytes == b"->")
            .map_or((operand, &[][..]), |i| (&operand[..i], &operand[i + 2..]));

        let (running, caller_slot, local, caller_prefix, parent_prefix, caller_owns_group) = {
            let ctx = self.active_ctx();
            let process = &ctx.processes[ctx.running];
            let stack = &process.stack;
            let caller = stack.last().unwrap();
            let parent_prefix = stack
                .len()
                .checked_sub(2)
                .and_then(|idx| stack[idx].prefix.clone());
            (
                ctx.running,
                caller.id.slot,
                caller.chapter,
                caller.prefix.clone(),
                parent_prefix,
                caller.owns_group,
            )
        };

        let destination = match keyword {
            b"call_chapter" => {
                if path.starts_with(b"@") {
                    self.sources.iter_chapter_slots(local).find_map(|slot| {
                        let frame = self.sources.files[slot]
                            .frames
                            .iter()
                            .position(|f| f.kind == Kind::Chapter && f.name == label)?;
                        Some((FrameId { slot, frame }, local))
                    })
                } else if path.is_empty() {
                    None
                } else {
                    self.sources.open(
                        self.vfs.as_deref(),
                        path,
                        if label.is_empty() { b"main" } else { label },
                    )?
                }
            }
            b"call_scene" | b"shift_scene" => {
                let target_slot = if path.starts_with(b"@") {
                    Some(caller_slot)
                } else if path.is_empty() {
                    None
                } else {
                    self.sources
                        .open_scene_file(self.vfs.as_deref(), local, path)?
                };
                let name = if label.is_empty() { b"Main" } else { label };
                target_slot.and_then(|slot| {
                    self.sources.files[slot]
                        .frames
                        .iter()
                        .position(|f| f.kind == Kind::Scene && f.name == name)
                        .map(|frame| (FrameId { slot, frame }, local))
                })
            }
            b"call_cut" | b"call" | b"shift_cut" => {
                if operand.is_empty() {
                    None
                } else {
                    self.sources.files[caller_slot]
                        .frames
                        .iter()
                        .position(|f| f.kind == Kind::Cut && f.name == operand)
                        .map(|frame| {
                            (
                                FrameId {
                                    slot: caller_slot,
                                    frame,
                                },
                                local,
                            )
                        })
                }
            }
            _ => unreachable!(),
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

        match keyword {
            b"call_chapter" => {
                let activation = Activation::new(id, frame_body, chapter, None);
                let ctx = self.active_ctx_mut();
                let process = &mut ctx.processes[running];
                process.stack.last_mut().unwrap().pc = resume;
                process.stack.push(activation);
                if running == 0 {
                    ctx.needs_present_process_sync = true;
                }
                Ok(Action::CallChapter(id))
            }
            b"call_scene" | b"call_cut" => {
                let qualified = qualify_with_prefix(caller_prefix.as_deref(), &frame_name);
                let scope = SceneScope::new(local.instance, caller_prefix.as_deref());
                let (scene, host) = self.active_scene_and_host_mut();
                let mut created = false;
                if let Some(scene) = scene {
                    scene.execute_command_in(
                        scope,
                        b"CreateName",
                        std::slice::from_ref(&qualified),
                        host.audio_mut(),
                    )?;
                    created = true;
                }
                if created {
                    self.reconcile_inline_workers();
                }
                let activation =
                    Activation::new_grouped(id, frame_body, chapter, Some(Rc::from(qualified)));
                let ctx = self.active_ctx_mut();
                let process = &mut ctx.processes[running];
                let Some(top) = process.stack.last_mut() else {
                    return Ok(Action::Skip);
                };
                top.pc = resume;
                process.stack.push(activation);
                if running == 0 {
                    ctx.needs_present_process_sync = true;
                }
                Ok(if keyword == b"call_scene" {
                    Action::CallScene(id)
                } else {
                    Action::CallCut(id)
                })
            }
            b"call" => {
                // Native `0x464430`: `call` enters a same-file cut without creating or owning a
                // scene group, inheriting `caller.prefix` verbatim.
                let activation = Activation::new(id, frame_body, chapter, caller_prefix);
                let ctx = self.active_ctx_mut();
                let process = &mut ctx.processes[running];
                process.stack.last_mut().unwrap().pc = resume;
                process.stack.push(activation);
                if running == 0 {
                    ctx.needs_present_process_sync = true;
                }
                Ok(Action::CallCut(id))
            }
            b"shift_scene" | b"shift_cut" => {
                // Native `0x464660` / `0x4649A0`: tail transfer deletes the current frame's owned
                // scene group (never deleting an unowned worker process or enclosing scene's group),
                // creates the new target's scene group under the effective parent prefix, and
                // replaces the top activation on the stack.
                let mut deleted = false;
                if caller_owns_group {
                    if let Some(del_target) = caller_prefix.as_deref() {
                        let scope = SceneScope::new(local.instance, caller_prefix.as_deref());
                        let (scene, host) = self.active_scene_and_host_mut();
                        if let Some(scene) = scene {
                            scene.execute_command_in(
                                scope,
                                b"Delete",
                                &[del_target.to_vec()],
                                host.audio_mut(),
                            )?;
                            deleted = true;
                        }
                    }
                }
                if deleted {
                    self.reconcile_inline_workers();
                }
                let effective_parent = if caller_owns_group {
                    parent_prefix.as_deref()
                } else {
                    caller_prefix.as_deref()
                };
                let qualified = qualify_with_prefix(effective_parent, &frame_name);
                let scope = SceneScope::new(local.instance, effective_parent);
                let (scene, host) = self.active_scene_and_host_mut();
                let mut created = false;
                if let Some(scene) = scene {
                    scene.execute_command_in(
                        scope,
                        b"CreateName",
                        std::slice::from_ref(&qualified),
                        host.audio_mut(),
                    )?;
                    created = true;
                }
                if created {
                    self.reconcile_inline_workers();
                }
                let activation =
                    Activation::new_grouped(id, frame_body, chapter, Some(Rc::from(qualified)));
                let ctx = self.active_ctx_mut();
                let process = &mut ctx.processes[running];
                if process.stack.pop().is_none() {
                    return Ok(Action::Skip);
                }
                process.stack.push(activation);
                if running == 0 {
                    ctx.needs_present_process_sync = true;
                }
                Ok(if keyword == b"shift_scene" {
                    Action::ShiftScene(id)
                } else {
                    Action::ShiftCut(id)
                })
            }
            _ => unreachable!(),
        }
    }

    pub(super) fn return_frame(&mut self) -> Result<()> {
        let (
            running,
            is_overlay,
            kind,
            external,
            has_caller,
            owns_group,
            frame_chapter,
            frame_prefix,
        ) = {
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
                frame.owns_group,
                frame.chapter,
                frame.prefix.clone(),
            )
        };

        let mut modified_scene = false;
        if has_caller && (external || kind == Kind::Chapter || owns_group) {
            let (scene, host) = self.active_scene_and_host_mut();
            if let Some(scene) = scene {
                if external {
                    scene.drop_manager(frame_chapter.instance, host.audio_mut());
                    modified_scene = true;
                } else {
                    let scope = SceneScope::new(frame_chapter.instance, frame_prefix.as_deref());
                    scene.execute_command_in(
                        scope,
                        b"Delete",
                        &[frame_prefix.as_deref().unwrap_or(b"*").into()],
                        host.audio_mut(),
                    )?;
                    modified_scene = true;
                }
            }
        }
        if modified_scene {
            self.reconcile_inline_workers();
        }
        self.sync_backlog_enabled();

        let (chapter, stack_empty, finished_object, finished_inline, clock_ms) = {
            let ctx = self.active_ctx_mut();
            let clock_ms = ctx.clock_ms;
            let process = &mut ctx.processes[running];
            let Some(popped) = process.stack.pop() else {
                return Ok(());
            };
            let chapter = popped.chapter;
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
            if running == 0 {
                self.active_ctx_mut().needs_present_process_sync = true;
            }
            if external {
                self.cleanup_chapter_tree(chapter);
            }
        }
        Ok(())
    }

    /// Clean up locals, extra scene slots, scene managers, and workers belonging to `root_chapter`
    /// and any nested external chapters invoked from those workers.
    pub(super) fn cleanup_chapter_tree(&mut self, root_chapter: Chapter) {
        let mut queue = vec![root_chapter];
        let mut cleaned = Vec::new();
        while let Some(ch) = queue.pop() {
            if cleaned.contains(&ch.instance) {
                continue;
            }
            cleaned.push(ch.instance);
            self.sources.remove_extra_slots(ch.instance);
            {
                let (scene, host) = self.active_scene_and_host_mut();
                if let Some(scene) = scene {
                    scene.drop_manager(ch.instance, host.audio_mut());
                }
            }
            let ctx = self.active_ctx_mut();
            ctx.locals
                .retain(|(instance, _), _| *instance != ch.instance);
            for worker in &mut ctx.processes {
                if worker.chapter == ch {
                    for act in &worker.stack {
                        if act.chapter != ch && !cleaned.contains(&act.chapter.instance) {
                            queue.push(act.chapter);
                        }
                    }
                    worker.retire_chapter(ch);
                }
            }
        }
        self.reconcile_inline_workers();
    }
}

fn qualify_with_prefix(prefix: Option<&[u8]>, name: &[u8]) -> Vec<u8> {
    match prefix {
        Some(prefix) if !prefix.is_empty() && !name.is_empty() && name[0] != b'@' => {
            [prefix, b"/", name].concat()
        }
        _ => name.to_vec(),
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

fn bare_call_token(s: &[u8], start: usize) -> (&[u8], usize) {
    let mut end = start;
    while end < s.len() && !space(s, end) && !matches!(s[end], b';' | b'}') {
        end += width(s, end);
    }
    let mut tok_end = end;
    while tok_end > start && s[tok_end - 1] == b'/' {
        tok_end -= 1;
    }
    let resume = end + usize::from(s.get(end) == Some(&b';'));
    (&s[start..tok_end], spaces(s, resume))
}
