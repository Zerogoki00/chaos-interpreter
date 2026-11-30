use crate::vfs::{display_bytes, Asset, Vfs};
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
    pub category: Category,
    pub asset: Option<Asset<'a>>,
    pub volume: i32,
    pub loop_points_ms: Option<(i32, i32)>,
}

impl Sound<'_> {
    fn matches(&self, target: &[u8]) -> bool {
        match target.strip_prefix(b"@") {
            Some(alias) => self.alias.as_deref() == Some(alias),
            None => self.name == target,
        }
    }
}

/// The sound objects in the boot chapter's root scene, in creation order.
pub struct Sounds<'a> {
    vfs: &'a Vfs,
    objects: Vec<Sound<'a>>,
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

    pub fn get(&self, target: &[u8]) -> Option<&Sound<'a>> {
        self.objects.iter().find(|sound| sound.matches(target))
    }

    fn get_mut(&mut self, target: &[u8]) -> Option<&mut Sound<'a>> {
        self.objects.iter_mut().find(|sound| sound.matches(target))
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

    pub(crate) fn create(&mut self, name: &[u8], category: &[u8], path: &[u8]) -> Result<()> {
        exact_target(name)?;
        ensure!(
            !name.starts_with(b"@"),
            "creating a sound by alias is pending"
        );
        let Some(category) = Category::parse(category) else {
            return Ok(());
        };
        let asset = if category == Category::Silent {
            None
        } else {
            // A failed native constructor leaves any previous object in place.
            let Some(asset) = self.find_asset(path)? else {
                return Ok(());
            };
            Some(asset)
        };
        self.objects.retain(|sound| sound.name != name);
        self.objects.push(Sound {
            name: name.into(),
            alias: None,
            category,
            asset,
            volume: 1000,
            loop_points_ms: None,
        });
        Ok(())
    }

    pub(crate) fn set_volume(
        &mut self,
        target: &[u8],
        duration_ms: i32,
        volume: i32,
    ) -> Result<()> {
        exact_target(target)?;
        if let Some(sound) = self.get_mut(target) {
            ensure!(
                duration_ms == 0,
                "timed SetVolume is pending ({duration_ms} ms)"
            );
            sound.volume = volume;
        }
        Ok(())
    }

    pub(crate) fn set_alias(&mut self, target: &[u8], alias: &[u8]) -> Result<()> {
        exact_target(target)?;
        // Native SetAlias first clears the previous owner, then looks up the target.
        for sound in &mut self.objects {
            if sound.alias.as_deref() == Some(alias) {
                sound.alias = None;
            }
        }
        if let Some(sound) = self.get_mut(target) {
            sound.alias = Some(alias.into());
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
        if let Some(sound) = self.get_mut(target) {
            sound.loop_points_ms = Some((start_ms, end_ms));
        }
        Ok(())
    }
}

fn exact_target(target: &[u8]) -> Result<()> {
    ensure!(
        !target.contains(&b'*') && !target.contains(&b'/'),
        "scene hierarchy and wildcard selection are pending for {:?}",
        display_bytes(target)
    );
    Ok(())
}
