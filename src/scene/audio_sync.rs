use super::{MovieClock, Object, Scene};
use crate::sound::{find_asset, AudioBackend, Category, Playback, SoundSource};
use anyhow::Result;

impl Scene {
    pub(crate) fn snapshot_audio_positions(&mut self, audio: &dyn AudioBackend) {
        for obj in self.objects.values_mut() {
            match obj {
                Object::Sound(sound) => {
                    let id = sound.sound_id();
                    let (playing, pos) = audio.playback_state(id);
                    if sound.menu_suspended {
                        // Track is intentionally paused by overlay mode (`0x43A640`); keep
                        // logical `Playback::Playing` intact for snapshots taken from `sys_save`.
                        sound.restored_position_ms = pos;
                    } else if sound.playback == Playback::Playing
                        && (sound.backend_playing || audio.tracks_playback())
                        && !playing
                    {
                        sound.playback = Playback::Stopped;
                        sound.backend_playing = false;
                        sound.restored_position_ms = 0;
                    } else {
                        sound.restored_position_ms = pos;
                    }
                }
                Object::Text(text) if text.voice_audio_active => {
                    let (playing, pos) = audio.playback_state(text.sound_id());
                    text.restored_voice_playing = playing || text.voice_menu_suspended;
                    text.restored_voice_pos_ms = pos;
                }
                _ => {}
            }
        }
    }

    pub(crate) fn clear_all_audio(&self, audio: &mut dyn AudioBackend) {
        for obj in self.objects.values() {
            match obj {
                Object::Sound(sound) => audio.remove(sound.sound_id()),
                Object::Text(text) if text.voice_audio_active => audio.remove(text.sound_id()),
                Object::Movie(movie) if movie.has_audio => audio.remove(movie.sound_id()),
                Object::Backlog(bv) => {
                    if let Some(sid) = bv.replay_sound_id {
                        audio.remove(sid);
                    }
                }
                _ => {}
            }
        }
        if let Some(fg) = &self.foreground_movie {
            audio.remove(fg.sound_id());
        }
    }

