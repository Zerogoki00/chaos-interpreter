use super::{
    ActionMask, ActionWaitState, DrawEffectState, MovieClock, Object, ObjectId, Scene, Tween,
};
use crate::sound::{AudioBackend, NullAudio, Playback};
use anyhow::Result;

impl Scene {
    pub fn advance_to(&mut self, ms: u64) -> Result<()> {
        self.advance_to_with(ms, &mut NullAudio)
    }

    pub fn advance_to_with(&mut self, ms: u64, audio: &mut dyn AudioBackend) -> Result<()> {
        let now = self.now.max(ms);
        self.advance_to_scaled(now, 1.0, now, audio)
    }

    /// Advance this scene to logical context clock `ms`, scaling scene/audio action tweens by
    /// `play_speed_mult` (matching native `0x43A850`) while advancing the shared `AudioBackend`
    /// to monotonic `audio_clock_ms`.
    pub(crate) fn advance_to_scaled(
        &mut self,
        ms: u64,
        play_speed_mult: f64,
        audio_clock_ms: u64,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let now = self.now.max(ms);
        let dt = now.saturating_sub(self.now);
        if dt > 0 {
            self.finish_leaves(audio);
        }
        self.now = now;
        let mut delta_action = 0u64;
        if dt > 0 {
            let scaled = (dt as f64) * play_speed_mult.max(0.0) + self.action_frac;
            delta_action = scaled.floor() as u64;
            self.action_frac = scaled - (delta_action as f64);
            self.action_now = self.action_now.saturating_add(delta_action);
        }
        let action_now = self.action_now;

        // Each player samples the same committed guest tick, even if another file fails.
        let mut error = None;
        let mut dirty_cameras: Vec<ObjectId> = Vec::new();
        for obj in self.objects.values_mut() {
            let is_camera = matches!(obj, Object::Camera(_));
            let node = obj.node_mut();
            let mut geom_dirty = false;
            if let Some([v]) = Tween::advance(&mut node.fade, action_now) {
                node.opacity = v as u8;
            }
            if let Some([x, y, z]) = Tween::advance(&mut node.movement, action_now) {
                node.x = x;
                node.y = y;
                node.z = z;
                geom_dirty = true;
            }
            if let Some(zoom) = Tween::advance(&mut node.scaling, action_now) {
                node.zoom = zoom;
                geom_dirty = true;
            }
            if let Some(tween) = node.rotation_tween {
                node.rotation = tween.value_f64(action_now);
                node.rot_int = tween.value(action_now);
                if tween.left(action_now) == 0 {
                    node.rotation_tween = None;
                }
                geom_dirty = true;
            }
            if let Some(bezier) = &node.bezier {
                let [bx, by] = bezier.sample(action_now);
                node.x = bx;
                node.y = by;
                if bezier.left(action_now) == 0 {
                    node.bezier = None;
                }
                geom_dirty = true;
            }
            if let Some(shake) = &mut node.shake {
                if !shake.advance(action_now) {
                    node.shake = None;
                }
                geom_dirty = true;
            }
            if let Some(effect) = &mut node.draw_effect {
                match effect {
                    DrawEffectState::Wave(wave) => {
                        if !wave.advance(action_now) {
                            node.draw_effect = None;
                        }
                        if delta_action > 0 || node.draw_effect.is_none() {
                            geom_dirty = true;
                        }
                    }
                    DrawEffectState::Split(split) => {
                        let (new_y, active) = split.advance(action_now);
                        node.y = new_y;
                        if !active && new_y >= crate::render::FRAME_HEIGHT as i32 {
                            // Native `0x426AB9..0x426D09`: `end_y >= 600` cleans up shards and
                            // erases the sprite; `end_y < 600` leaves the shattered shards frozen.
                            node.erased = true;
                            node.draw_effect = None;
                        }
                        if delta_action > 0 || !active {
                            geom_dirty = true;
                        }
                    }
                }
            }
            if delta_action > 0 && node.blur.is_some() {
                geom_dirty = true;
            }
            if geom_dirty {
                if is_camera {
                    dirty_cameras.push(node.id);
                } else {
                    node.invalidate_spans();
                }
            }
            if let Object::Sound(sound) = obj {
                if let Some([v]) = Tween::advance(&mut sound.volume_action, action_now) {
                    if sound.volume != v {
                        sound.volume = v;
                        audio.set_volume(sound.sound_id(), v);
                    }
                    // Native `0x462C17`: when a volume fade completes at 0 while Playing or
                    // Paused (`(sound->state & 0x10) != 0`), stop playback.
                    if sound.volume_action.is_none()
                        && sound.volume == 0
                        && sound.playback != Playback::Stopped
                    {
                        sound.playback = Playback::Stopped;
                        sound.backend_playing = false;
                        audio.set_playback(sound.sound_id(), Playback::Stopped);
                    }
                }
                if let Some([p]) = Tween::advance(&mut sound.pan_action, action_now) {
                    let p = p.clamp(-1000, 1000);
                    if sound.pan != p {
                        sound.pan = p;
                        audio.set_pan(sound.sound_id(), p);
                    }
                }
                if let Some([f]) = Tween::advance(&mut sound.frequency_action, action_now) {
                    let f = f.max(1);
                    if sound.frequency != f {
                        sound.frequency = f;
                        audio.set_frequency(sound.sound_id(), f);
                    }
                }
            }
        }
        for cam_id in dirty_cameras {
            self.invalidate_subtree_spans(cam_id);
        }
        // Advance audio to `audio_clock_ms` BEFORE movie wrap re-syncs so `Movie::advance_to`'s
        // `audio.seek_ms(sync_ms)` at a video loop boundary is not immediately shifted forward by
        // another `+dt` on the same tick.
        audio.advance_to(audio_clock_ms);
        for obj in self.objects.values_mut() {
            match obj {
                Object::Sound(sound) => {
                    if sound.playback == Playback::Playing && !sound.menu_suspended {
                        if audio.is_playing(sound.sound_id()) {
                            sound.backend_playing = true;
                        } else if sound.backend_playing || audio.tracks_playback() {
                            sound.backend_playing = false;
                            sound.playback = Playback::Stopped;
                        }
                    }
                }
                Object::Movie(movie) => {
                    if let Err(cause) = movie.advance_to(now, audio) {
                        error.get_or_insert(cause);
                    }
                }
                _ => {}
            }
        }
        if let Some(fg) = &mut self.foreground_movie {
            if let Err(cause) = fg.advance_to(now, audio) {
                error.get_or_insert(cause);
            }
        }
        // After a reveal to full opacity the native callback restores the sprite blitter.
        // Other endpoints keep the last mask lookup table until replaced.
        self.transitions
            .retain(|_, t| t.time.left(action_now) > 0 || t.to < 1000);
        self.prune_disused(audio);
        error.map_or(Ok(()), Err)
    }

