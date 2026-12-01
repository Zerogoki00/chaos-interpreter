use super::hierarchy::Content;
use super::node::{join, parent, within};
use super::{Kind, Node, ObjectId, Scene};
use crate::sound::Playback;

pub(super) const STATES: [&[u8]; 4] = [b"MouseUsual", b"MouseOver", b"MouseLeave", b"MouseClick"];

#[derive(Debug, PartialEq, Eq)]
pub enum ProcessEvent {
    Create { object: Vec<u8>, function: Vec<u8> },
    Start { object: Vec<u8>, function: Vec<u8> },
    Stop { object: Vec<u8> },
    Pause { object: Vec<u8> },
    Resume { object: Vec<u8> },
}

impl Scene<'_> {
    pub fn focused_choice(&self) -> Option<&[u8]> {
        self.node(self.focus?).map(|n| n.name.as_slice())
    }
    pub fn take_process_events(&mut self) -> Vec<ProcessEvent> {
        self.take_owned_events()
            .into_iter()
            .map(|(_, event)| event)
            .collect()
    }
    pub(crate) fn take_owned_events(&mut self) -> Vec<(u64, ProcessEvent)> {
        std::mem::take(&mut self.events)
    }

    pub(super) fn process_request(&mut self, id: ObjectId, start: bool) {
        let Some(extra) = self.extras.iter().find(|e| e.node.id == id) else {
            return;
        };
        let Content::Process { function } = &extra.content else {
            return;
        };
        let object = extra.node.name.clone();
        self.events.push((
            extra.node.manager,
            if start {
                ProcessEvent::Start {
                    object,
                    function: function.clone(),
                }
            } else {
                ProcessEvent::Stop { object }
            },
        ));
    }

    fn activate_state(&mut self, choice: ObjectId, state: &'static [u8]) {
        let Some(extra) = self.extras.iter_mut().find(|e| e.node.id == choice) else {
            return;
        };
        extra.content = Content::Choice { state };
        let manager = extra.node.manager;
        let path = join(&extra.node.name, state);
        let group = join(&extra.node.name, b"");
        // The native state callbacks set the active state's sprite opacity directly,
        // including objects previously made transparent by the title's wildcard fade.
        for node in self.nodes_mut() {
            if node.manager != manager || !node.name.starts_with(&group) || !node.drawable() {
                continue;
            }
            let branch = node.name[group.len()..]
                .split(|&b| b == b'/')
                .next()
                .unwrap_or_default();
            if !STATES.contains(&branch) {
                continue;
            }
            let active = within(&node.name, &path);
            if active && !node.erased {
                node.opacity = 255;
            } else if branch != b"MouseUsual" {
                node.opacity = 0;
            }
            node.fade = None;
        }
        let processes: Vec<_> = self
            .extras
            .iter()
            .filter(|e| {
                e.node.manager == manager
                    && within(&e.node.name, &path)
                    && matches!(e.content, Content::Process { .. })
            })
            .map(|e| e.node.id)
            .collect();
        for id in processes {
            self.process_request(id, true);
        }
        for sound in self
            .sounds
            .objects
            .iter_mut()
            .filter(|s| s.manager == manager && within(&s.name, &path))
        {
            sound.playback = Playback::Playing;
        }
    }

    pub(super) fn finish_leaves(&mut self) {
        let finished: Vec<_> = self
            .extras
            .iter()
            .filter(|e| {
                matches!(
                    e.content,
                    Content::Choice {
                        state: b"MouseLeave"
                    }
                )
            })
            .map(|e| e.node.id)
            .collect();
        for id in finished {
            self.activate_state(id, b"MouseUsual");
        }
    }

    fn focus(&mut self, choice: Option<ObjectId>) {
        if self.focus == choice {
            return;
        }
        if let Some(old) = self.focus.take() {
            self.activate_state(old, b"MouseLeave");
        }
        if let Some(new) = choice {
            self.activate_state(new, b"MouseOver");
        }
        self.focus = choice;
    }

    fn choice_of(&self, node: &Node) -> Option<ObjectId> {
        let mut path = node.name.as_slice();
        loop {
            if let Some(n) = self
                .node_at(node.manager, path)
                .filter(|n| n.kind == Kind::Choice)
            {
                return Some(n.id);
            }
            path = parent(path)?;
        }
    }

    pub(super) fn choice_visible(&self, node: &Node) -> bool {
        let mut path = node.name.as_slice();
        while let Some(up) = parent(path) {
            if let Some(Content::Choice { state }) = self
                .extras
                .iter()
                .find(|e| e.node.manager == node.manager && e.node.name == up)
                .map(|e| &e.content)
            {
                let branch = &path[up.len() + 1..];
                if STATES.contains(&branch) && branch != *state {
                    return false;
                }
            }
            path = up;
        }
        true
    }

    fn default_hit_children<'a>(
        &'a self,
        choice: &Node,
    ) -> impl Iterator<Item = &'a Node> + use<'a> {
        let path = join(&choice.name, b"MouseUsual");
        let manager = choice.manager;
        self.nodes()
            .filter(move |n| n.manager == manager && n.drawable() && within(&n.name, &path))
    }

    pub fn pointer(&mut self, position: Option<(i32, i32)>) {
        let target = position.and_then(|(x, y)| {
            self.extras
                .iter()
                .filter(|e| matches!(e.content, Content::Choice { .. }))
                .flat_map(|e| {
                    self.default_hit_children(&e.node)
                        .map(move |node| (node, e.node.id))
                })
                .filter(|(node, _)| self.hit(node, x, y))
                .max_by_key(|(node, _)| (node.priority, node.id))
                .map(|(_, id)| id)
        });
        self.focus(target);
    }

    pub fn navigate(&mut self, direction: &[u8]) -> Option<(i32, i32)> {
        let direction = direction.to_ascii_uppercase();
        let origin = self.focus.or_else(|| {
            self.extras
                .iter()
                .find(|e| matches!(e.content, Content::Choice { .. }))
                .map(|e| e.node.id)
        })?;
        let target = self
            .default_hit_children(self.node(origin)?)
            .find_map(|n| self.links.get(&(n.id, direction.clone())))
            .and_then(|&id| self.node(id));
        if let Some(target) = target {
            let choice = self.choice_of(target)?;
            let (w, h) = self.dimensions(target);
            let center = (
                target.x.saturating_add(w / 2),
                target.y.saturating_add(h / 2),
            );
            self.focus(Some(choice));
            Some(center)
        } else {
            self.focus(Some(origin));
            None
        }
    }

    pub fn confirm_choice(&mut self) -> Option<Vec<u8>> {
        self.confirm_owned_choice().map(|(_, name)| name)
    }

    pub(crate) fn confirm_owned_choice(&mut self) -> Option<(u64, Vec<u8>)> {
        let id = self.focus?;
        self.activate_state(id, b"MouseClick");
        let choice = self.node(id)?;
        Some((choice.manager, choice.name.clone()))
    }
}
