mod decode;
mod mixer;
#[cfg(target_os = "linux")]
mod sdl;

use crate::vfs::{Asset, Vfs};
use anyhow::Result;
use std::sync::atomic::{AtomicU64, Ordering};

pub use mixer::{
    centibels_to_linear, native_gain_linear, native_pan_gains, native_pcm_amplitude_16,
    native_pcm_amplitude_8, native_volume_centibels, SoftwareAudio, MIXER_SAMPLE_RATE,
};
#[cfg(target_os = "linux")]
pub use sdl::SdlAudio;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SoundId(pub u64);

impl SoundId {
    /// Allocate a globally unique audio track ID so concurrent gameplay and overlay scenes
    /// can never collide inside the shared [`AudioBackend`].
    pub fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Bgm,
    Se,
    Voice,
    Silent,
    Movie,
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
    /// Attach the decoded audio stream (MP2 / PCM) of a loose movie container to `id`.
    /// Returns `Ok(true)` if an audio stream was found and opened, or `Ok(false)` otherwise.
    fn create_movie_audio(&mut self, _id: SoundId, _path: &std::path::Path) -> Result<bool> {
        Ok(false)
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
    /// Advance deterministic headless playback to guest timestamp `now_ms`.
    /// Real-time backends (such as [`SdlAudio`]) leave this as a no-op.
    fn advance_to(&mut self, _now_ms: u64) {}
    /// Synchronize the backend's headless guest clock epoch without advancing streams
    /// (for example after `Load` restores an earlier `guest_time_ms`).
    fn sync_clock_ms(&mut self, _now_ms: u64) {}
    /// Total duration of the sound stream in milliseconds (`0` for `SILENT` or unknown).
    fn duration_ms(&self, _id: SoundId) -> u64 {
        0
    }
    /// Current stream cursor position in milliseconds.
    fn position_ms(&self, _id: SoundId) -> u64 {
        0
    }
    /// Remaining stream duration in milliseconds (`0` when stopped, `SILENT`, or unknown,
    /// matching native `0x461230`).
    fn remain_ms(&self, _id: SoundId) -> u64 {
        0
    }
    /// Estimated guest milliseconds until a non-looping playing sound naturally reaches EOF
    /// (accounting for playback frequency factor), or `None` if stopped, paused, looping, or unknown.
    fn time_until_eof_ms(&self, _id: SoundId) -> Option<u64> {
        None
    }
    fn amplitude(&self, _id: SoundId) -> u32 {
        0
    }
    fn is_playing(&self, _id: SoundId) -> bool {
        false
    }
    /// Atomically transition a currently playing sound to [`Playback::Paused`], returning `true`
    /// if paused or `false` if a playback-tracking backend had already stopped at EOF.
    ///
    /// Non-tracking backends (`!tracks_playback()`, e.g. `NullAudio`) unconditionally forward
    /// `set_playback(id, Playback::Paused)` and return `true`.
    fn pause_if_playing(&mut self, id: SoundId) -> bool {
        if self.tracks_playback() && !self.is_playing(id) {
            return false;
        }
        self.set_playback(id, Playback::Paused);
        true
    }
    /// Atomically read `(is_playing, position_ms)` so real-time backends cannot observe a
    /// half-transitioned EOF between separate calls.
    fn playback_state(&self, id: SoundId) -> (bool, u64) {
        let pos = self.position_ms(id);
        (self.is_playing(id), pos)
    }
    /// Returns `true` if this backend accurately reports active playback via [`Self::is_playing`].
    /// `NullAudio` returns `false` so headless scripts keep `Playing` sounds alive until `Stop`.
    fn tracks_playback(&self) -> bool {
        false
    }
    /// Number of currently allocated tracks in the backend (0 for stateless backends).
    fn track_count(&self) -> usize {
        0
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

#[cfg(test)]
mod tests;
