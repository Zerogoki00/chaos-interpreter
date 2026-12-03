use super::{Node, Object, ObjectId, Scene, SceneScope};
use crate::sound::{AudioBackend, NullAudio, Playback};

pub(crate) const STATES: [&[u8]; 4] = [b"MouseUsual", b"MouseOver", b"MouseLeave", b"MouseClick"];

/// Interactive widget category managed by the scene focus/pointer router.
/// Designed to generalize cleanly across `CreateChoice` and Phase 5 `CreateScrollbar` / `CreateBacklog`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InteractiveKind {
    Choice,
    Scrollbar,
}

/// Currently focused interactive target in the scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FocusTarget {
    pub id: ObjectId,
    pub kind: InteractiveKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ProcessEvent {
    Create {
        id: ObjectId,
        manager: u64,
        object: Vec<u8>,
        function: Vec<u8>,
    },
    Start {
        id: ObjectId,
    },
    Stop {
        id: ObjectId,
    },
    Delete {
        id: ObjectId,
    },
    Pause {
        id: ObjectId,
    },
    Resume {
        id: ObjectId,
    },
}

impl Object {
    pub(crate) fn interactive_kind(&self) -> Option<InteractiveKind> {
        match self {
            Self::Choice { .. } => Some(InteractiveKind::Choice),
            Self::Scrollbar(_) => Some(InteractiveKind::Scrollbar),
            _ => None,
        }
    }
}

impl Scene {
    pub fn focused_target(&self) -> Option<FocusTarget> {
        let id = self.focus?;
        let kind = self.objects.get(&id)?.interactive_kind()?;
        Some(FocusTarget { id, kind })
    }

    pub fn focused_choice(&self) -> Option<&[u8]> {
        let target = self.focused_target()?;
        (target.kind == InteractiveKind::Choice)
            .then(|| self.node(target.id).map(|n| n.name.as_slice()))
            .flatten()
    }

    pub fn take_process_events(&mut self) -> Vec<ProcessEvent> {
        std::mem::take(&mut self.events)
    }

