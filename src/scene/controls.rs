use super::node::segment_matches;
use super::{
    decimal, integer_token, sprite_position, ColorArgs, ColorRect, Ease, Kind, Object,
    ProcessEvent, RelativeInt, Scene, SceneScope, ScrollbarStep, Sound, UiInteraction, Window,
};
use crate::backlog::Backlog;
use crate::sound::{AudioBackend, Category, Playback, SoundId, SoundSource};
use anyhow::{ensure, Context, Result};

impl Scene {
    pub(crate) fn create_sound(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        category: &[u8],
        path: &[u8],
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        if name.is_empty() || path.is_empty() {
            return Ok(());
        }
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(());
        };
        let Some(category) = Category::parse(category) else {
            return Ok(());
        };
        let asset = if category == Category::Silent {
            None
        } else {
            // A failed native constructor leaves any previous object in place.
            let Some(asset) = crate::sound::find_asset(&self.vfs, path)? else {
                return Ok(());
            };
            Some(asset)
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }
        let sound_id = SoundId::next();
        let source = SoundSource { category, asset };
        audio.create(sound_id, &source)?;
        self.insert_object(
            target_manager,
            &canonical_name,
            Kind::Sound,
            0,
            0,
            0,
            audio,
            |node| {
                Object::Sound(Sound {
                    node,
                    sound_id,
                    category: source.category,
                    guest_path: path.to_vec(),
                    asset: source.asset,
                    volume: 1000,
                    pan: 0,
                    frequency: 1000,
                    loop_points_ms: None,
                    playback: Playback::Stopped,
                    backend_playing: false,
                    menu_suspended: false,
                    looping: false,
                    compulsory_suspend: false,
                    restored_position_ms: 0,
                    volume_action: None,
                    pan_action: None,
                    frequency_action: None,
                })
            },
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_window(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
        w_tok: &[u8],
        h_tok: &[u8],
        flag_tok: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        // Native CreateWindow (0x409C70 -> 0x4347A0): validates width/height as integer tokens.
        let (Some(width), Some(height)) = (integer_token(w_tok), integer_token(h_tok)) else {
            return Ok(());
        };
        if width < 0 || height < 0 || name.is_empty() {
            return Ok(());
        }
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }
        let inherit_transform = flag_tok.is_some_and(|v| v.eq_ignore_ascii_case(b"true"));
        let parent = self.parent_placement(target_manager, &canonical_name);
        if let Some((x, y)) = sprite_position(x_tok, y_tok, width, height, parent, false)? {
            self.insert_object(
                target_manager,
                &canonical_name,
                Kind::Window,
                decimal(priority),
                x,
                y,
                audio,
                |mut node| {
                    node.inherit_position = inherit_transform;
                    Object::Window(Window {
                        node,
                        width,
                        height,
                        inherit_transform,
                    })
                },
            );
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
        }
        Ok(())
    }

    pub(crate) fn set_vertex(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
    ) {
        // Native 0x470B20 rejects missing or >= 16-byte tokens.
        if x_tok.is_empty() || y_tok.is_empty() || x_tok.len() >= 16 || y_tok.len() >= 16 {
            return;
        }
        let ids = self.selected_recursive(scope.manager, target);
        for id in ids {
            let Some(obj) = self.objects.get_mut(&id) else {
                continue;
            };
            let Some((w, h)) = Self::object_dimensions(obj) else {
                continue;
            };
            let node = obj.node_mut();
            let (cur_x, cur_y) = node.pivot.unwrap_or((w >> 1, h >> 1));
            let px = if x_tok.eq_ignore_ascii_case(b"left") {
                0
            } else if x_tok.eq_ignore_ascii_case(b"right") {
                w
            } else if x_tok.eq_ignore_ascii_case(b"center") {
                w >> 1
            } else {
                let v = decimal(x_tok);
                if (0..=w).contains(&v) {
                    v
                } else {
                    cur_x
                }
            };
            let py = if y_tok.eq_ignore_ascii_case(b"top") {
                0
            } else if y_tok.eq_ignore_ascii_case(b"bottom") {
                h
            } else if y_tok.eq_ignore_ascii_case(b"middle") {
                h >> 1
            } else {
                let v = decimal(y_tok);
                if (0..=h).contains(&v) {
                    v
                } else {
                    cur_y
                }
            };
            node.pivot = Some((px, py));
            node.corners_mode = crate::render::QuadCornersMode::Vertex;
            node.invalidate_spans();
        }
    }

