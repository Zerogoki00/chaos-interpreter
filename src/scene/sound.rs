use super::time::{Ease, Tween};
use super::{Node, Object, Scene};
use crate::sound::{Category, Playback, SoundId};
use crate::vfs::Asset;
use std::ops::Deref;

pub struct Sound {
    pub(crate) node: Node,
    pub(crate) sound_id: SoundId,
    pub category: Category,
    pub guest_path: Vec<u8>,
    pub asset: Option<Asset>,
    pub volume: i32,
    pub pan: i32,
    pub frequency: i32,
    pub loop_points_ms: Option<(i32, i32)>,
    pub playback: Playback,
    pub(crate) backend_playing: bool,
    pub looping: bool,
    /// Native `[sound + 0x140]`: set by `Request(..., CompulsorySuspend)` and cleared by
    /// `Request(..., EntrustSuspend)`.
    pub compulsory_suspend: bool,
    /// Native state `20` (`0x43A640` / `0x43A720`): paused because an overlay menu opened.
    pub(crate) menu_suspended: bool,
    /// Stream cursor position (ms) restored from a save snapshot and applied during `sync_all_audio`.
    pub(crate) restored_position_ms: u64,
    pub(crate) volume_action: Option<Tween<1>>,
    pub(crate) pan_action: Option<Tween<1>>,
    pub(crate) frequency_action: Option<Tween<1>>,
}

impl Sound {
    pub fn sound_id(&self) -> SoundId {
        self.sound_id
    }

    /// Native `0x43A6CB`: BGM keeps playing in overlay menus unless marked `CompulsorySuspend`;
    /// SE and VOICE always suspend regardless of `EntrustSuspend`.
    pub fn suspends_in_menu(&self) -> bool {
        self.compulsory_suspend || matches!(self.category, Category::Se | Category::Voice)
    }

    pub(super) fn set_volume(&mut self, now: u64, duration: i32, volume: i32, ease: Ease) -> bool {
        let volume = volume.clamp(0, 1000);
        self.volume_action = Tween::changing(now, duration, [self.volume], [volume], ease);
        if self.volume_action.is_none() {
            self.volume = volume;
            true
        } else {
            false
        }
    }

    pub(super) fn set_pan(&mut self, now: u64, duration: i32, pan: i32, ease: Ease) -> bool {
        let pan = pan.clamp(-1000, 1000);
        self.pan_action = Tween::changing(now, duration, [self.pan], [pan], ease);
        if self.pan_action.is_none() {
            self.pan = pan;
            true
        } else {
            false
        }
    }

    pub(super) fn set_frequency(
        &mut self,
        now: u64,
        duration: i32,
        frequency: i32,
        ease: Ease,
    ) -> bool {
        let frequency = frequency.max(1);
        self.frequency_action = Tween::changing(now, duration, [self.frequency], [frequency], ease);
        if self.frequency_action.is_none() {
            self.frequency = frequency;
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
