use super::node::{join, parent};
use super::position::ParentPlacement;
use super::{exact_target, Kind, Node, Object, ObjectId, ProcessEvent, Scene};
use crate::sound::AudioBackend;
use crate::vfs::display_bytes;
use anyhow::{ensure, Result};
use std::collections::HashSet;

impl Scene {
    pub(super) fn parent_placement(&self, manager: u64, name: &[u8]) -> ParentPlacement {
        let Some(parent_path) = parent(name) else {
            return ParentPlacement::default();
        };
        let Some(pid) = self.id_at(manager, parent_path) else {
            return ParentPlacement::default();
        };
        let Some(obj) = self.objects.get(&pid) else {
            return ParentPlacement::default();
        };
        let node = obj.node();
        let parent_xy = [node.x, node.y];
        let inherited_xy = if node.inherit_position {
            [node.x, node.y]
        } else {
            [0, 0]
        };
        // Native `0x447830:447896..447906` chooses the reference box from the parent's sprite
        // first, then its window when `inherit_position` is set, else the 800×600 screen.
        let ref_box = if node.drawable() {
            let (pw, ph) = Self::object_dimensions(obj).unwrap_or((800, 600));
            [node.x, node.y, pw, ph]
        } else if let Object::Window(win) = obj {
            if node.inherit_position {
                [node.x, node.y, win.width, win.height]
            } else {
                [0, 0, 800, 600]
            }
        } else {
            [0, 0, 800, 600]
        };
        ParentPlacement {
            inherited_xy,
            parent_xy,
            ref_box,
        }
    }

    pub(super) fn can_create(&self, manager: u64, name: &[u8]) -> bool {
        !name.is_empty()
            && !self.node_at(manager, name).is_some_and(|n| n.locked)
            && parent(name).is_none_or(|p| self.id_at(manager, p).is_some())
    }

    /// Resolve a scene creation name (supporting native `0x43C540:77-81` + `0x44E440`
    /// `@alias/child[/descendant...]` parent lookup) into `(target_manager, canonical_path)`.
    /// Returns `Ok(None)` if `@alias` is missing or empty.
    pub(crate) fn resolve_creation_target(
        &self,
        manager: u64,
        name: &[u8],
    ) -> Result<Option<(u64, Vec<u8>)>> {
        if let Some(rest) = name.strip_prefix(b"@") {
            if let Some(slash) = rest.iter().position(|&b| b == b'/') {
                let alias_part = &rest[..slash];
                let child = &rest[slash + 1..];
                if alias_part.is_empty() || child.is_empty() {
                    return Ok(None);
                }
                ensure!(
                    !alias_part.contains(&b'*') && !child.contains(&b'*'),
                    "invalid scene creation name {:?}",
                    display_bytes(name)
                );
                let Some(parent_node) = self
                    .objects
                    .values()
                    .map(Object::node)
                    .find(|n| n.alias.as_deref() == Some(alias_part))
                else {
                    return Ok(None);
                };
                return Ok(Some((parent_node.manager, join(&parent_node.name, child))));
            }
        }
        exact_target(name)?;
        Ok(Some((manager, name.to_vec())))
    }