    pub(crate) fn set_pan(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        value: RelativeInt,
        ease: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) {
        let ids = self.selected(scope.manager, target);
        let ease = Ease::parse(ease.unwrap_or_default());
        let now = self.action_now;
        for id in ids {
            if let Some(Object::Sound(sound)) = self.objects.get_mut(&id) {
                let pan = match value {
                    RelativeInt::Absolute(v) => v,
                    RelativeInt::Relative(delta) => sound.pan.saturating_add(delta),
                };
                if sound.set_pan(now, duration, pan, ease) {
                    audio.set_pan(sound.sound_id(), sound.pan);
                }
            }
        }
    }

    pub(crate) fn set_frequency(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        value: RelativeInt,
        ease: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) {
        let ids = self.selected(scope.manager, target);
        let ease = Ease::parse(ease.unwrap_or_default());
        let now = self.action_now;
        for id in ids {
            if let Some(Object::Sound(sound)) = self.objects.get_mut(&id) {
                let freq = match value {
                    RelativeInt::Absolute(v) => v,
                    RelativeInt::Relative(delta) => sound.frequency.saturating_add(delta),
                };
                if sound.set_frequency(now, duration, freq, ease) {
                    audio.set_frequency(sound.sound_id(), sound.frequency);
                }
            }
        }
    }

