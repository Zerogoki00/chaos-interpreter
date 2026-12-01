use super::{exact_target, sprite_position, Kind, Node, Object, Scene, SceneScope};
use crate::image::ImageSurface;
use crate::movie::MovieDecoder;
use crate::sound::AudioBackend;
use anyhow::{Context, Result};
use std::ops::Deref;
use std::path::Path;

enum MovieClock {
    Playing { started_at: u64 },
    Paused { elapsed: u64 },
    Stopped,
}

/// A scene movie owns its decoder and presents the current sample through the sprite compositor.
pub struct Movie {
    pub(super) node: Node,
    decoder: MovieDecoder,
    pub looping: bool,
    clock: MovieClock,
    last_copy: u64,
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

    pub(super) fn advance_to(&mut self, now: u64) -> Result<()> {
        let MovieClock::Playing { started_at } = self.clock else {
            return Ok(());
        };
        // The DirectShow update at 0x456FC1 copies a new sample at most every 32 ms.
        if now - self.last_copy >= 32 {
            let elapsed = now - started_at;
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
                self.clock = if word == b"Play" {
                    MovieClock::Playing { started_at: now }
                } else {
                    MovieClock::Stopped
                };
            }
            (b"Pause", MovieClock::Playing { started_at }) => {
                self.clock = MovieClock::Paused {
                    elapsed: now - started_at,
                };
            }
            (b"Resume", MovieClock::Paused { elapsed }) => {
                self.clock = MovieClock::Playing {
                    started_at: now - elapsed,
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
                        decoder,
                        looping,
                        clock: MovieClock::Playing { started_at: now },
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
