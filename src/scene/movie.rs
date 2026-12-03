use super::effects::{ShadeLevel, SurfaceFilter, ToneKind};
use super::{sprite_position, Kind, Node, Object, Scene, SceneScope};
use crate::image::ImageSurface;
use crate::movie::MovieDecoder;
use crate::sound::{AudioBackend, Playback, SoundId};
use anyhow::{Context, Result};
use std::ops::Deref;
use std::path::Path;
use std::rc::Rc;

/// Fullscreen foreground movie started by `MoviePlay(path, allowInterrupt)` (`0x40F150`, `0x4560C0`).
pub struct ForegroundMovie {
    pub guest_path: Vec<u8>,
    pub allow_interrupt: bool,
    pub saved_skip: i32,
    sound_id: SoundId,
    decoder: MovieDecoder,
    started_at: u64,
    last_copy: u64,
    has_audio: bool,
    pub(crate) menu_suspended: bool,
    pub(crate) audio_menu_suspended: bool,
}

impl ForegroundMovie {
    pub fn open(
        file: &Path,
        guest_path: Vec<u8>,
        allow_interrupt: bool,
        saved_skip: i32,
        now: u64,
        audio: &mut dyn AudioBackend,
    ) -> Result<Option<Self>> {
        let Some(decoder) = MovieDecoder::open(file, false)
            .with_context(|| format!("opening foreground movie {}", file.display()))?
        else {
            return Ok(None);
        };
        let sound_id = SoundId::next();
        let has_audio = audio.create_movie_audio(sound_id, file)?;
        if has_audio {
            audio.set_loop(sound_id, false);
            audio.set_playback(sound_id, Playback::Playing);
        }
        Ok(Some(Self {
            guest_path,
            allow_interrupt,
            saved_skip,
            sound_id,
            decoder,
            started_at: now,
            last_copy: now,
            has_audio,
            menu_suspended: false,
            audio_menu_suspended: false,
        }))
    }

    pub fn sound_id(&self) -> SoundId {
        self.sound_id
    }

    pub fn path(&self) -> &Path {
        self.decoder.path()
    }

    pub fn surface(&self) -> &ImageSurface {
        self.decoder.surface()
    }

    pub fn duration_ms(&self) -> Option<u64> {
        self.decoder.duration_ms()
    }

    pub fn is_finished(&self) -> bool {
        self.decoder.finished()
    }

    pub fn has_audio(&self) -> bool {
        self.has_audio
    }

    pub(crate) fn set_has_audio(&mut self, has_audio: bool) {
        self.has_audio = has_audio;
    }

    pub(crate) fn started_at(&self) -> u64 {
        self.started_at
    }

    pub(crate) fn last_copy(&self) -> u64 {
        self.last_copy
    }