    pub(crate) fn create_color(
        &mut self,
        scope: SceneScope<'_>,
        args: &ColorArgs,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let Some(surface) = args.surface()? else {
            return Ok(());
        };
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, &args.name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }
        let parent = self.parent_placement(target_manager, &canonical_name);
        let position = sprite_position(
            &args.x,
            &args.y,
            surface.width,
            surface.height,
            parent,
            true,
        )?;
        if let Some((x, y)) = position {
            self.insert_object(
                target_manager,
                &canonical_name,
                Kind::Rectangle,
                args.priority_value(),
                x,
                y,
                audio,
                |node| {
                    Object::Rectangle(ColorRect {
                        node,
                        surface,
                        original_argb: None,
                        tone: None,
                    })
                },
            );
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_volume(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        volume: i32,
        ease: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) {
        self.set_volume_relative(
            scope,
            target,
            duration,
            RelativeInt::Absolute(volume),
            ease,
            audio,
        );
    }

    pub(crate) fn set_volume_relative(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        duration: i32,
        value: RelativeInt,
        ease: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) {
        let ids = self.selected(scope.manager, target);
        let ease = Ease::parse(ease.unwrap_or_default());
        let now = self.action_now;
        for id in ids {
            if let Some(Object::Sound(sound)) = self.objects.get_mut(&id) {
                let volume = match value {
                    RelativeInt::Absolute(v) => v,
                    RelativeInt::Relative(delta) => sound.volume.saturating_add(delta),
                };
                if sound.set_volume(now, duration, volume, ease) {
                    audio.set_volume(sound.sound_id(), sound.volume);
                    // Native `0x460C11`: setting volume to 0 stops any Playing or Paused sound
                    // (`(sound->state & 0x10) != 0`).
                    if sound.volume == 0 && sound.playback != Playback::Stopped {
                        sound.playback = Playback::Stopped;
                        sound.backend_playing = false;
                        sound.menu_suspended = false;
                        audio.set_playback(sound.sound_id(), Playback::Stopped);
                    }
                }
            }
        }
    }

    pub(crate) fn set_stream(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        ms: i32,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        if ms < 0 {
            return Ok(());
        }
        let ms = ms as u64;
        let now = self.now;
        for id in self.selected(scope.manager, target) {
            match self.objects.get_mut(&id) {
                Some(Object::Sound(sound)) => {
                    let duration = audio.duration_ms(sound.sound_id());
                    // Native `0x4432FE` ignores seeks at or beyond `duration_ms`.
                    // Non-tracking backends (e.g. `NullAudio`) report `duration == 0`, so still
                    // forward `seek_ms` there.
                    if !audio.tracks_playback() || ms < duration {
                        audio.seek_ms(sound.sound_id(), ms);
                    }
                }
                Some(Object::Movie(movie)) => {
                    movie.seek_ms(ms, now, audio)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn set_loop_point(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        start_ms: i32,
        end_ms: i32,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let ids = self.selected(scope.manager, target);
        ensure!(
            !ids.iter()
                .any(|&id| self.node(id).unwrap().kind != Kind::Sound),
            "SetLoopPoint requires a sound target"
        );
        for id in ids {
            if let Some(Object::Sound(sound)) = self.objects.get_mut(&id) {
                sound.loop_points_ms = Some((start_ms, end_ms));
                audio.set_loop_point(sound.sound_id(), start_ms, end_ms);
            }
        }
        Ok(())
    }

    pub(crate) fn set_alias(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        alias: Option<&[u8]>,
    ) -> Result<()> {
        if target.is_empty() {
            return Ok(());
        }
        let alias = alias.context("missing SetAlias argument 2")?;
        for obj in self.objects.values_mut() {
            let node = obj.node_mut();
            if segment_matches(node.alias.as_deref().unwrap_or_default(), alias) {
                node.alias = None;
            }
        }
        let ids = self.selected(scope.manager, target);
        for id in ids {
            if let Some(node) = self.node_mut(id) {
                node.alias = (!alias.is_empty()).then(|| alias.into());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn request(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        verb: Option<&[u8]>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let mut dummy_backlog = Backlog::new();
        let _ = self.request_with_backlog(scope, target, verb, &mut dummy_backlog, audio)?;
        Ok(())
    }

    pub(crate) fn request_with_backlog(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        verb: Option<&[u8]>,
        backlog: &mut Backlog,
        audio: &mut dyn AudioBackend,
    ) -> Result<UiInteraction> {
        // Native `0x43D860` recurses on `Request` only for `@alias` targets (`0x43DAD2`),
        // skipping recursion in the non-`@` path (`0x43DE2C`).
        let ids = if target.starts_with(b"@") {
            self.selected_recursive(scope.manager, target)
        } else {
            self.selected(scope.manager, target)
        };
        if ids.is_empty() {
            return Ok(UiInteraction::default());
        }
        let word = verb
            .context("missing Request argument 2")?
            .split(|b| matches!(b, b' ' | b'\t' | 0))
            .next()
            .unwrap_or_default();
        let now = self.now;
        let mut interaction = UiInteraction::default();
        for id in ids {
            // Native `0x4448B0`: scrollbar-specific verbs enable the scrollbar and execute the step.
            if matches!(self.objects.get(&id), Some(Object::Scrollbar(_))) {
                let step = match word {
                    b"Increment" => Some(ScrollbarStep::Increment),
                    b"Decrement" => Some(ScrollbarStep::Decrement),
                    b"Next" => Some(ScrollbarStep::Next),
                    b"Prev" => Some(ScrollbarStep::Prev),
                    _ => None,
                };
                if let Some(step) = step {
                    let res = self.step_scrollbar(id, step, true, true, false, backlog);
                    if res.close_backlog {
                        interaction.close_backlog = true;
                    }
                    if res.woke_scrollbar.is_some() {
                        interaction.woke_scrollbar = res.woke_scrollbar;
                    }
                    if res.consumed {
                        interaction.consumed = true;
                    }
                    continue;
                }
            }
            let Some(obj) = self.objects.get_mut(&id) else {
                continue;
            };
            match (word, obj) {
                (b"Lock", obj) => obj.node_mut().locked = true,
                (b"UnLock", obj) => obj.node_mut().locked = false,
                (b"Disused", obj) => obj.node_mut().disused = true,
                (b"Hideable", obj) => obj.node_mut().hideable = true,
                (b"NormalRender", obj) => obj.node_mut().mode = crate::render::BlendMode::Normal,
                (b"AddRender", obj) => {
                    let node = obj.node_mut();
                    node.mode = crate::render::BlendMode::Add;
                    node.smoothing = false;
                }
                (b"SubRender", obj) => {
                    let node = obj.node_mut();
                    node.mode = crate::render::BlendMode::Subtract;
                    node.smoothing = false;
                }
                (b"Smoothing", Object::Texture(texture)) => {
                    if texture.node.mode == crate::render::BlendMode::Normal {
                        texture.node.smoothing = true;
                    }
                }
                (b"Smoothing", Object::Movie(movie)) => {
                    if movie.node.mode == crate::render::BlendMode::Normal {
                        movie.node.smoothing = true;
                    }
                }
                (b"Smoothing", Object::Text(text)) => {
                    if text.node.mode == crate::render::BlendMode::Normal {
                        text.node.smoothing = true;
                    }
                }
                (b"Smoothing", Object::Cube(cube)) => {
                    if cube.node.mode == crate::render::BlendMode::Normal {
                        cube.node.smoothing = true;
                    }
                }
                (b"Smoothing", Object::Scrollbar(bar)) => {
                    if bar.node.mode == crate::render::BlendMode::Normal {
                        bar.node.smoothing = true;
                    }
                }
                (b"Smoothing", Object::Backlog(bv)) => {
                    if bv.node.mode == crate::render::BlendMode::Normal {
                        bv.node.smoothing = true;
                    }
                }
                (b"UnSmoothing", Object::Texture(texture)) => {
                    texture.node.smoothing = false;
                }
                (b"UnSmoothing", Object::Movie(movie)) => {
                    movie.node.smoothing = false;
                }
                (b"UnSmoothing", Object::Text(text)) => {
                    text.node.smoothing = false;
                }
                (b"UnSmoothing", Object::Cube(cube)) => {
                    cube.node.smoothing = false;
                }
                (b"UnSmoothing", Object::Scrollbar(bar)) => {
                    bar.node.smoothing = false;
                }
                (b"UnSmoothing", Object::Backlog(bv)) => {
                    bv.node.smoothing = false;
                }
                (b"NoLog", Object::Text(text)) => {
                    text.log_enabled = false;
                }
                (b"NoIcon", Object::Text(text)) => {
                    text.icon_enabled = false;
                    if self.text_icon.is_some_and(|ic| ic.owner == id) {
                        self.text_icon = None;
                    }
                }
                (b"PushText", Object::Text(text)) => {
                    text.push_text = true;
                }
                (b"Erase", Object::Text(text)) => {
                    text.node.erased = true;
                    if self.text_icon.is_some_and(|ic| ic.owner == id) {
                        self.text_icon = None;
                    }
                }
                (b"Enter", Object::Text(text)) => {
                    text.node.erased = false;
                    text.last_tick_ms = now;
                }
                (b"Erase", obj) if obj.node().drawable() => obj.node_mut().erased = true,
                (b"Enter", obj) if obj.node().drawable() => obj.node_mut().erased = false,
                (b"Start", Object::Process { .. }) => self.events.push(ProcessEvent::Start { id }),
                (b"Stop", Object::Process { .. }) => self.events.push(ProcessEvent::Stop { id }),
                (b"Pause", Object::Process { .. }) => self.events.push(ProcessEvent::Pause { id }),
                (b"Resume", Object::Process { .. }) => {
                    self.events.push(ProcessEvent::Resume { id })
                }
                (b"Play" | b"Stop" | b"Pause" | b"Resume", Object::Movie(movie)) => {
                    movie.request(word, now, audio)?;
                }
                (b"Play", Object::Sound(sound)) => {
                    // Native `0x4609D0` only starts a stopped/fresh sound; Play on an already-
                    // Playing or Paused sound is a no-op (Paused sounds require `Resume`,
                    // `0x444E6B`). On real-time backends (e.g. `SdlAudio`), treat a track that
                    // reached EOF since the last `advance_to_with` tick as stopped.
                    let stopped = sound.playback == Playback::Stopped
                        || (sound.playback == Playback::Playing
                            && !sound.menu_suspended
                            && (sound.backend_playing || audio.tracks_playback())
                            && !audio.is_playing(sound.sound_id()));
                    if stopped {
                        sound.playback = Playback::Playing;
                        sound.menu_suspended = false;
                        audio.set_playback(sound.sound_id(), Playback::Playing);
                        sound.backend_playing = audio.is_playing(sound.sound_id());
                        if audio.tracks_playback() && !sound.backend_playing {
                            sound.playback = Playback::Stopped;
                        }
                    }
                }
                (b"Resume", Object::Sound(sound)) => {
                    if sound.playback == Playback::Paused {
                        sound.playback = Playback::Playing;
                        sound.menu_suspended = false;
                        audio.set_playback(sound.sound_id(), Playback::Playing);
                        sound.backend_playing = audio.is_playing(sound.sound_id());
                        if audio.tracks_playback() && !sound.backend_playing {
                            sound.playback = Playback::Stopped;
                        }
                    }
                }
                (b"Stop", Object::Sound(sound)) => {
                    sound.playback = Playback::Stopped;
                    sound.backend_playing = false;
                    sound.menu_suspended = false;
                    audio.set_playback(sound.sound_id(), Playback::Stopped);
                }
                (b"Pause", Object::Sound(sound)) => {
                    if sound.playback == Playback::Playing {
                        let id = sound.sound_id();
                        sound.menu_suspended = false;
                        if sound.backend_playing
                            && !audio.tracks_playback()
                            && !audio.is_playing(id)
                        {
                            sound.playback = Playback::Stopped;
                            sound.backend_playing = false;
                        } else if audio.pause_if_playing(id) {
                            sound.playback = Playback::Paused;
                            sound.backend_playing = false;
                        } else {
                            sound.playback = Playback::Stopped;
                            sound.backend_playing = false;
                        }
                    }
                }
                (b"CompulsorySuspend", Object::Sound(sound)) => {
                    sound.compulsory_suspend = true;
                }
                (b"EntrustSuspend", Object::Sound(sound)) => {
                    sound.compulsory_suspend = false;
                }
                _ => {}
            }
        }
        Ok(interaction)
    }
}