    fn is_object_idle_for_disused(&self, obj: &Object, audio: &dyn AudioBackend) -> bool {
        let node = obj.node();
        if node.fade.is_some()
            || node.movement.is_some()
            || node.scaling.is_some()
            || node.rotation_tween.is_some()
            || node.bezier.is_some()
            || node.shake.is_some()
            || node
                .draw_effect
                .as_ref()
                .is_some_and(|e| e.left(self.action_now) > 0)
            || node
                .blur
                .as_ref()
                .is_some_and(|b| b.is_trailing(node, self.action_now))
        {
            return false;
        }
        if self
            .transitions
            .get(&node.id)
            .is_some_and(|t| t.time.left(self.action_now) > 0)
        {
            return false;
        }
        match obj {
            Object::Sound(sound) => {
                sound.playback == Playback::Stopped
                    && !audio.is_playing(sound.sound_id())
                    && sound.volume_action.is_none()
                    && sound.pan_action.is_none()
                    && sound.frequency_action.is_none()
            }
            Object::Movie(movie) => matches!(movie.clock, MovieClock::Stopped),
            Object::Text(text) => !text.is_busy(),
            Object::Process { active, .. } => !*active,
            _ => true,
        }
    }

    fn prune_disused(&mut self, audio: &mut dyn AudioBackend) {
        let disused: Vec<ObjectId> = self
            .objects
            .values()
            .filter_map(|obj| {
                let node = obj.node();
                (node.disused && !node.locked && self.is_object_idle_for_disused(obj, audio))
                    .then_some(node.id)
            })
            .collect();
        for id in disused {
            if self.node(id).is_some_and(|n| n.disused && !n.locked) {
                self.remove_subtree(id, audio);
            }
        }
    }

    pub fn action_left(&self, target: &[u8], command: &[u8]) -> u64 {
        self.action_left_mask(None, target, ActionMask::from_command(command))
    }

