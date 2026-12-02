use crate::vfs::{Asset, Vfs};
use anyhow::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SoundId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Bgm,
    Se,
    Voice,
    Silent,
}

impl Category {
    pub fn parse(token: &[u8]) -> Option<Self> {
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

#[derive(Clone, Debug)]
pub struct SoundSource {
    pub category: Category,
    pub asset: Option<Asset>,
}

pub trait AudioBackend {
    fn create(&mut self, _id: SoundId, _src: &SoundSource) -> Result<()> {
        Ok(())
    }
    fn remove(&mut self, _id: SoundId) {}
    fn set_playback(&mut self, _id: SoundId, _p: Playback) {}
    fn set_volume(&mut self, _id: SoundId, _vol: i32) {}
    fn set_loop(&mut self, _id: SoundId, _looping: bool) {}
    fn set_loop_point(&mut self, _id: SoundId, _start_ms: i32, _end_ms: i32) {}
    fn seek_ms(&mut self, _id: SoundId, _ms: u64) {}
    fn set_pan(&mut self, _id: SoundId, _pan: i32) {}
    fn set_frequency(&mut self, _id: SoundId, _factor: i32) {}
    fn set_category_gain(&mut self, _cat: Category, _enabled: bool, _vol: i32) {}
    fn amplitude(&self, _id: SoundId) -> u32 {
        0
    }
    fn is_playing(&self, _id: SoundId) -> bool {
        false
    }
    /// Returns `true` if this backend accurately reports active playback via [`Self::is_playing`].
    /// `NullAudio` returns `false` so headless scripts keep `Playing` sounds alive until `Stop`.
    fn tracks_playback(&self) -> bool {
        false
    }
}

#[derive(Default)]
pub struct NullAudio;

impl AudioBackend for NullAudio {}

pub(crate) fn find_asset(vfs: &Vfs, path: &[u8]) -> Result<Option<Asset>> {
    let mut candidate = path.to_vec();
    for suffix in [b"".as_slice(), b".wav", b".ogg"] {
        candidate.truncate(path.len());
        candidate.extend_from_slice(suffix);
        if let Some(asset) = vfs.find(&candidate)? {
            return Ok(Some(asset));
        }
    }
    Ok(None)
}
