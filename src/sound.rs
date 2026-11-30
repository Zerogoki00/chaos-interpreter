use crate::scene::{exact_target, matches_target};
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

pub struct Sound<'a> {
    pub name: Vec<u8>,
    pub alias: Option<Vec<u8>>,
    /// A locked scene object survives a same-name creation.
    pub locked: bool,
    pub category: Category,
    pub asset: Option<Asset<'a>>,
    pub volume: i32,
    pub loop_points_ms: Option<(i32, i32)>,
}

impl Sound<'_> {
    fn matches(&self, target: &[u8]) -> bool {
        matches_target(&self.name, self.alias.as_deref(), target)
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

    fn matching_mut<'s>(&'s mut self, target: &'s [u8]) -> impl Iterator<Item = &'s mut Sound<'a>> {
        self.objects
            .iter_mut()
            .filter(move |sound| sound.matches(target))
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
            name: name.into(),
            alias: None,
            locked: false,
            category,
            asset,
            volume: 1000,
            loop_points_ms: None,
        }))
    }

    pub(crate) fn set_volume(
        &mut self,
        target: &[u8],
        duration_ms: i32,
        volume: i32,
    ) -> Result<()> {
        exact_target(target)?;
        for sound in self.matching_mut(target) {
            ensure!(
                duration_ms == 0,
                "timed SetVolume is pending ({duration_ms} ms)"
            );
            sound.volume = volume;
        }
        Ok(())
    }

    pub(crate) fn set_loop_point(
        &mut self,
        target: &[u8],
        start_ms: i32,
        end_ms: i32,
    ) -> Result<()> {
        exact_target(target)?;
        for sound in self.matching_mut(target) {
            sound.loop_points_ms = Some((start_ms, end_ms));
        }
        Ok(())
    }
}