    pub fn action_left_mask(&self, manager: Option<u64>, target: &[u8], mask: ActionMask) -> u64 {
        if mask == ActionMask::NONE {
            return 0;
        }
        if let Some(mgr) = manager {
            if !target.starts_with(b"@") && !target.contains(&b'*') {
                return self
                    .id_at(mgr, target)
                    .and_then(|id| self.objects.get(&id))
                    .map_or(0, |obj| self.object_action_left(obj, mask));
            }
        }
        self.objects
            .values()
            .filter(|obj| self.matches(obj.node(), target, manager))
            .map(|obj| self.object_action_left(obj, mask))
            .max()
            .unwrap_or(0)
    }

    /// Evaluate wait readiness and optional finite wake delta (in real context ms) for
    /// `WaitAction` / `WaitPlay` / typed waits, taking `play_speed_mult` into account.
    pub(crate) fn action_wait_state_scaled(
        &self,
        manager: Option<u64>,
        target: &[u8],
        mask: ActionMask,
        play_speed_mult: f64,
        audio: &dyn AudioBackend,
    ) -> ActionWaitState {
        if mask == ActionMask::NONE {
            return ActionWaitState::Idle;
        }
        if let Some(mgr) = manager {
            if !target.starts_with(b"@") && !target.contains(&b'*') {
                return self
                    .id_at(mgr, target)
                    .and_then(|id| self.objects.get(&id))
                    .map_or(ActionWaitState::Idle, |obj| {
                        self.object_action_wait_state(obj, mask, play_speed_mult, audio)
                    });
            }
        }
        let mut active = false;
        let mut next_ms: Option<u64> = None;
        for obj in self
            .objects
            .values()
            .filter(|obj| self.matches(obj.node(), target, manager))
        {
            if let ActionWaitState::Active { next_ms: obj_next } =
                self.object_action_wait_state(obj, mask, play_speed_mult, audio)
            {
                active = true;
                if let Some(ms) = obj_next {
                    next_ms = Some(next_ms.map_or(ms, |cur| cur.max(ms)));
                }
            }
        }
        if active {
            ActionWaitState::Active { next_ms }
        } else {
            ActionWaitState::Idle
        }
    }

    fn object_action_wait_state(
        &self,
        obj: &Object,
        mask: ActionMask,
        play_speed_mult: f64,
        audio: &dyn AudioBackend,
    ) -> ActionWaitState {
        let tween_left = self.object_tween_left(obj, mask);
        let mult = play_speed_mult.max(0.01);
        let tween_real_left = if tween_left == 0 {
            0
        } else {
            (((tween_left as f64) - self.action_frac).max(0.0) / mult)
                .ceil()
                .max(1.0) as u64
        };
        let movie_left = if mask.intersects(ActionMask::MEDIA) {
            if let Object::Movie(movie) = obj {
                movie.remaining_ms(self.now).unwrap_or(0)
            } else {
                0
            }
        } else {
            0
        };
        let left = tween_real_left.max(movie_left);
        let mut active = left > 0;
        let mut next_ms = (left > 0).then_some(left);
        if mask.intersects(ActionMask::TEXT) {
            if let Object::Text(text) = obj {
                if text.is_busy() {
                    active = true;
                }
            }
        }
        if mask.intersects(ActionMask::MEDIA) {
            match obj {
                Object::Sound(sound) if audio.is_playing(sound.sound_id()) => {
                    active = true;
                    if let Some(eof_ms) = audio.time_until_eof_ms(sound.sound_id()) {
                        next_ms = Some(match next_ms {
                            Some(cur)
                                if sound.frequency_action.is_some()
                                    || sound.volume_action.is_some() =>
                            {
                                cur.min(eof_ms)
                            }
                            Some(cur) => cur.max(eof_ms),
                            None => eof_ms,
                        });
                    }
                }
                Object::Process { active: true, .. } if mask == ActionMask::ALL => {
                    active = true;
                }
                _ => {}
            }
        }
        if active {
            ActionWaitState::Active { next_ms }
        } else {
            ActionWaitState::Idle
        }
    }