    /// Parent priority and inherited initial origin matching native `0x43CF90:66-76`
    /// (`CreateWindow::inherit_transform` / `Mask::inherit_position`).
    pub(crate) fn parent_inheritance(&self, manager: u64, parent_path: &[u8]) -> (i32, i32, i32) {
        let Some(id) = self.id_at(manager, parent_path) else {
            return (0, 0, 0);
        };
        let Some(obj) = self.objects.get(&id) else {
            return (0, 0, 0);
        };
        let node = obj.node();
        if node.inherit_position {
            (node.priority, node.x, node.y)
        } else {
            (node.priority, 0, 0)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn insert_object(
        &mut self,
        manager: u64,
        name: &[u8],
        kind: Kind,
        priority: i32,
        x: i32,
        y: i32,
        audio: &mut dyn AudioBackend,
        build: impl FnOnce(Node) -> Object,
    ) -> ObjectId {
        self.remove_at(manager, name, audio);
        let parent_id = parent(name).and_then(|p| self.id_at(manager, p));
        let parent_origin = parent_id
            .and_then(|pid| self.node(pid))
            .filter(|p| p.inherit_position)
            .map_or([0, 0, 0], |p| [p.x, p.y, p.z]);
        self.last_order += 1;
        let id = ObjectId(self.last_order);
        let mut node = Node::new(name, kind, priority, x, y);
        node.id = id;
        node.manager = manager;
        node.parent = parent_id;
        node.parent_origin = parent_origin;
        // Native `0x434330` / `0x4346AD` / `0x434DA2` / `0x436400`: sprites created under an
        // ancestor `CreateCamera` bind `[mesh+0xa0] = priority` and add `cam.orig_z` to priority.
        if matches!(
            kind,
            Kind::Texture | Kind::Movie | Kind::Text | Kind::Rectangle
        ) {
            let mut cursor = parent_id;
            while let Some(pid) = cursor {
                let Some(obj) = self.objects.get(&pid) else {
                    break;
                };
                if let Object::Camera(cam) = obj {
                    node.camera_z_offset = priority;
                    node.priority = priority.saturating_add(cam.orig_z);
                    break;
                }
                cursor = obj.node().parent;
            }
        }
        let object = build(node);
        debug_assert_eq!(object.node().id, id);
        debug_assert_eq!(object.node().kind, kind);
        if let Some(pid) = parent_id {
            self.objects
                .get_mut(&pid)
                .expect("parent node exists")
                .node_mut()
                .children
                .push(id);
        }
        let index = self.managers.entry(manager).or_default();
        if parent_id.is_none() {
            index.roots.push(id);
        }
        let replaced = index.by_path.insert(name.to_vec(), id);
        debug_assert!(replaced.is_none());
        self.objects.insert(id, object);
        id
    }

    pub(super) fn remove_at(&mut self, manager: u64, name: &[u8], audio: &mut dyn AudioBackend) {
        if let Some(id) = self.id_at(manager, name) {
            self.remove_subtree(id, audio);
        }
    }

    pub(super) fn remove_subtree(&mut self, root: ObjectId, audio: &mut dyn AudioBackend) {
        let Some((manager, parent_id)) = self.node(root).map(|n| (n.manager, n.parent)) else {
            return;
        };
        if let Some(pid) = parent_id {
            if let Some(parent_obj) = self.objects.get_mut(&pid) {
                parent_obj
                    .node_mut()
                    .children
                    .retain(|&child| child != root);
            }
        } else if let Some(index) = self.managers.get_mut(&manager) {
            index.roots.retain(|&r| r != root);
        }
        let mut removed = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            removed.push(id);
            if let Some(obj) = self.objects.get(&id) {
                stack.extend_from_slice(&obj.node().children);
            }
        }
        removed.sort_unstable();
        self.finalize_removals(&removed, Some(manager), audio);
    }

    pub(crate) fn drop_manager(&mut self, manager: u64, audio: &mut dyn AudioBackend) {
        let Some(index) = self.managers.remove(&manager) else {
            return;
        };
        let mut removed = Vec::with_capacity(index.by_path.len());
        let mut stack = index.roots;
        while let Some(id) = stack.pop() {
            removed.push(id);
            if let Some(obj) = self.objects.get(&id) {
                stack.extend_from_slice(&obj.node().children);
            }
        }
        debug_assert_eq!(removed.len(), index.by_path.len());
        removed.sort_unstable();
        self.finalize_removals(&removed, None, audio);
    }

    fn finalize_removals(
        &mut self,
        removed: &[ObjectId],
        manager_index: Option<u64>,
        audio: &mut dyn AudioBackend,
    ) {
        for &id in removed {
            let Some(obj) = self.objects.remove(&id) else {
                continue;
            };
            if let Some(manager) = manager_index {
                if let Some(index) = self.managers.get_mut(&manager) {
                    index.by_path.remove(&obj.node().name);
                }
            }
            match obj {
                Object::Process { .. } => self.events.push(ProcessEvent::Delete { id }),
                Object::Sound(sound) => audio.remove(sound.sound_id()),
                Object::Text(text) => {
                    if text.voice_audio_active {
                        audio.remove(text.sound_id());
                    }
                    if self.text_icon.is_some_and(|ic| ic.owner == id) {
                        self.text_icon = None;
                    }
                }
                Object::Movie(movie) if movie.has_audio => audio.remove(movie.sound_id()),
                Object::Backlog(bv) => {
                    if let Some(sid) = bv.replay_sound_id {
                        audio.remove(sid);
                    }
                }
                _ => {}
            }
            self.transitions.remove(&id);
        }
        if let Some(manager) = manager_index {
            if self
                .managers
                .get(&manager)
                .is_some_and(|index| index.by_path.is_empty())
            {
                self.managers.remove(&manager);
            }
        }
        if removed.len() == 1 {
            let gone = removed[0];
            self.links
                .retain(|(from, _), to| *from != gone && *to != gone);
            if self.focus == Some(gone) {
                self.focus = None;
            }
            if self.dragging_scrollbar == Some(gone) {
                self.dragging_scrollbar = None;
            }
            for obj in self.objects.values_mut() {
                if let Object::Scrollbar(bar) = obj {
                    if bar.bound_backlog == Some(gone) {
                        bar.bound_backlog = None;
                    }
                }
            }
        } else if !removed.is_empty() {
            let gone: HashSet<ObjectId> = removed.iter().copied().collect();
            self.links
                .retain(|(from, _), to| !gone.contains(from) && !gone.contains(to));
            if self.focus.is_some_and(|id| gone.contains(&id)) {
                self.focus = None;
            }
            if self.dragging_scrollbar.is_some_and(|id| gone.contains(&id)) {
                self.dragging_scrollbar = None;
            }
            for obj in self.objects.values_mut() {
                if let Object::Scrollbar(bar) = obj {
                    if bar.bound_backlog.is_some_and(|id| gone.contains(&id)) {
                        bar.bound_backlog = None;
                    }
                }
            }
        }
    }
}