    /// Pause gameplay movies, text voices, and `suspends_in_menu()` sounds when entering
    /// overlay mode `400` (`0x43A640`). Live BGM without `CompulsorySuspend` keeps playing.
    pub(crate) fn suspend_for_overlay(&mut self, audio: &mut dyn AudioBackend) {
        for obj in self.objects.values_mut() {
            match obj {
                Object::Sound(sound) => {
                    if sound.playback == Playback::Playing
                        && sound.suspends_in_menu()
                        && !sound.menu_suspended
                    {
                        let id = sound.sound_id();
                        if sound.backend_playing
                            && !audio.tracks_playback()
                            && !audio.is_playing(id)
                        {
                            sound.playback = Playback::Stopped;
                            sound.backend_playing = false;
                        } else if audio.pause_if_playing(id) {
                            sound.menu_suspended = true;
                            sound.backend_playing = false;
                        } else {
                            sound.playback = Playback::Stopped;
                            sound.backend_playing = false;
                        }
                    }
                }
                Object::Text(text) => {
                    if text.voice_audio_active
                        && !text.voice_menu_suspended
                        && audio.pause_if_playing(text.sound_id())
                    {
                        text.voice_menu_suspended = true;
                    }
                }
                Object::Movie(movie) => {
                    movie.suspend_for_overlay(audio);
                }
                Object::Backlog(bv) => {
                    if let Some(sid) = bv.replay_sound_id {
                        if !bv.replay_suspended && audio.pause_if_playing(sid) {
                            bv.replay_suspended = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(fg) = &mut self.foreground_movie {
            fg.suspend_for_overlay(audio);
        }
    }

    /// Resume only the items suspended by `suspend_for_overlay` (`0x43A720`).
    pub(crate) fn resume_from_overlay(&mut self, audio: &mut dyn AudioBackend) {
        for obj in self.objects.values_mut() {
            match obj {
                Object::Sound(sound) => {
                    if sound.menu_suspended {
                        sound.menu_suspended = false;
                        if sound.playback == Playback::Playing {
                            let id = sound.sound_id();
                            audio.set_playback(id, Playback::Playing);
                            sound.backend_playing = audio.is_playing(id);
                            if audio.tracks_playback() && !sound.backend_playing {
                                sound.playback = Playback::Stopped;
                            }
                        }
                    }
                }
                Object::Text(text) => {
                    if text.voice_menu_suspended {
                        text.voice_menu_suspended = false;
                        if text.voice_audio_active {
                            audio.set_playback(text.sound_id(), Playback::Playing);
                        }
                    }
                }
                Object::Movie(movie) => {
                    movie.resume_from_overlay(audio);
                }
                Object::Backlog(bv) if bv.replay_suspended => {
                    bv.replay_suspended = false;
                    if let Some(sid) = bv.replay_sound_id {
                        audio.set_playback(sid, Playback::Playing);
                    }
                }
                _ => {}
            }
        }
        if let Some(fg) = &mut self.foreground_movie {
            fg.resume_from_overlay(audio);
        }
    }

    pub(crate) fn sync_all_audio(
        &mut self,
        audio_clock_ms: u64,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        // Phase 1: open/probe all audio tracks before starting playback or mutating scene state so
        // a failure rolls back cleanly without emitting a brief audio blip on real-time backends.
        let mut created = Vec::new();
        for obj in self.objects.values() {
            match obj {
                Object::Sound(sound) => {
                    let id = sound.sound_id();
                    let source = SoundSource {
                        category: sound.category,
                        asset: sound.asset.clone(),
                    };
                    if let Err(err) = audio.create(id, &source) {
                        for prev in created {
                            audio.remove(prev);
                        }
                        return Err(err);
                    }
                    created.push(id);
                }
                Object::Text(text) if text.restored_voice_playing => {
                    if let Some(voice) = &text.active_voice {
                        if let Some(asset) = find_asset(&self.vfs, &voice.src)? {
                            let id = text.sound_id();
                            let source = SoundSource {
                                category: Category::Voice,
                                asset: Some(asset),
                            };
                            if let Err(err) = audio.create(id, &source) {
                                for prev in created {
                                    audio.remove(prev);
                                }
                                return Err(err);
                            }
                            created.push(id);
                        }
                    }
                }
                Object::Movie(movie) => {
                    let id = movie.sound_id();
                    match audio.create_movie_audio(id, movie.path()) {
                        Ok(true) => created.push(id),
                        Ok(false) => {}
                        Err(err) => {
                            for prev in created {
                                audio.remove(prev);
                            }
                            return Err(err);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(fg) = &self.foreground_movie {
            if !fg.is_finished() {
                let id = fg.sound_id();
                match audio.create_movie_audio(id, fg.path()) {
                    Ok(true) => created.push(id),
                    Ok(false) => {}
                    Err(err) => {
                        for prev in created {
                            audio.remove(prev);
                        }
                        return Err(err);
                    }
                }
            }
        }

        // Phase 2 (infallible): sync headless clock and configure parameters/positions/playback.
        audio.sync_clock_ms(audio_clock_ms);
        let now = self.now;
        for obj in self.objects.values_mut() {
            match obj {
                Object::Sound(sound) => {
                    let id = sound.sound_id();
                    sound.menu_suspended = false;
                    audio.set_volume(id, sound.volume);
                    audio.set_pan(id, sound.pan);
                    audio.set_frequency(id, sound.frequency);
                    audio.set_loop(id, sound.looping);
                    if let Some((start_ms, end_ms)) = sound.loop_points_ms {
                        audio.set_loop_point(id, start_ms, end_ms);
                    }
                    let pos = sound.restored_position_ms;
                    let duration = audio.duration_ms(id);
                    match sound.playback {
                        Playback::Playing => {
                            if !sound.looping && duration > 0 && pos >= duration {
                                sound.playback = Playback::Stopped;
                                audio.set_playback(id, Playback::Stopped);
                            } else {
                                if pos > 0 {
                                    audio.seek_ms(id, pos);
                                }
                                audio.set_playback(id, Playback::Playing);
                            }
                        }
                        Playback::Paused => {
                            if !sound.looping && duration > 0 && pos >= duration {
                                sound.playback = Playback::Stopped;
                                audio.set_playback(id, Playback::Stopped);
                            } else {
                                if pos > 0 {
                                    audio.seek_ms(id, pos);
                                }
                                audio.set_playback(id, Playback::Paused);
                            }
                        }
                        Playback::Stopped => {
                            audio.set_playback(id, Playback::Stopped);
                            if pos > 0 && (duration == 0 || pos < duration) {
                                audio.seek_ms(id, pos);
                            }
                        }
                    }
                    sound.restored_position_ms = 0;
                    sound.backend_playing =
                        sound.playback == Playback::Playing && audio.is_playing(id);
                    if sound.playback == Playback::Playing
                        && audio.tracks_playback()
                        && !sound.backend_playing
                    {
                        sound.playback = Playback::Stopped;
                    }
                }
                Object::Text(text) => {
                    text.voice_menu_suspended = false;
                    if text.restored_voice_playing && created.contains(&text.sound_id()) {
                        let id = text.sound_id();
                        let pos = text.restored_voice_pos_ms;
                        let dur = audio.duration_ms(id);
                        audio.set_volume(id, 1000);
                        audio.set_loop(id, false);
                        if dur == 0 || pos < dur {
                            if pos > 0 {
                                audio.seek_ms(id, pos);
                            }
                            audio.set_playback(id, Playback::Playing);
                            text.voice_audio_active = true;
                        } else {
                            audio.remove(id);
                            text.voice_audio_active = false;
                        }
                    } else {
                        text.voice_audio_active = false;
                    }
                    text.restored_voice_playing = false;
                    text.restored_voice_pos_ms = 0;
                }
                Object::Movie(movie) => {
                    let id = movie.sound_id();
                    movie.menu_suspended = false;
                    movie.audio_menu_suspended = false;
                    movie.audio_paused = false;
                    movie.has_audio = created.contains(&id);
                    movie.sync_audio_loop_cursor(now);
                    if movie.has_audio {
                        audio.set_loop(id, false);
                        let pos = movie.position_ms(now);
                        let dur = audio.duration_ms(id);
                        match movie.clock {
                            MovieClock::Playing { .. } => {
                                if pos > 0 {
                                    audio.seek_ms(id, pos);
                                }
                                audio.set_playback(id, Playback::Playing);
                            }
                            MovieClock::Paused { .. } => {
                                if dur > 0 && pos >= dur {
                                    audio.set_playback(id, Playback::Stopped);
                                    movie.audio_paused = false;
                                } else {
                                    if pos > 0 {
                                        audio.seek_ms(id, pos);
                                    }
                                    audio.set_playback(id, Playback::Paused);
                                    movie.audio_paused = true;
                                }
                            }
                            MovieClock::Stopped => {
                                if pos > 0 && (dur == 0 || pos < dur) {
                                    audio.seek_ms(id, pos);
                                }
                                audio.set_playback(id, Playback::Stopped);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(fg) = &mut self.foreground_movie {
            let id = fg.sound_id();
            fg.menu_suspended = false;
            fg.audio_menu_suspended = false;
            let has_audio = created.contains(&id);
            fg.set_has_audio(has_audio);
            if has_audio && !fg.is_finished() {
                let elapsed = fg.elapsed_ms(now);
                audio.set_loop(id, false);
                if elapsed > 0 {
                    audio.seek_ms(id, elapsed);
                }
                audio.set_playback(id, Playback::Playing);
            }
        }
        Ok(())
    }
}