    fn object_tween_left(&self, obj: &Object, mask: ActionMask) -> u64 {
        let node = obj.node();
        let now = self.action_now;
        let mut left = 0u64;
        if mask.intersects(ActionMask::MOVE) {
            if let Some(t) = node.movement {
                left = left.max(t.left(now));
            }
            if let Some(b) = &node.bezier {
                left = left.max(b.left(now));
            }
        }
        if mask.intersects(ActionMask::FADE) {
            if let Some(t) = node.fade {
                left = left.max(t.left(now));
            }
        }
        if mask.intersects(ActionMask::ZOOM) {
            if let Some(t) = node.scaling {
                left = left.max(t.left(now));
            }
        }
        if mask.intersects(ActionMask::ROTATE) {
            if let Some(t) = node.rotation_tween {
                left = left.max(t.left(now));
            }
        }
        if mask.intersects(ActionMask::SHAKE) {
            if let Some(s) = node.shake {
                left = left.max(s.left(now));
            }
        }
        if mask.intersects(ActionMask::EFFECT) {
            if let Some(e) = &node.draw_effect {
                left = left.max(e.left(now));
            }
        }
        if mask.intersects(ActionMask::TRANSITION) {
            if let Some(t) = self.transitions.get(&node.id) {
                left = left.max(t.time.left(now));
            }
        }
        if mask.intersects(ActionMask::MEDIA) {
            if let Object::Sound(sound) = obj {
                if let Some(t) = sound.volume_action {
                    left = left.max(t.left(now));
                }
                if let Some(t) = sound.pan_action {
                    left = left.max(t.left(now));
                }
                if let Some(t) = sound.frequency_action {
                    left = left.max(t.left(now));
                }
            }
        }
        left
    }

    fn object_action_left(&self, obj: &Object, mask: ActionMask) -> u64 {
        let mut left = self.object_tween_left(obj, mask);
        if mask.intersects(ActionMask::MEDIA) {
            if let Object::Movie(movie) = obj {
                if let Some(rem) = movie.remaining_ms(self.now) {
                    left = left.max(rem);
                }
            }
        }
        left
    }

    fn object_action_duration(&self, obj: &Object) -> u64 {
        let node = obj.node();
        let now = self.action_now;
        let mut duration = 0u64;
        if let Some(t) = node.movement {
            duration = duration.max(t.duration());
        }
        if let Some(b) = &node.bezier {
            duration = duration.max(b.duration());
        }
        if let Some(t) = node.fade {
            duration = duration.max(t.duration());
        }
        if let Some(t) = node.scaling {
            duration = duration.max(t.duration());
        }
        if let Some(t) = node.rotation_tween {
            duration = duration.max(t.duration());
        }
        if let Some(s) = node.shake {
            duration = duration.max(s.duration());
        }
        if let Some(e) = &node.draw_effect {
            if e.left(now) > 0 {
                duration = duration.max(e.duration());
            }
        }
        if let Some(t) = self.transitions.get(&node.id) {
            if t.time.left(now) > 0 {
                duration = duration.max(t.time.duration());
            }
        }
        if let Object::Sound(sound) = obj {
            if let Some(t) = sound.volume_action {
                duration = duration.max(t.duration());
            }
            if let Some(t) = sound.pan_action {
                duration = duration.max(t.duration());
            }
            if let Some(t) = sound.frequency_action {
                duration = duration.max(t.duration());
            }
        }
        duration
    }

    pub(super) fn object_remain_time(&self, obj: &Object, audio: &dyn AudioBackend) -> u64 {
        match obj {
            Object::Sound(sound) => {
                // Native `0x43B7B8` -> `0x461230`: for decoded streams, `RemainTime` reflects live
                // stream remaining ms (`0` when stopped). When the backend reports no stream
                // duration (e.g. `NullAudio` or `SILENT`), fall back to active sound tweens.
                if audio.duration_ms(sound.sound_id()) > 0 {
                    return audio.remain_ms(sound.sound_id());
                }
            }
            Object::Movie(movie) => {
                // Native `0x43B7CC`: `RemainTime` returns `duration_ms - position_ms` when known.
                if let Some(dur) = movie.duration_ms() {
                    return dur.saturating_sub(movie.position_ms(self.now));
                }
            }
            _ => {}
        }
        self.object_action_left(obj, ActionMask::ALL)
    }

    pub(super) fn object_duration_time(&self, obj: &Object, audio: &dyn AudioBackend) -> u64 {
        match obj {
            Object::Sound(sound) => {
                // Native `0x43B98E`: `DurationTime` returns the stream duration unconditionally,
                // even while Stopped.
                let dur = audio.duration_ms(sound.sound_id());
                if dur > 0 {
                    return dur;
                }
            }
            Object::Movie(movie) => {
                // Native `0x43B9A3`: `DurationTime` returns the movie's stream duration in ms.
                if let Some(dur) = movie.duration_ms() {
                    return dur;
                }
            }
            _ => {}
        }
        self.object_action_duration(obj)
    }
}
