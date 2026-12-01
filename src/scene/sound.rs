use super::time::{Ease, Tween};
use super::{Node, Object, Scene};
use crate::sound::{Category, Playback, SoundId};
use crate::vfs::Asset;
use std::ops::Deref;

pub struct Sound {
    pub(crate) node: Node,
    pub category: Category,
    pub asset: Option<Asset>,
    pub volume: i32,
    pub loop_points_ms: Option<(i32, i32)>,
    pub playback: Playback,
    pub looping: bool,
    pub disused: bool,
    pub(super) volume_action: Option<Tween<1>>,
}

impl Sound {
    pub fn sound_id(&self) -> SoundId {
        SoundId(self.node.id.0)
    }

    pub(super) fn set_volume(&mut self, now: u64, duration: i32, volume: i32, ease: Ease) -> bool {
        self.volume_action = Tween::changing(now, duration, [self.volume], [volume], ease);
        if self.volume_action.is_none() {
            self.volume = volume;
            true
        } else {
            false
        }
    }
}

impl Deref for Sound {
    type Target = Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}

/// Read-only view of the sound objects in a scene, in creation order.
#[derive(Clone, Copy)]
pub struct Sounds<'a>(pub(super) &'a Scene);

impl<'a> Sounds<'a> {
    pub fn objects(&self) -> Vec<&'a Sound> {
        self.0
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Sound(sound) => Some(sound),
                _ => None,
            })
            .collect()
    }

    /// Look up the first matching sound in creation order.
    pub fn get(&self, target: &[u8]) -> Option<&'a Sound> {
        self.0.objects.values().find_map(|obj| match obj {
            Object::Sound(sound) if self.0.matches(&sound.node, target, None) => Some(sound),
            _ => None,
        })
    }
}
