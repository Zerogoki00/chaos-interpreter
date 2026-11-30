use crate::vfs::{display_bytes, Asset, Vfs};
use anyhow::{bail, ensure, Context, Result};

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
        match target.strip_prefix(b"@") {
            // A bare @ matches every node whose native alias buffer is empty.
            Some(alias) => self.alias.as_deref().unwrap_or_default() == alias,
            None => !target.is_empty() && self.name == target,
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

    pub(crate) fn create(&mut self, name: &[u8], category: &[u8], path: &[u8]) -> Result<()> {
        if name.is_empty() || path.is_empty() {
            return Ok(());
        }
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
        if let Some(index) = self.objects.iter().position(|sound| sound.name == name) {
            if self.objects[index].locked {
                return Ok(());
            }
            self.objects.remove(index);
        }
        self.objects.push(Sound {
            name: name.into(),
            alias: None,
            locked: false,
            category,
            asset,
            volume: 1000,
            loop_points_ms: None,
        });
        Ok(())
    }

    pub(crate) fn request(&mut self, target: &[u8], verb: Option<&[u8]>) -> Result<()> {
        exact_target(target)?;
        // The native callbacks compare case-sensitive words terminated by space, tab or NUL.
        let word = verb.and_then(|bytes| bytes.split(|b| matches!(b, b' ' | b'\t' | 0)).next());
        for sound in self.matching_mut(target) {
            let word = word.context("missing Request argument 2")?;
            match word {
                b"Lock" => sound.locked = true,
                b"UnLock" => sound.locked = false,
                b"Play" | b"Stop" | b"Pause" | b"Resume" | b"CompulsorySuspend"
                | b"EntrustSuspend" | b"Erase" | b"Enter" | b"Disused" | b"Hideable" => {
                    bail!("sound request {} is pending", display_bytes(word))
                }
                // A sound has no drawable surface. Unrecognized verbs also fall through its callbacks.
                _ => {}
            }
        }
        Ok(())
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

    pub(crate) fn set_alias(&mut self, target: &[u8], alias: Option<&[u8]>) -> Result<()> {
        if target.is_empty() {
            return Ok(());
        }
        exact_target(target)?;
        let alias = alias.context("missing SetAlias argument 2")?;
        // Native SetAlias first clears the previous owner, then looks up the target.
        for sound in &mut self.objects {
            if sound.alias.as_deref() == Some(alias) {
                sound.alias = None;
            }
        }
        for sound in self.matching_mut(target) {
            sound.alias = (!alias.is_empty()).then(|| alias.into());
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

fn exact_target(target: &[u8]) -> Result<()> {
    ensure!(
        !target.contains(&b'*') && !target.contains(&b'/'),
        "scene hierarchy and wildcard selection are pending for {:?}",
        display_bytes(target)
    );
    Ok(())
}
