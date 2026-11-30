use crate::scene::{
    exact_target, matches_target,
    time::{Ease, Tween},
    Kind, Node,
};
use crate::vfs::{Asset, Vfs};
use anyhow::{ensure, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Bgm,
    Se,
    Voice,
    Silent,
}

impl Category {
    fn parse(token: &[u8]) -> Option<Self> {
        // The constructor also accepts a digit immediately after the category.
        let end = token
            .iter()
            .position(u8::is_ascii_digit)
            .unwrap_or(token.len());
        match &token[..end] {
            b"BGM" => Some(Self::Bgm),
            b"SE" => Some(Self::Se),
            b"VOICE" => Some(Self::Voice),
            b"SILENT" => Some(Self::Silent),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Playback {
    Stopped,
    Playing,
    Paused,
}

pub struct Sound<'a> {
    pub(crate) node: crate::scene::Node,
    pub category: Category,
    pub asset: Option<Asset<'a>>,
    pub volume: i32,
    pub loop_points_ms: Option<(i32, i32)>,
    pub playback: Playback,
    pub looping: bool,
    pub disused: bool,
    volume_action: Option<Tween<1>>,
}

impl Sound<'_> {
    fn matches(&self, target: &[u8]) -> bool {
        matches_target(&self.name, self.alias.as_deref(), target)
    }
    pub(crate) fn set_volume(&mut self, now: u64, duration: i32, volume: i32, ease: Ease) {
        self.volume_action = Tween::new(now, duration, [self.volume], [volume], ease);
        if self.volume_action.is_none() {
            self.volume = volume;
        }
    }
}

/// The sound objects in the boot chapter's root scene, in creation order.
pub struct Sounds<'a> {
    vfs: &'a Vfs,
    pub(crate) objects: Vec<Sound<'a>>,
}

impl<'a> Sounds<'a> {
    pub fn new(vfs: &'a Vfs) -> Self {
        Self {
            vfs,
            objects: Vec::new(),
        }
    }

    pub fn objects(&self) -> &[Sound<'a>] {
        &self.objects
    }

    /// Look up the first matching sound in creation order.
    pub fn get(&self, target: &[u8]) -> Option<&Sound<'a>> {
        self.objects.iter().find(|sound| sound.matches(target))
    }

    fn find_asset(&self, path: &[u8]) -> Result<Option<Asset<'a>>> {
        let mut candidate = path.to_vec();
        for suffix in [b"".as_slice(), b".wav", b".ogg"] {
            candidate.truncate(path.len());
            candidate.extend_from_slice(suffix);
            if let Some(asset) = self.vfs.find(&candidate)? {
                return Ok(Some(asset));
            }
        }
        Ok(None)
    }

    pub(crate) fn load(
        &self,
        name: &[u8],
        category: &[u8],
        path: &[u8],
    ) -> Result<Option<Sound<'a>>> {
        if name.is_empty() || path.is_empty() {
            return Ok(None);
        }
        exact_target(name)?;
        ensure!(
            !name.starts_with(b"@"),
            "creating a sound by alias is pending"
        );
        let Some(category) = Category::parse(category) else {
            return Ok(None);
        };
        let asset = if category == Category::Silent {
            None
        } else {
            // A failed native constructor leaves any previous object in place.
            let Some(asset) = self.find_asset(path)? else {
                return Ok(None);
            };
            Some(asset)
        };
        Ok(Some(Sound {
            node: Node::new(name, Kind::Sound, 0, 0, 0),
            playback: Playback::Stopped,
            looping: false,
            disused: false,
            volume_action: None,
            category,
            asset,
            volume: 1000,
            loop_points_ms: None,
        }))
    }

    pub(crate) fn advance_to(&mut self, now: u64) {
        for sound in &mut self.objects {
            if let Some([v]) = Tween::advance(&mut sound.volume_action, now) {
                sound.volume = v;
            }
        }
    }
}

impl std::ops::Deref for Sound<'_> {
    type Target = crate::scene::Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}