    pub fn elapsed_ms(&self, now: u64) -> u64 {
        now.saturating_sub(self.started_at)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_restored(
        file: &Path,
        guest_path: Vec<u8>,
        allow_interrupt: bool,
        saved_skip: i32,
        started_at: u64,
        last_copy: u64,
        finished: bool,
        now: u64,
    ) -> Result<Self> {
        let mut decoder = MovieDecoder::open(file, false)
            .with_context(|| format!("restoring foreground movie {}", file.display()))?
            .with_context(|| format!("unrecognized foreground movie {}", file.display()))?;
        if finished {
            decoder.sample_foreground(u64::MAX)?;
        } else {
            let elapsed = now.saturating_sub(started_at);
            decoder.sample_foreground(elapsed)?;
        }
        Ok(Self {
            guest_path,
            allow_interrupt,
            saved_skip,
            sound_id: SoundId::next(),
            decoder,
            started_at,
            last_copy,
            has_audio: false,
            menu_suspended: false,
            audio_menu_suspended: false,
        })
    }

    pub fn next_deadline(&self, now: u64) -> Option<u64> {
        if self.decoder.finished() || self.menu_suspended {
            return None;
        }
        if let Some(dur) = self.decoder.duration_ms().filter(|&d| d > 0) {
            let end = self.started_at.saturating_add(dur);
            if end > now {
                return Some(end);
            }
            return Some(now.saturating_add(1));
        }
        Some(self.last_copy.saturating_add(32).max(now.saturating_add(1)))
    }

    pub fn advance_to(&mut self, now: u64, audio: &mut dyn AudioBackend) -> Result<()> {
        if self.decoder.finished() || self.menu_suspended {
            return Ok(());
        }
        let elapsed = now.saturating_sub(self.started_at);
        let past_known_end = self
            .decoder
            .duration_ms()
            .is_some_and(|dur| dur > 0 && elapsed >= dur);
        if past_known_end || now.saturating_sub(self.last_copy) >= 32 {
            self.decoder.sample_foreground(elapsed).with_context(|| {
                format!(
                    "sampling foreground movie {} at {elapsed} ms",
                    self.path().display()
                )
            })?;
            self.last_copy = now;
            if self.decoder.finished() && self.has_audio {
                audio.remove(self.sound_id);
                self.has_audio = false;
            }
        }
        Ok(())
    }

    pub fn stop(&mut self, audio: &mut dyn AudioBackend) {
        if self.has_audio {
            audio.remove(self.sound_id);
            self.has_audio = false;
        }
    }

    pub(crate) fn suspend_for_overlay(&mut self, audio: &mut dyn AudioBackend) {
        if !self.decoder.finished() && !self.menu_suspended {
            self.menu_suspended = true;
            self.audio_menu_suspended = self.has_audio && audio.pause_if_playing(self.sound_id);
        }
    }

    pub(crate) fn resume_from_overlay(&mut self, audio: &mut dyn AudioBackend) {
        if self.menu_suspended {
            self.menu_suspended = false;
            let resume_audio = std::mem::take(&mut self.audio_menu_suspended);
            if self.has_audio && resume_audio && !self.decoder.finished() {
                audio.set_playback(self.sound_id, Playback::Playing);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MovieClock {
    Playing { started_at: u64 },
    Paused { elapsed: u64 },
    Stopped,
}

/// A scene movie owns its decoder and presents the current sample through the sprite compositor.
pub struct Movie {
    pub(crate) node: Node,
    pub(crate) sound_id: SoundId,
    pub(crate) guest_path: Vec<u8>,
    pub(crate) packed_alpha: bool,
    decoder: MovieDecoder,
    pub looping: bool,
    pub(crate) clock: MovieClock,
    pub(crate) last_copy: u64,
    pub(crate) seek_offset_ms: u64,
    pub(crate) last_audio_loop: u64,
    pub(crate) has_audio: bool,
    pub(crate) menu_suspended: bool,
    pub(crate) audio_menu_suspended: bool,
    pub(crate) audio_paused: bool,
    pub(crate) filtered_surface: Option<Rc<ImageSurface>>,
    pub(crate) filter: SurfaceFilter,
}

impl Movie {
    pub fn sound_id(&self) -> SoundId {
        self.sound_id
    }

    pub fn has_audio(&self) -> bool {
        self.has_audio
    }

    pub fn path(&self) -> &Path {
        self.decoder.path()
    }

    pub fn surface(&self) -> &ImageSurface {
        self.filtered_surface
            .as_deref()
            .unwrap_or_else(|| self.decoder.surface())
    }

    pub fn tone(&self) -> Option<ToneKind> {
        self.filter.tone
    }

    pub fn shade(&self) -> Option<ShadeLevel> {
        self.filter.shade
    }

    pub(crate) fn restore_filter(&mut self, mut filter: SurfaceFilter) {
        if filter.is_empty() {
            self.filtered_surface = None;
            self.filter.reset();
            return;
        }
        let mut surface = Rc::new(self.decoder.surface().clone_fresh());
        filter.rebuild(&mut surface);
        self.filter = filter;
        self.filtered_surface = Some(surface);
    }

    pub(crate) fn set_tone(&mut self, tone: Option<ToneKind>) {
        if tone.is_none() && self.filtered_surface.is_none() {
            self.filter.reset();
            return;
        }
        let surface = self
            .filtered_surface
            .get_or_insert_with(|| Rc::new(self.decoder.surface().clone_fresh()));
        self.filter.set_tone(surface, tone);
        if self.filter.is_empty() {
            self.filtered_surface = None;
        }
    }

    pub(crate) fn set_shade(&mut self, shade: Option<ShadeLevel>) {
        if shade.is_none() && self.filtered_surface.is_none() {
            self.filter.reset();
            return;
        }
        let surface = self
            .filtered_surface
            .get_or_insert_with(|| Rc::new(self.decoder.surface().clone_fresh()));
        self.filter.set_shade(surface, shade);
        if self.filter.is_empty() {
            self.filtered_surface = None;
        }
    }

    pub fn frame_pts_us(&self) -> u64 {
        self.decoder.frame_pts_us()
    }

    pub fn is_playing(&self) -> bool {
        matches!(self.clock, MovieClock::Playing { .. })
    }

    pub fn is_finished(&self) -> bool {
        self.decoder.finished()
    }

    /// Known movie stream duration in milliseconds (from video stream header or observed EOF).
    pub fn duration_ms(&self) -> Option<u64> {
        self.decoder.duration_ms()
    }

    /// Current logical stream cursor in milliseconds for `RemainTime` / `PassageTime` (`0x456AC0`).
    pub fn position_ms(&self, now: u64) -> u64 {
        let raw = match self.clock {
            MovieClock::Playing { started_at } => now
                .saturating_sub(started_at)
                .saturating_add(self.seek_offset_ms),
            MovieClock::Paused { elapsed } => elapsed,
            MovieClock::Stopped => {
                if self.decoder.finished() {
                    return self.duration_ms().unwrap_or(0);
                }
                self.seek_offset_ms
            }
        };
        if self.looping {
            if let Some((_, wrapped_ms)) = self.decoder.loop_position(raw) {
                return wrapped_ms;
            }
        }
        match self.duration_ms() {
            Some(dur) if dur > 0 && self.looping => raw % dur,
            Some(dur) => raw.min(dur),
            None => raw,
        }
    }

    /// Remaining time until the next 32 ms sample tick for a playing non-looping movie.
    pub fn remaining_ms(&self, now: u64) -> Option<u64> {
        match self.clock {
            MovieClock::Playing { .. } if !self.looping => {
                let next_tick = self.last_copy.saturating_add(32);
                Some(next_tick.saturating_sub(now).max(1))
            }
            _ => None,
        }
    }

    pub(crate) fn sync_audio_loop_cursor(&mut self, now: u64) {
        if !self.looping {
            self.last_audio_loop = 0;
            return;
        }
        let elapsed = match self.clock {
            MovieClock::Playing { started_at } => now
                .saturating_sub(started_at)
                .saturating_add(self.seek_offset_ms),
            MovieClock::Paused { elapsed } => elapsed,
            MovieClock::Stopped => self.seek_offset_ms,
        };
        self.last_audio_loop = self
            .decoder
            .loop_position(elapsed)
            .map_or(0, |(idx, _)| idx);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_restored(
        node: Node,
        guest_path: Vec<u8>,
        packed_alpha: bool,
        mut decoder: MovieDecoder,
        looping: bool,
        mut clock: MovieClock,
        last_copy: u64,
        mut seek_offset_ms: u64,
        finished: bool,
        now: u64,
    ) -> Result<Self> {
        let mut last_audio_loop = 0u64;
        if finished && !looping && matches!(clock, MovieClock::Stopped) {
            decoder.sample(u64::MAX, false)?;
            seek_offset_ms = 0;
        } else {
            let elapsed = match clock {
                MovieClock::Playing { started_at } => {
                    let delta = if last_copy >= started_at {
                        last_copy - started_at
                    } else {
                        now.saturating_sub(started_at)
                    };
                    delta.saturating_add(seek_offset_ms)
                }
                MovieClock::Paused { elapsed } => elapsed,
                MovieClock::Stopped => seek_offset_ms,
            };
            decoder.sample(elapsed, looping)?;
            if looping {
                last_audio_loop = decoder.loop_position(elapsed).map_or(0, |(idx, _)| idx);
            }
            if matches!(clock, MovieClock::Playing { .. }) && decoder.finished() {
                clock = MovieClock::Stopped;
                seek_offset_ms = 0;
            }
        }
        Ok(Self {
            node,
            sound_id: SoundId::next(),
            guest_path,
            packed_alpha,
            decoder,
            looping,
            clock,
            last_copy,
            seek_offset_ms,
            last_audio_loop,
            has_audio: false,
            menu_suspended: false,
            audio_menu_suspended: false,
            audio_paused: false,
            filtered_surface: None,
            filter: SurfaceFilter::default(),
        })
    }

    pub(super) fn suspend_for_overlay(&mut self, audio: &mut dyn AudioBackend) {
        if matches!(self.clock, MovieClock::Playing { .. }) && !self.menu_suspended {
            self.menu_suspended = true;
            self.audio_menu_suspended = self.has_audio && audio.pause_if_playing(self.sound_id());
        }
    }

    pub(super) fn resume_from_overlay(&mut self, audio: &mut dyn AudioBackend) {
        if self.menu_suspended {
            self.menu_suspended = false;
            let resume_audio = std::mem::take(&mut self.audio_menu_suspended);
            if self.has_audio && resume_audio && matches!(self.clock, MovieClock::Playing { .. }) {
                audio.set_playback(self.sound_id(), Playback::Playing);
            }
        }
    }

    pub(super) fn advance_to(&mut self, now: u64, audio: &mut dyn AudioBackend) -> Result<()> {
        if self.menu_suspended {
            return Ok(());
        }
        let MovieClock::Playing { started_at } = self.clock else {
            return Ok(());
        };
        // The DirectShow update at 0x456FC1 copies a new sample at most every 32 ms.
        if now.saturating_sub(self.last_copy) >= 32 {
            let elapsed = now
                .saturating_sub(started_at)
                .saturating_add(self.seek_offset_ms);
            self.decoder
                .sample(elapsed, self.looping)
                .with_context(|| {
                    format!("sampling movie {} at {elapsed} ms", self.path().display())
                })?;
            // Native DirectShow overwrites the movie's sprite surface with the freshly decoded frame.
            self.filtered_surface = None;
            self.filter.reset();
            self.last_copy = now;
            if self.decoder.finished() {
                self.clock = MovieClock::Stopped;
                self.seek_offset_ms = 0;
                self.last_audio_loop = 0;
                if self.has_audio {
                    audio.set_playback(self.sound_id(), Playback::Stopped);
                }
            } else if self.looping && self.has_audio {
                // Re-sync movie audio on every video loop wrap (mirroring DirectShow's single-graph
                // `EC_COMPLETE` rewind) so slight video/audio container duration differences
                // (e.g. `mv雨01.ngs` 5038 ms video vs 5015 ms audio) never accumulate drift.
                if let Some((loop_idx, sync_ms)) = self.decoder.loop_position(elapsed) {
                    if loop_idx != self.last_audio_loop {
                        self.last_audio_loop = loop_idx;
                        audio.seek_ms(self.sound_id(), sync_ms);
                        audio.set_playback(self.sound_id(), Playback::Playing);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn seek_ms(
        &mut self,
        ms: u64,
        now: u64,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        // Native `0x4433C9` ignores `SetStream` at or beyond `movie.duration_ms`.
        let applied = self
            .decoder
            .seek_within_duration(ms, self.looping)
            .with_context(|| format!("seeking movie {} to {ms} ms", self.path().display()))?;
        if !applied {
            return Ok(());
        }
        self.filtered_surface = None;
        self.filter.reset();
        self.last_copy = now;
        self.last_audio_loop = if self.looping {
            self.decoder.loop_position(ms).map_or(0, |(idx, _)| idx)
        } else {
            0
        };
        match self.clock {
            MovieClock::Playing { .. } => {
                if self.decoder.finished() {
                    self.clock = MovieClock::Stopped;
                    self.seek_offset_ms = 0;
                    self.last_audio_loop = 0;
                    self.audio_menu_suspended = false;
                    self.audio_paused = false;
                    if self.has_audio {
                        audio.set_playback(self.sound_id(), Playback::Stopped);
                    }
                } else {
                    self.clock = MovieClock::Playing { started_at: now };
                    self.seek_offset_ms = ms;
                    if self.has_audio {
                        let id = self.sound_id();
                        audio.seek_ms(id, ms);
                        if self.menu_suspended {
                            let dur = audio.duration_ms(id);
                            if dur == 0 || ms < dur {
                                audio.set_playback(id, Playback::Paused);
                                self.audio_menu_suspended = true;
                            } else {
                                audio.set_playback(id, Playback::Stopped);
                                self.audio_menu_suspended = false;
                            }
                        } else {
                            // Restart audio if it had reached EOF in a shorter-audio tail before
                            // seeking back to `ms < a_dur` (and cleanly stop if `ms >= a_dur`).
                            audio.set_playback(id, Playback::Playing);
                        }
                    }
                }
            }
            MovieClock::Paused { .. } => {
                self.clock = MovieClock::Paused { elapsed: ms };
                self.seek_offset_ms = 0;
                if self.has_audio {
                    let id = self.sound_id();
                    audio.seek_ms(id, ms);
                    let dur = audio.duration_ms(id);
                    if dur == 0 || ms < dur {
                        audio.set_playback(id, Playback::Paused);
                        self.audio_paused = true;
                    } else {
                        audio.set_playback(id, Playback::Stopped);
                        self.audio_paused = false;
                    }
                }
            }
            MovieClock::Stopped => {
                self.seek_offset_ms = ms;
                self.audio_paused = false;
                if self.has_audio {
                    audio.seek_ms(self.sound_id(), ms);
                }
            }
        }
        Ok(())
    }

    pub(super) fn request(
        &mut self,
        word: &[u8],
        now: u64,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        match (word, &self.clock) {
            // Native `0x456910` (`Movie::Stop`) returns immediately when already Stopped.
            (b"Stop", MovieClock::Stopped) => {}
            (b"Play" | b"Stop", _) => {
                self.decoder.sample(0, self.looping)?;
                self.filtered_surface = None;
                self.filter.reset();
                self.last_copy = now;
                self.seek_offset_ms = 0;
                self.last_audio_loop = 0;
                self.audio_menu_suspended = false;
                self.audio_paused = false;
                self.clock = if word == b"Play" && !self.decoder.finished() {
                    if self.has_audio {
                        audio.seek_ms(self.sound_id(), 0);
                        audio.set_playback(self.sound_id(), Playback::Playing);
                    }
                    MovieClock::Playing { started_at: now }
                } else {
                    if self.has_audio {
                        audio.set_playback(self.sound_id(), Playback::Stopped);
                    }
                    MovieClock::Stopped
                };
            }
            (b"Pause", MovieClock::Playing { started_at }) => {
                self.clock = MovieClock::Paused {
                    elapsed: now
                        .saturating_sub(*started_at)
                        .saturating_add(self.seek_offset_ms),
                };
                self.seek_offset_ms = 0;
                self.audio_paused = self.has_audio && audio.pause_if_playing(self.sound_id());
            }
            (b"Resume", MovieClock::Paused { elapsed }) => {
                self.seek_offset_ms = *elapsed;
                self.last_audio_loop = if self.looping {
                    self.decoder
                        .loop_position(*elapsed)
                        .map_or(0, |(idx, _)| idx)
                } else {
                    0
                };
                self.clock = MovieClock::Playing { started_at: now };
                let resume_audio = std::mem::take(&mut self.audio_paused);
                if self.has_audio && resume_audio {
                    audio.set_playback(self.sound_id(), Playback::Playing);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Deref for Movie {
    type Target = Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}

impl Scene {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_movie(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority: i32,
        [x, y]: [&[u8]; 2],
        looping: bool,
        packed_alpha: bool,
        path: &[u8],
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        if path.is_empty() || name.is_empty() {
            return Ok(());
        }
        let Some(file) = self.vfs.find_loose(path)? else {
            return Ok(());
        };
        let Some(decoder) = MovieDecoder::open(&file, packed_alpha)
            .with_context(|| format!("opening scene movie {}", file.display()))?
        else {
            return Ok(());
        };
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }
        let surface = decoder.surface();
        let parent = self.parent_placement(target_manager, &canonical_name);
        if let Some((x, y)) = sprite_position(x, y, surface.width, surface.height, parent, true)? {
            let now = self.now;
            let clock = if !looping && decoder.finished() {
                MovieClock::Stopped
            } else {
                MovieClock::Playing { started_at: now }
            };
            let sound_id = SoundId::next();
            let has_audio = audio.create_movie_audio(sound_id, &file)?;
            if has_audio {
                // Looping movie audio is re-synced by `Movie::advance_to` on every video wrap
                // rather than looping independently at the audio stream's own length.
                audio.set_loop(sound_id, false);
                if matches!(clock, MovieClock::Playing { .. }) {
                    audio.set_playback(sound_id, Playback::Playing);
                }
            }
            self.insert_object(
                target_manager,
                &canonical_name,
                Kind::Movie,
                priority,
                x,
                y,
                audio,
                |node| {
                    Object::Movie(Box::new(Movie {
                        node,
                        sound_id,
                        guest_path: path.to_vec(),
                        packed_alpha,
                        decoder,
                        looping,
                        clock,
                        last_copy: now,
                        seek_offset_ms: 0,
                        last_audio_loop: 0,
                        has_audio,
                        menu_suspended: false,
                        audio_menu_suspended: false,
                        audio_paused: false,
                        filtered_surface: None,
                        filter: SurfaceFilter::default(),
                    }))
                },
            );
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
        }
        Ok(())
    }
}
