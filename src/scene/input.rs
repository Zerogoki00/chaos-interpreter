use super::hierarchy::Content;
use super::node::{join, parent, within};
use super::{Kind, Scene};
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
        self.focus.as_deref()
    }
    pub fn take_process_events(&mut self) -> Vec<ProcessEvent> {
        std::mem::take(&mut self.events)
    }

    pub(super) fn process_request(&mut self, name: &[u8], start: bool) {
        let Some(Content::Process { function }) = self
            .extras
            .iter()
            .find(|e| e.node.name == name)
            .map(|e| &e.content)
        else {
            return;
        };
        self.events.push(if start {
            ProcessEvent::Start {
                object: name.into(),
                function: function.clone(),
            }
        } else {
            ProcessEvent::Stop {
                object: name.into(),
            }
        });
    }

    fn activate_state(&mut self, choice: &[u8], state: &'static [u8]) {
        if let Some(extra) = self.extras.iter_mut().find(|e| e.node.name == choice) {
            extra.content = Content::Choice { state };
        }
        let path = join(choice, state);
        let group = join(choice, b"");
        // The native state callbacks set the active state's sprite opacity directly,
        // including objects previously made transparent by the title's wildcard fade.
        for node in self.nodes_mut() {
            if !node.name.starts_with(&group) || !node.drawable() {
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
            .filter(|e| within(&e.node.name, &path) && matches!(e.content, Content::Process { .. }))
            .map(|e| e.node.name.clone())
            .collect();
        for name in processes {
            self.process_request(&name, true);
        }
        for sound in self
            .sounds
            .objects
            .iter_mut()
            .filter(|s| within(&s.name, &path))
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
            .map(|e| e.node.name.clone())
            .collect();
        for path in finished {
            self.activate_state(&path, b"MouseUsual");
        }
    }

    fn focus(&mut self, choice: Option<Vec<u8>>) {
        if self.focus == choice {
            return;
        }
        if let Some(old) = self.focus.take() {
            self.activate_state(&old, b"MouseLeave");
        }
        if let Some(new) = choice.as_deref() {
            self.activate_state(new, b"MouseOver");
        }
        self.focus = choice;
    }

    fn choice_of(&self, mut path: &[u8]) -> Option<Vec<u8>> {
        loop {
            if self.node(path).is_some_and(|n| n.kind == Kind::Choice) {
                return Some(path.to_vec());
            }
            path = parent(path)?;
        }
    }

    pub(super) fn choice_visible(&self, name: &[u8]) -> bool {
        let mut path = name;
        while let Some(up) = parent(path) {
            if let Some(Content::Choice { state }) = self
                .extras
                .iter()
                .find(|e| e.node.name == up)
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

    fn default_hit_children<'a>(&'a self, choice: &[u8]) -> impl Iterator<Item = &'a super::Node> {
        let path = join(choice, b"MouseUsual");
        self.nodes()
            .filter(move |n| n.drawable() && within(&n.name, &path))
    }

    pub fn pointer(&mut self, position: Option<(i32, i32)>) {
        let target = position.and_then(|(x, y)| {
            self.extras
                .iter()
                .filter(|e| matches!(e.content, Content::Choice { .. }))
                .flat_map(|e| {
                    self.default_hit_children(&e.node.name)
                        .map(move |node| (node, &e.node.name))
                })
                .filter(|(node, _)| self.hit(node, x, y))
                .max_by_key(|(node, _)| (node.priority, node.order))
                .map(|(_, path)| path.clone())
        });
        self.focus(target);
    }

    pub fn navigate(&mut self, direction: &[u8]) -> Option<(i32, i32)> {
        let direction = direction.to_ascii_uppercase();
        let origin = self.focus.clone().or_else(|| {
            self.extras
                .iter()
                .find(|e| matches!(e.content, Content::Choice { .. }))
                .map(|e| e.node.name.clone())
        })?;
        let target = self
            .default_hit_children(&origin)
            .find_map(|n| self.links.get(&(n.name.clone(), direction.clone())))
            .and_then(|path| self.node(path));
        if let Some(target) = target {
            let choice = self.choice_of(&target.name)?;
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
        let choice = self.focus.clone()?;
        self.activate_state(&choice, b"MouseClick");
        Some(choice)
    }
}