    fn collect_subtree_ids(&self, root: ObjectId, out: &mut Vec<ObjectId>) {
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            out.push(id);
            if let Some(node) = self.node(id) {
                stack.extend_from_slice(&node.children);
            }
        }
    }

    fn activate_state(
        &mut self,
        choice: ObjectId,
        state: &'static [u8],
        audio: &mut dyn AudioBackend,
    ) {
        let (prefix_len, children) = match self.objects.get_mut(&choice) {
            Some(Object::Choice {
                node,
                state: current,
            }) => {
                *current = state;
                (node.name.len() + 1, node.children.clone())
            }
            _ => return,
        };
        let mut processes = Vec::new();
        let mut sounds = Vec::new();
        let mut subtree = Vec::new();
        // The native state callbacks set the active state's sprite opacity directly,
        // including objects previously made transparent by the title's wildcard fade.
        for branch_id in children {
            let Some(branch_node) = self.node(branch_id) else {
                continue;
            };
            let Some(branch) = branch_node.name.get(prefix_len..) else {
                continue;
            };
            if !STATES.contains(&branch) {
                continue;
            }
            let active = branch == state;
            let usual = branch == b"MouseUsual";
            subtree.clear();
            self.collect_subtree_ids(branch_id, &mut subtree);
            for &id in &subtree {
                let Some(obj) = self.objects.get_mut(&id) else {
                    continue;
                };
                if obj.node().drawable() {
                    let node = obj.node_mut();
                    if active && !node.erased {
                        node.opacity = 255;
                    } else if !usual {
                        node.opacity = 0;
                    }
                    node.fade = None;
                }
                if active {
                    match obj {
                        Object::Process { .. } => processes.push(id),
                        Object::Sound(_) => sounds.push(id),
                        _ => {}
                    }
                }
            }
        }
        processes.sort_unstable();
        for id in processes {
            self.events.push(ProcessEvent::Start { id });
        }
        sounds.sort_unstable();
        for id in sounds {
            if let Some(Object::Sound(sound)) = self.objects.get_mut(&id) {
                let sid = sound.sound_id();
                // Native choice state activation (`0x441819`) unconditionally stops before playing
                // so rapid re-hover, paused, or pre-seeked choice SE always restarts from frame 0.
                // Skip the redundant Stop on non-tracking mock backends when idle so their
                // callback logs stay minimal.
                let (playing, pos) = audio.playback_state(sid);
                if audio.tracks_playback()
                    || sound.playback == Playback::Paused
                    || playing
                    || pos > 0
                {
                    audio.set_playback(sid, Playback::Stopped);
                }
                sound.playback = Playback::Playing;
                audio.set_playback(sid, Playback::Playing);
                sound.backend_playing = audio.is_playing(sid);
                if audio.tracks_playback() && !sound.backend_playing {
                    sound.playback = Playback::Stopped;
                }
            }
        }
    }

    pub(super) fn finish_leaves(&mut self, audio: &mut dyn AudioBackend) {
        let finished: Vec<_> = self
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Choice {
                    node,
                    state: b"MouseLeave",
                } => Some(node.id),
                _ => None,
            })
            .collect();
        for id in finished {
            self.activate_state(id, b"MouseUsual", audio);
        }
    }

    pub(super) fn focus_in(
        &mut self,
        managers: &[u64],
        choice: Option<ObjectId>,
        audio: &mut dyn AudioBackend,
    ) {
        if self.focus == choice {
            return;
        }
        if let Some(old) = self.focus.take() {
            if self
                .node(old)
                .is_some_and(|n| managers.contains(&n.manager))
            {
                self.activate_state(old, b"MouseLeave", audio);
            }
        }
        if let Some(new) = choice {
            self.activate_state(new, b"MouseOver", audio);
        }
        self.focus = choice;
    }

    pub(crate) fn clear_inactive_focus(&mut self, managers: &[u64]) {
        if self
            .focus
            .is_some_and(|id| !self.node(id).is_some_and(|n| managers.contains(&n.manager)))
        {
            self.focus = None;
        }
    }

    fn interactive_owner_of(&self, node: &Node) -> Option<FocusTarget> {
        let mut cursor = Some(node.id);
        while let Some(id) = cursor {
            let obj = self.objects.get(&id)?;
            if let Some(kind) = obj.interactive_kind() {
                return Some(FocusTarget { id, kind });
            }
            cursor = obj.node().parent;
        }
        None
    }

    pub(super) fn interactive_hit_children(&self, target: FocusTarget) -> Vec<&Node> {
        match target.kind {
            InteractiveKind::Choice => self
                .node(target.id)
                .map_or_else(Vec::new, |choice| self.default_hit_children(choice)),
            InteractiveKind::Scrollbar => self
                .node(target.id)
                .filter(|n| n.opacity != 0 && !n.erased && self.choice_visible(n))
                .into_iter()
                .collect(),
        }
    }

    pub(crate) fn target_matches_choice(
        &self,
        manager: u64,
        choice_name: &[u8],
        case_target: &[u8],
    ) -> bool {
        if case_target.starts_with(b"@") {
            let Some(node) = self.node_at(manager, choice_name) else {
                return false;
            };
            return self.matches(node, case_target, Some(manager));
        }
        choice_name == case_target
    }

    pub(super) fn choice_visible(&self, node: &Node) -> bool {
        let mut child = node;
        while let Some(parent_id) = child.parent {
            let Some(parent_obj) = self.objects.get(&parent_id) else {
                break;
            };
            if let Object::Choice {
                node: choice_node,
                state,
            } = parent_obj
            {
                if let Some(branch) = child.name.get(choice_node.name.len() + 1..) {
                    if STATES.contains(&branch) && branch != *state {
                        return false;
                    }
                }
            }
            child = parent_obj.node();
        }
        true
    }

    fn default_hit_children(&self, choice: &Node) -> Vec<&Node> {
        let prefix_len = choice.name.len() + 1;
        let Some(&usual_id) = choice.children.iter().find(|&&cid| {
            self.node(cid)
                .is_some_and(|n| n.name.get(prefix_len..) == Some(b"MouseUsual"))
        }) else {
            return Vec::new();
        };
        let mut ids = Vec::new();
        self.collect_subtree_ids(usual_id, &mut ids);
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| self.node(id).filter(|n| n.drawable()))
            .collect()
    }

    pub fn pointer(&mut self, position: Option<(i32, i32)>) {
        self.pointer_in(&[SceneScope::ROOT.manager], position, &mut NullAudio);
    }

    pub(crate) fn pointer_in(
        &mut self,
        managers: &[u64],
        position: Option<(i32, i32)>,
        audio: &mut dyn AudioBackend,
    ) {
        let target = position.and_then(|(x, y)| {
            self.objects
                .values()
                .filter_map(|obj| {
                    let kind = obj.interactive_kind()?;
                    let node = obj.node();
                    managers
                        .contains(&node.manager)
                        .then_some(FocusTarget { id: node.id, kind })
                })
                .flat_map(|owner| {
                    self.interactive_hit_children(owner)
                        .into_iter()
                        .map(move |node| (node, owner.id))
                })
                .filter(|(node, _)| self.hit(node, x, y))
                .max_by_key(|(node, _)| (node.priority, node.id))
                .map(|(_, id)| id)
        });
        self.focus_in(managers, target, audio);
    }

    pub fn navigate(&mut self, direction: &[u8]) -> Option<(i32, i32)> {
        self.navigate_in(&[SceneScope::ROOT.manager], direction, &mut NullAudio)
    }

    pub(super) fn is_visible_target(&self, managers: &[u64], target: FocusTarget) -> bool {
        self.node(target.id).is_some_and(|n| {
            managers.contains(&n.manager)
                && (target.kind == InteractiveKind::Choice
                    || (n.opacity != 0 && !n.erased && self.choice_visible(n)))
        })
    }

    pub(crate) fn navigate_in(
        &mut self,
        managers: &[u64],
        direction: &[u8],
        audio: &mut dyn AudioBackend,
    ) -> Option<(i32, i32)> {
        let direction = direction.to_ascii_uppercase();
        let origin = self
            .focused_target()
            .filter(|&t| self.is_visible_target(managers, t))
            .or_else(|| {
                self.objects.values().find_map(|obj| {
                    let kind = obj.interactive_kind()?;
                    let target = FocusTarget {
                        id: obj.node().id,
                        kind,
                    };
                    self.is_visible_target(managers, target).then_some(target)
                })
            })?;
        let target = self
            .interactive_hit_children(origin)
            .into_iter()
            .find_map(|n| self.links.get(&(n.id, direction.clone())))
            .and_then(|&id| self.node(id))
            .filter(|n| {
                managers.contains(&n.manager)
                    && self
                        .interactive_owner_of(n)
                        .is_some_and(|t| self.is_visible_target(managers, t))
            });
        if let Some(target) = target {
            let owner = self.interactive_owner_of(target)?;
            let (w, h) = self.dimensions(target);
            let center = (
                target.x.saturating_add(w / 2),
                target.y.saturating_add(h / 2),
            );
            self.focus_in(managers, Some(owner.id), audio);
            Some(center)
        } else {
            self.focus_in(managers, Some(origin.id), audio);
            None
        }
    }

    pub fn confirm_choice(&mut self) -> Option<Vec<u8>> {
        self.confirm_choice_in(&[SceneScope::ROOT.manager], &mut NullAudio)
            .map(|(_, name)| name)
    }

    pub(crate) fn confirm_choice_in(
        &mut self,
        managers: &[u64],
        audio: &mut dyn AudioBackend,
    ) -> Option<(u64, Vec<u8>)> {
        let target = self.focused_target()?;
        if target.kind != InteractiveKind::Choice {
            return None;
        }
        let choice = self.node(target.id)?;
        if !managers.contains(&choice.manager) {
            return None;
        }
        let result = (choice.manager, choice.name.clone());
        self.activate_state(target.id, b"MouseClick", audio);
        Some(result)
    }
}
