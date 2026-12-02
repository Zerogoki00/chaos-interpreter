use super::{exact_target, sprite_position, Kind, Node, Object, Scene, SceneScope};
use crate::image::ImageSurface;
use crate::movie::MovieDecoder;
use crate::sound::AudioBackend;
use anyhow::{Context, Result};
use std::ops::Deref;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MovieClock {
    Playing { started_at: u64 },
    Paused { elapsed: u64 },
    Stopped,
}

/// A scene movie owns its decoder and presents the current sample through the sprite compositor.
pub struct Movie {
    pub(crate) node: Node,
    pub(crate) guest_path: Vec<u8>,
    pub(crate) packed_alpha: bool,
    decoder: MovieDecoder,
    pub looping: bool,
    pub(crate) clock: MovieClock,
    pub(crate) last_copy: u64,
}

impl Movie {
    pub fn path(&self) -> &Path {
        self.decoder.path()
    }

    pub fn surface(&self) -> &ImageSurface {
        self.decoder.surface()
    }

    pub fn frame_pts_us(&self) -> u64 {
        self.decoder.frame_pts_us()
    }

    pub fn is_playing(&self) -> bool {
        matches!(self.clock, MovieClock::Playing { .. })
    }

    /// Remaining time until the next sample tick (or known EOF) for a playing non-looping movie.
    pub fn remaining_ms(&self, now: u64) -> Option<u64> {
        match self.clock {
            MovieClock::Playing { started_at } if !self.looping => {
                let next_tick = self.last_copy.saturating_add(32);
                let by_tick = next_tick.saturating_sub(now).max(1);
                if let Some(end_ms) = self.decoder.known_end_ms() {
                    let end_at = started_at.saturating_add(end_ms);
                    if end_at <= now {
                        return Some(by_tick);
                    }
                    return Some(by_tick.min(end_at - now).max(1));
                }
                Some(by_tick)
            }
            _ => None,
        }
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
        now: u64,
    ) -> Result<Self> {
        let elapsed = match clock {
            MovieClock::Playing { started_at } => now.saturating_sub(started_at),
            MovieClock::Paused { elapsed } => elapsed,
            MovieClock::Stopped => 0,
        };
        decoder.sample(elapsed, looping)?;
        if matches!(clock, MovieClock::Playing { .. }) && decoder.finished() {
            clock = MovieClock::Stopped;
        }
        Ok(Self {
            node,
            guest_path,
            packed_alpha,
            decoder,
            looping,
            clock,
            last_copy,
        })
    }

    pub(super) fn advance_to(&mut self, now: u64) -> Result<()> {
        let MovieClock::Playing { started_at } = self.clock else {
            return Ok(());
        };
        // The DirectShow update at 0x456FC1 copies a new sample at most every 32 ms.
        if now.saturating_sub(self.last_copy) >= 32 {
            let elapsed = now.saturating_sub(started_at);
            self.decoder
                .sample(elapsed, self.looping)
                .with_context(|| {
                    format!("sampling movie {} at {elapsed} ms", self.path().display())
                })?;
            self.last_copy = now;
            if self.decoder.finished() {
                self.clock = MovieClock::Stopped;
            }
        }
        Ok(())
    }

    pub(super) fn request(&mut self, word: &[u8], now: u64) -> Result<()> {
        match (word, &self.clock) {
            (b"Stop", MovieClock::Stopped) => {}
            (b"Play" | b"Stop", _) => {
                self.decoder.sample(0, self.looping)?;
                self.last_copy = now;
                self.clock = if word == b"Play" && !self.decoder.finished() {
                    MovieClock::Playing { started_at: now }
                } else {
                    MovieClock::Stopped
                };
            }
            (b"Pause", MovieClock::Playing { started_at }) => {
                self.clock = MovieClock::Paused {
                    elapsed: now.saturating_sub(*started_at),
                };
            }
            (b"Resume", MovieClock::Paused { elapsed }) => {
                self.clock = MovieClock::Playing {
                    started_at: now.saturating_sub(*elapsed),
                };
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
        exact_target(name)?;
        if !self.can_create(scope.manager, name) {
            return Ok(());
        }
        let surface = decoder.surface();
        if let Some((x, y)) = sprite_position(x, y, surface.width, surface.height)? {
            let now = self.now;
            let clock = if !looping && decoder.finished() {
                MovieClock::Stopped
            } else {
                MovieClock::Playing { started_at: now }
            };
            self.insert_object(
                scope.manager,
                name,
                Kind::Movie,
                priority,
                x,
                y,
                audio,
                |node| {
                    Object::Movie(Box::new(Movie {
                        node,
                        guest_path: path.to_vec(),
                        packed_alpha,
                        decoder,
                        looping,
                        clock,
                        last_copy: now,
                    }))
                },
            );
        } else {
            self.remove_at(scope.manager, name, audio);
        }
        Ok(())
    }
}
