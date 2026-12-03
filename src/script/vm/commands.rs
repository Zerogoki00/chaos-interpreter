use super::super::expression::variable;
use super::read_text::script_basename;
use super::scheduler::{inline_action_wait, parse_duration, standalone_action_wait};
use super::system::resolve_var_f64;
use super::{
    Action, BoundArgs, Chapter, CommandId, CommandOutcome, CommandSpec, FrameId, Value, Variables,
    Vm, WaitKind,
};
use crate::host::{is_under_save_path, HostRequest};
use crate::image::{encode_npsi, ImageSurface};
use crate::save::Snapshot;
use crate::scene::{
    decimal, integer_token, ActionMask, BacklogLayout, ForegroundMovie, RelativeInt, SceneScope,
};
use anyhow::Result;
use std::sync::Arc;

impl Vm {
    pub(crate) fn save_path_bytes(&self) -> Vec<u8> {
        match self.variables.get(b"#SYSTEM_save_path") {
            Some(Value::Text(bytes)) if !bytes.is_empty() => bytes.clone(),
            _ => self.host.save_path(),
        }
    }

    /// Preload any candidate texture/image paths that live under `#SYSTEM_save_path` from
    /// `Host::read_user_file` before mutably borrowing `Host::audio_mut()`.
    pub(crate) fn preload_user_files(&self, paths: &[&[u8]]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let save_path = self.save_path_bytes();
        let mut out = Vec::new();
        for &path in paths {
            if path.is_empty() || !is_under_save_path(path, &save_path) {
                continue;
            }
            if out
                .iter()
                .any(|(existing, _): &(Vec<u8>, Vec<u8>)| existing.as_slice() == path)
            {
                continue;
            }
            if let Some(bytes) = self.host.read_user_file(path)? {
                out.push((path.to_vec(), bytes));
            }
        }
        Ok(out)
    }

    pub(super) fn execute_command(
        &mut self,
        spec: &CommandSpec,
        action: &Action,
        bound: &BoundArgs,
        chapter: Chapter,
        scope: SceneScope<'_>,
        resume: usize,
    ) -> Result<CommandOutcome> {
        match spec.id {
            CommandId::CreateTexture => {
                let Action::CreateTexture(args) = action else {
                    unreachable!()
                };
                let preloaded = self.preload_user_files(&[args.source.as_slice()])?;
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let gallery = {
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene
                        .unwrap()
                        .create_texture(scope, args, Some(&reader), host.audio_mut())?
                };
                if let Some(flag) = gallery {
                    let _ = self.variables.set(&flag, Value::Number(1.0));
                }
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateClipTexture => {
                let preloaded = self.preload_user_files(&[bound.get_or_empty(8)])?;
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let gallery = {
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene.unwrap().create_clip_texture(
                        scope,
                        bound.get_or_empty(0),
                        bound.get_or_empty(1),
                        bound.get_or_empty(2),
                        bound.get_or_empty(3),
                        bound.get_or_empty(4),
                        bound.get_or_empty(5),
                        bound.get_or_empty(6),
                        bound.get_or_empty(7),
                        bound.get_or_empty(8),
                        Some(&reader),
                        host.audio_mut(),
                    )?
                };
                if let Some(flag) = gallery {
                    let _ = self.variables.set(&flag, Value::Number(1.0));
                }
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadImage => {
                let preloaded = self.preload_user_files(&[bound.get_or_empty(1)])?;
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let gallery = {
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene.unwrap().load_image(
                        scope,
                        bound.get_or_empty(0),
                        bound.get_or_empty(1),
                        Some(&reader),
                        host.audio_mut(),
                    )?
                };
                if let Some(flag) = gallery {
                    let _ = self.variables.set(&flag, Value::Number(1.0));
                }
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadClipImage => {
                let preloaded = self.preload_user_files(&[bound.get_or_empty(1)])?;
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let gallery = {
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene.unwrap().load_clip_image(
                        scope,
                        bound.get_or_empty(0),
                        bound.get_or_empty(1),
                        bound.get_or_empty(2),
                        bound.get_or_empty(3),
                        bound.get_or_empty(4),
                        bound.get_or_empty(5),
                        Some(&reader),
                        host.audio_mut(),
                    )?
                };
                if let Some(flag) = gallery {
                    let _ = self.variables.set(&flag, Value::Number(1.0));
                }
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadColor => {
                let (scene, host) = self.active_scene_and_host_mut();
                scene.unwrap().load_color(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                    bound.get_or_empty(3),
                    host.audio_mut(),
                )?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadFont => {
                let Action::LoadFont(args) = action else {
                    unreachable!()
                };
                let (scene, host) = self.active_scene_and_host_mut();
                scene.unwrap().load_font(scope, args, host.audio_mut())?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::Fade => {
                let Action::Fade(args) = action else {
                    unreachable!()
                };
                let vars = &self.variables;
                let resolve_var = |name: &[u8]| resolve_var_f64(vars, name);
                let scene = match self.overlay.as_mut() {
                    Some(ov) => ov.scene.as_mut().unwrap(),
                    None => self.gameplay.scene.as_mut().unwrap(),
                };
                scene.fade_with_vars(scope, args, &resolve_var)?;
                Ok(inline_action_wait(
                    chapter.instance,
                    &args.target,
                    ActionMask::FADE,
                    args.wait.as_deref().unwrap_or_default(),
                ))
            }
            CommandId::CreateColor => {
                let Action::CreateColor(args) = action else {
                    unreachable!()
                };
                let (scene, host) = self.active_scene_and_host_mut();
                scene.unwrap().create_color(scope, args, host.audio_mut())?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateWindow => {
                let (scene, host) = self.active_scene_and_host_mut();
                scene.unwrap().create_window(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                    bound.get_or_empty(3),
                    bound.get_or_empty(4),
                    bound.get_or_empty(5),
                    bound.get(6),
                    host.audio_mut(),
                )?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateSound => {
                let Action::CreateSound {
                    name,
                    category,
                    path,
                } = action
                else {
                    unreachable!()
                };
                let (scene, host) = self.active_scene_and_host_mut();
                scene
                    .unwrap()
                    .create_sound(scope, name, category, path, host.audio_mut())?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetFont => {
                let (scene, _) = self.active_scene_and_host_mut();
                scene.unwrap().set_font(
                    bound.get(0),
                    bound.get(1),
                    bound.get(2),
                    bound.get(3),
                    bound.get(4),
                    bound.get(5),
                )?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateText => {
                let vars = &self.variables;
                let resolve_var = |var_name: &[u8]| vars.get(var_name).map(Value::token);
                let host = &mut self.host;
                let scene = match self.overlay.as_mut() {
                    Some(ov) => ov.scene.as_mut().unwrap(),
                    None => self.gameplay.scene.as_mut().unwrap(),
                };
                scene.create_text(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                    bound.get_or_empty(3),
                    bound.get_or_empty(4),
                    bound.get_or_empty(5),
                    bound.get_or_empty(6),
                    &resolve_var,
                    host.audio_mut(),
                )?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadText => {
                let frame_name = bound.get_or_empty(0);
                let box_name = bound.get_or_empty(1);
                let raw_pattern = bound.get_or_empty(2);
                let stripped = raw_pattern.strip_prefix(b"@").unwrap_or(raw_pattern);
                let (prefix, is_wildcard) = match stripped.iter().position(|&b| b == b'*') {
                    Some(star) => (&stripped[..star], true),
                    None => (stripped, false),
                };
                let box_w = bound
                    .get(3)
                    .and_then(integer_token)
                    .filter(|&v| v > 0)
                    .unwrap_or(800);
                let box_h = bound
                    .get(4)
                    .and_then(integer_token)
                    .filter(|&v| v > 0)
                    .unwrap_or(600);
                let x_spacing = bound
                    .get(5)
                    .filter(|s| !s.eq_ignore_ascii_case(b"null"))
                    .and_then(integer_token)
                    .unwrap_or(self.config.margin_line);
                let y_spacing = bound
                    .get(6)
                    .filter(|s| !s.eq_ignore_ascii_case(b"null"))
                    .and_then(integer_token)
                    .unwrap_or(self.config.margin_row);

                let active_match = self.active_ctx().processes.first().and_then(|p| {
                    p.stack.iter().rev().find_map(|a| {
                        let f = &self.sources.files[a.id.slot].frames[a.id.frame];
                        (a.chapter == chapter && f.name == frame_name).then_some(a.id)
                    })
                });
                let target_frame = active_match.or_else(|| {
                    self.sources
                        .chapter_slots(chapter)
                        .into_iter()
                        .find_map(|slot| {
                            self.sources.files[slot].frames.iter().enumerate().find_map(
                                |(frame_idx, f)| {
                                    (f.name == frame_name).then_some(FrameId {
                                        slot,
                                        frame: frame_idx,
                                    })
                                },
                            )
                        })
                });
                if let Some(fid) = target_frame {
                    let file = Arc::clone(&self.sources.files[fid.slot]);
                    let frame = &file.frames[fid.frame];
                    let matched: Vec<_> = frame
                        .labels
                        .iter()
                        .filter(|l| {
                            l.box_name == box_name
                                && if is_wildcard {
                                    l.text_id.starts_with(prefix)
                                } else {
                                    l.text_id == prefix
                                }
                        })
                        .collect();
                    let source_file = script_basename(&file.path);
                    let vars = &self.variables;
                    let resolve_var = |var_name: &[u8]| vars.get(var_name).map(Value::token);
                    let host = &mut self.host;
                    let scene = match self.overlay.as_mut() {
                        Some(ov) => ov.scene.as_mut().unwrap(),
                        None => self.gameplay.scene.as_mut().unwrap(),
                    };
                    let audio = host.audio_mut();
                    let mut load_res = Ok(());
                    for label in matched {
                        let end =
                            if file.bytes.get(label.end..).is_some_and(|s| {
                                s.len() >= 6 && s[..6].eq_ignore_ascii_case(b"</pre>")
                            }) {
                                label.end
                            } else {
                                label.end.saturating_add(1).min(file.bytes.len())
                            };
                        let raw_bytes = if label.start <= end && end <= file.bytes.len() {
                            &file.bytes[label.start..end]
                        } else {
                            &[]
                        };
                        if let Err(err) = scene.load_text_label(
                            scope,
                            frame_name,
                            box_name,
                            &label.text_id,
                            source_file,
                            fid.slot,
                            raw_bytes,
                            label.start,
                            box_w,
                            box_h,
                            x_spacing,
                            y_spacing,
                            &resolve_var,
                            audio,
                        ) {
                            load_res = Err(err);
                            break;
                        }
                    }
                    self.reconcile_inline_workers();
                    load_res?;
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetBaseTextInterval => {
                let ms = decimal(bound.get_or_empty(0));
                if ms >= 0 {
                    self.system.text_interval = ms;
                    let _ = self
                        .variables
                        .set(b"$SYSTEM_text_interval", Value::Number(f64::from(ms)));
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::MoviePlay => {
                let path = bound.get_or_empty(0);
                let allow_interrupt = bound
                    .get(1)
                    .is_some_and(|v| v.eq_ignore_ascii_case(b"true"));
                if path.is_empty() {
                    return Ok(CommandOutcome::Continue);
                }
                let Some(vfs) = &self.vfs else {
                    return Ok(CommandOutcome::Continue);
                };
                let Some(file) = vfs.find_loose(path)? else {
                    return Ok(CommandOutcome::Continue);
                };
                let saved_skip = self.system.skip;
                let now = self.active_ctx().clock_ms;
                let Some(fg) = ForegroundMovie::open(
                    &file,
                    path.to_vec(),
                    allow_interrupt,
                    saved_skip,
                    now,
                    self.host.audio_mut(),
                )?
                else {
                    return Ok(CommandOutcome::Continue);
                };
                self.system.skip = 0;
                let _ = self.variables.set(b"$SYSTEM_skip", Value::Number(0.0));
                let (scene, host) = self.active_scene_and_host_mut();
                if let Some(scene) = scene {
                    if let Some(mut prev) = scene.foreground_movie.take() {
                        prev.stop(host.audio_mut());
                    }
                    scene.foreground_movie = Some(fg);
                }
                Ok(CommandOutcome::Wait(WaitKind::Movie))
            }
            CommandId::Request => {
                let Action::Request { target, verb } = action else {
                    unreachable!()
                };
                let ui = {
                    let host = &mut self.host;
                    let backlog = &mut self.backlog;
                    let scene = match self.overlay.as_mut() {
                        Some(ov) => ov.scene.as_mut().unwrap(),
                        None => self.gameplay.scene.as_mut().unwrap(),
                    };
                    scene.request_with_backlog(
                        scope,
                        target,
                        bound.get(1),
                        backlog,
                        host.audio_mut(),
                    )?
                };
                self.apply_ui_interaction(ui);
                if matches!(verb.as_slice(), b"Enter" | b"PushText") {
                    self.tick_texts()?;
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetVolume => {
                // Native `0x40ED30` -> `0x460A80`: validates duration via `0x412060` and supports
                // absolute `<n>` as well as relative `@<n>` / `@$var` / `@#var` volume operands.
                if let Some(duration_ms) = bound.native_digits_int(1) {
                    if let Some(value) = parse_relative_int(bound.get_or_empty(2), &self.variables)
                    {
                        let target = bound.get_or_empty(0);
                        let ease = bound.get(3);
                        let (scene, host) = self.active_scene_and_host_mut();
                        scene.unwrap().set_volume_relative(
                            scope,
                            target,
                            duration_ms,
                            value,
                            ease,
                            host.audio_mut(),
                        );
                    }
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetPan => {
                // Native `0x40EE10` (`0x40EE91`) validates duration via `0x412060` before dispatching.
                if let (Some(duration_ms), Some(value)) = (
                    bound.native_digits_int(1),
                    parse_relative_int(bound.get_or_empty(2), &self.variables),
                ) {
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene.unwrap().set_pan(
                        scope,
                        bound.get_or_empty(0),
                        duration_ms,
                        value,
                        bound.get(3),
                        host.audio_mut(),
                    );
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetFrequency => {
                // Native `0x40EEF0` (`0x40EF71`) validates duration via `0x412060` before dispatching.
                if let (Some(duration_ms), Some(value)) = (
                    bound.native_digits_int(1),
                    parse_relative_int(bound.get_or_empty(2), &self.variables),
                ) {
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene.unwrap().set_frequency(
                        scope,
                        bound.get_or_empty(0),
                        duration_ms,
                        value,
                        bound.get(3),
                        host.audio_mut(),
                    );
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetVertex => {
                let (scene, _) = self.active_scene_and_host_mut();
                scene.unwrap().set_vertex(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                );
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetAlias => {
                let Action::SetAlias { target, .. } = action else {
                    unreachable!()
                };
                let (scene, _) = self.active_scene_and_host_mut();
                scene.unwrap().set_alias(scope, target, bound.get(1))?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetStream => {
                let target = bound.get_or_empty(0);
                let ms = decimal(bound.get_or_empty(1));
                let (scene, host) = self.active_scene_and_host_mut();
                scene
                    .unwrap()
                    .set_stream(scope, target, ms, host.audio_mut())?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetLoopPoint => {
                if let Action::SetLoopPoint {
                    target,
                    start_ms,
                    end_ms,
                } = action
                {
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene.unwrap().set_loop_point(
                        scope,
                        target,
                        *start_ms,
                        *end_ms,
                        host.audio_mut(),
                    )?;
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::ClearScore => {
                self.variables.clear_score(bound.get_or_empty(0));
                Ok(CommandOutcome::Continue)
            }
            CommandId::ClearBacklog => {
                self.backlog.clear();
                let host = &mut self.host;
                let backlog = &mut self.backlog;
                if let Some(scene) = self.overlay.as_mut().and_then(|ov| ov.scene.as_mut()) {
                    scene.stop_backlog_replays(host.audio_mut());
                    scene.sync_backlog_views(backlog);
                }
                if let Some(scene) = self.gameplay.scene.as_mut() {
                    scene.stop_backlog_replays(host.audio_mut());
                    scene.sync_backlog_views(backlog);
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetBacklog => {
                // Native `0x403680` & `0x45A480` suppress backlog and `$SYSTEM_last_text` in overlay mode `400`.
                if !self.is_overlay_active() {
                    let text = bound.get_or_empty(0);
                    self.backlog.push(text, bound.get(1), bound.get(2));
                    self.set_last_text_from_bytes(text);
                    let backlog = &mut self.backlog;
                    if let Some(scene) = self.gameplay.scene.as_mut() {
                        scene.sync_backlog_views(backlog);
                    }
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::Save => {
                let slot = decimal(bound.get_or_empty(0));
                if slot == 0 {
                    self.save_common()?;
                } else if (1..=9999).contains(&slot) {
                    let slot = slot as u32;
                    let resume_pc = (!self.is_overlay_active()).then_some(resume);
                    let snapshot = Snapshot::capture(self, resume_pc)?;
                    let bytes = snapshot.to_json_bytes()?;
                    self.host.write_save(slot, &bytes)?;
                    // Native `0x45AAE0`: generate 100×75 NPSI `thum.npf` from `VIDEO` for slots != 9999.
                    if slot != 9999 && self.host.supports_user_files() {
                        self.write_save_thumbnail(slot)?;
                    }
                    self.save_common()?;
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::Load => {
                let slot = decimal(bound.get_or_empty(0));
                let delete_after = bound
                    .get(1)
                    .is_some_and(|v| v.eq_ignore_ascii_case(b"true"));
                if (1..=9999).contains(&slot) {
                    Ok(CommandOutcome::LoadSave {
                        slot: slot as u32,
                        delete_after,
                    })
                } else {
                    Ok(CommandOutcome::Continue)
                }
            }
            CommandId::DeleteSaveFile => {
                let slot = decimal(bound.get_or_empty(0));
                if (1..=9999).contains(&slot) {
                    self.host.delete_save(slot as u32)?;
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::Reset => Ok(CommandOutcome::Reset),
            CommandId::Exit => Ok(CommandOutcome::Exit),
            CommandId::Wait => {
                let raw = parse_duration(bound.get_or_empty(0));
                let mult = self.play_speed_multiplier();
                let mut ms = if (mult - 1.0).abs() < f64::EPSILON || raw == 0 {
                    raw
                } else {
                    ((raw as f64) / mult).floor() as u64
                };
                // Background workers (`Lip1`, `Eye1`, etc.) run in `while(1)` loops on separate
                // OS threads in Windows; under cooperative scheduling a positive `Wait` truncated
                // to `0 ms` (e.g., `Wait(20)` under 32x skip) would busy-spin forever at `now`.
                if raw > 0 && self.active_ctx().running > 0 {
                    ms = ms.max(1);
                }
                Ok(CommandOutcome::Wait(WaitKind::Time { ms }))
            }
            CommandId::WaitKey => {
                if !self.is_overlay_active() && self.system.skip != 0 {
                    return Ok(CommandOutcome::Continue);
                }
                let timeout_ms = integer_token(bound.get_or_empty(0))
                    .filter(|&n| n != -1)
                    .map(|n| u64::from(n as u32));
                Ok(CommandOutcome::Wait(WaitKind::Key { timeout_ms }))
            }
            CommandId::WaitAction
            | CommandId::WaitPlay
            | CommandId::WaitFade
            | CommandId::WaitMove
            | CommandId::WaitZoom
            | CommandId::WaitRotate
            | CommandId::WaitShake
            | CommandId::WaitText => {
                let mask = match spec.id {
                    CommandId::WaitAction | CommandId::WaitPlay => ActionMask::ALL,
                    CommandId::WaitFade => ActionMask::FADE,
                    CommandId::WaitMove => ActionMask::MOVE,
                    CommandId::WaitZoom => ActionMask::ZOOM,
                    CommandId::WaitRotate => ActionMask::ROTATE,
                    CommandId::WaitShake => ActionMask::SHAKE,
                    CommandId::WaitText => ActionMask::TEXT,
                    _ => unreachable!(),
                };
                Ok(standalone_action_wait(
                    chapter.instance,
                    bound.get_or_empty(0),
                    mask,
                    bound.get(1),
                ))
            }
            CommandId::CreateProcess => {
                if self
                    .sources
                    .process_frame(chapter, bound.get_or_empty(4))
                    .is_some()
                {
                    let Action::Command { name, args } = action else {
                        unreachable!()
                    };
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene
                        .unwrap()
                        .execute_command_in(scope, name, args, host.audio_mut())?;
                    self.reconcile_inline_workers();
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::Draw => Ok(CommandOutcome::Continue),
            CommandId::Move
            | CommandId::MoveCube
            | CommandId::MoveCamera
            | CommandId::Zoom
            | CommandId::Rotate
            | CommandId::Shake
            | CommandId::BezierMove
            | CommandId::DrawTransition => {
                let Action::Command { name, args } = action else {
                    unreachable!()
                };
                let preloaded = if spec.id == CommandId::DrawTransition {
                    self.preload_user_files(&[bound.get_or_empty(6)])?
                } else {
                    Vec::new()
                };
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let user_reader = (!preloaded.is_empty()).then_some(&reader as _);
                let vars = &self.variables;
                let resolve_var = |var_name: &[u8]| resolve_var_f64(vars, var_name);
                let host = &mut self.host;
                let scene = match self.overlay.as_mut() {
                    Some(ov) => ov.scene.as_mut().unwrap(),
                    None => self.gameplay.scene.as_mut().unwrap(),
                };
                scene.execute_command_with_vars(
                    scope,
                    name,
                    args,
                    &resolve_var,
                    user_reader,
                    host.audio_mut(),
                )?;
                let (mask, wait_index) = match spec.id {
                    CommandId::Move => (ActionMask::MOVE, 5),
                    CommandId::MoveCube | CommandId::MoveCamera => (ActionMask::MOVE, 6),
                    CommandId::Zoom => (ActionMask::ZOOM, 5),
                    CommandId::Rotate => (ActionMask::ROTATE, 6),
                    CommandId::Shake => (ActionMask::SHAKE, 8),
                    CommandId::BezierMove => (ActionMask::MOVE, 4),
                    CommandId::DrawTransition => (ActionMask::TRANSITION, 7),
                    _ => unreachable!(),
                };
                Ok(inline_action_wait(
                    chapter.instance,
                    bound.get_or_empty(0),
                    mask,
                    bound.get_or_empty(wait_index),
                ))
            }
            CommandId::Delete => {
                let Action::Command { name, args } = action else {
                    unreachable!()
                };
                {
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene
                        .unwrap()
                        .execute_command_in(scope, name, args, host.audio_mut())?;
                }
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateScrollbar => {
                let preloaded = self.preload_user_files(&[bound.get_or_empty(8)])?;
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let (scene, host) = self.active_scene_and_host_mut();
                scene.unwrap().create_scrollbar(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                    bound.get_or_empty(3),
                    bound.get_or_empty(4),
                    bound.get_or_empty(5),
                    bound.get_or_empty(6),
                    bound.get_or_empty(7),
                    bound.get_or_empty(8),
                    Some(&reader),
                    host.audio_mut(),
                )?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetScrollbar => {
                let backlog = &mut self.backlog;
                let scene = match self.overlay.as_mut() {
                    Some(ov) => ov.scene.as_mut().unwrap(),
                    None => self.gameplay.scene.as_mut().unwrap(),
                };
                scene.set_scrollbar(scope, bound.get_or_empty(0), bound.get_or_empty(1), backlog);
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateBacklog => {
                let defaults = BacklogLayout::default();
                let read_i32 = |var: &[u8], fallback: i32| match self.variables.get(var) {
                    Some(Value::Number(n)) if n.is_finite() => *n as i32,
                    _ => fallback,
                };
                let layout = BacklogLayout {
                    row_max: read_i32(b"$SYSTEM_backlog_row_max", defaults.row_max),
                    voice_icon_x: read_i32(b"$SYSTEM_backlog_voice_icon_x", defaults.voice_icon_x),
                    position_x: read_i32(b"$SYSTEM_backlog_position_x", defaults.position_x),
                    position_y: read_i32(b"$SYSTEM_backlog_position_y", defaults.position_y),
                    row_interval: read_i32(b"$SYSTEM_backlog_row_interval", defaults.row_interval),
                    character_width: read_i32(
                        b"$SYSTEM_backlog_character_width",
                        defaults.character_width,
                    ),
                };
                let host = &mut self.host;
                let backlog = &mut self.backlog;
                let scene = match self.overlay.as_mut() {
                    Some(ov) => ov.scene.as_mut().unwrap(),
                    None => self.gameplay.scene.as_mut().unwrap(),
                };
                scene.create_backlog(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    layout,
                    backlog,
                    host.audio_mut(),
                )?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateAnimation => {
                let preloaded = self.preload_user_files(&[bound.get_or_empty(4)])?;
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let gallery = {
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene.unwrap().create_animation(
                        scope,
                        bound.get_or_empty(0),
                        bound.get_or_empty(1),
                        bound.get_or_empty(2),
                        bound.get_or_empty(3),
                        bound.get_or_empty(4),
                        Some(&reader),
                        host.audio_mut(),
                    )?
                };
                if let Some(flag) = gallery {
                    let _ = self.variables.set(&flag, Value::Number(1.0));
                }
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateFrame => {
                let preloaded = self.preload_user_files(&[bound.get_or_empty(5)])?;
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let gallery = {
                    let (scene, host) = self.active_scene_and_host_mut();
                    scene.unwrap().create_frame(
                        scope,
                        bound.get_or_empty(0),
                        bound.get_or_empty(1),
                        bound.get_or_empty(2),
                        bound.get_or_empty(3),
                        bound.get_or_empty(4),
                        bound.get_or_empty(5),
                        Some(&reader),
                        host.audio_mut(),
                    )?
                };
                if let Some(flag) = gallery {
                    let _ = self.variables.set(&flag, Value::Number(1.0));
                }
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateStencil => {
                let preloaded = self.preload_user_files(&[bound.get_or_empty(4)])?;
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let (scene, host) = self.active_scene_and_host_mut();
                scene.unwrap().create_stencil(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                    bound.get_or_empty(3),
                    bound.get_or_empty(4),
                    bound.get(5),
                    Some(&reader),
                    host.audio_mut(),
                )?;
                self.reconcile_inline_workers();
                Ok(CommandOutcome::Continue)
            }
            CommandId::SetComposite => {
                let preloaded = self.preload_user_files(&[bound.get_or_empty(3)])?;
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let (scene, _) = self.active_scene_and_host_mut();
                scene.unwrap().set_composite(
                    scope,
                    bound.get_or_empty(0),
                    bound.get_or_empty(1),
                    bound.get_or_empty(2),
                    bound.get_or_empty(3),
                    Some(&reader),
                )?;
                Ok(CommandOutcome::Continue)
            }
            CommandId::LoadNPT => Ok(CommandOutcome::Continue),
            CommandId::DateTime => {
                let dt = self.host.wall_datetime();
                let fields = [dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second];
                for (idx, value) in fields.into_iter().enumerate() {
                    if let Some(name) = bound.get(idx) {
                        if variable(name) {
                            let _ = self.variables.set(name, Value::Number(f64::from(value)));
                        }
                    }
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::CursorPosition => {
                let (cx, cy) = self.active_ctx().last_cursor;
                if let Some(name) = bound.get(0) {
                    if variable(name) {
                        let _ = self.variables.set(name, Value::Number(f64::from(cx)));
                    }
                }
                if let Some(name) = bound.get(1) {
                    if variable(name) {
                        let _ = self.variables.set(name, Value::Number(f64::from(cy)));
                    }
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::WriteFile => {
                let path = bound.get_or_empty(0);
                let text = bound.get_or_empty(1);
                if !path.is_empty() {
                    self.host.write_user_file(path, text)?;
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::System => {
                let op = bound.get_or_empty(0);
                if let Some(target) = op.strip_prefix(b"OPEN:") {
                    if !target.is_empty() {
                        self.host
                            .on_request(HostRequest::OpenExternal(target.to_vec()));
                    }
                }
                Ok(CommandOutcome::Continue)
            }
            CommandId::CreateCamera
            | CommandId::CreateChoice
            | CommandId::CreateCube
            | CommandId::CreateEffect
            | CommandId::CreateMask
            | CommandId::CreateMovie
            | CommandId::CreateName
            | CommandId::Disable
            | CommandId::DrawEffect
            | CommandId::SetBlur
            | CommandId::SetChip
            | CommandId::SetFov
            | CommandId::SetImage
            | CommandId::SetLoop
            | CommandId::SetNextFocus
            | CommandId::SetShade
            | CommandId::SetTone => {
                let Action::Command { name, args } = action else {
                    unreachable!()
                };
                let preloaded = match spec.id {
                    CommandId::CreateMask => self.preload_user_files(&[bound.get_or_empty(4)])?,
                    CommandId::SetImage => self.preload_user_files(&[bound.get_or_empty(1)])?,
                    CommandId::CreateCube => self.preload_user_files(&[
                        bound.get_or_empty(2),
                        bound.get_or_empty(3),
                        bound.get_or_empty(4),
                        bound.get_or_empty(5),
                        bound.get_or_empty(6),
                        bound.get_or_empty(7),
                    ])?,
                    _ => Vec::new(),
                };
                let reader = |p: &[u8]| -> Result<Option<Vec<u8>>> {
                    Ok(preloaded
                        .iter()
                        .find(|(k, _)| k.as_slice() == p)
                        .map(|(_, v)| v.clone()))
                };
                let user_reader = (!preloaded.is_empty()).then_some(&reader as _);
                let vars = &self.variables;
                let resolve_var = |var_name: &[u8]| resolve_var_f64(vars, var_name);
                let host = &mut self.host;
                let scene = match self.overlay.as_mut() {
                    Some(ov) => ov.scene.as_mut().unwrap(),
                    None => self.gameplay.scene.as_mut().unwrap(),
                };
                scene.execute_command_with_vars(
                    scope,
                    name,
                    args,
                    &resolve_var,
                    user_reader,
                    host.audio_mut(),
                )?;
                if matches!(
                    spec.id,
                    CommandId::CreateCamera
                        | CommandId::CreateChoice
                        | CommandId::CreateCube
                        | CommandId::CreateEffect
                        | CommandId::CreateMask
                        | CommandId::CreateMovie
                        | CommandId::CreateName
                ) {
                    self.reconcile_inline_workers();
                }
                Ok(CommandOutcome::Continue)
            }
        }
    }

    /// Generate and persist the 100×75 `NPSI` `thum.npf` thumbnail for `Save(slot)` (`0x45AAE0`).
    fn write_save_thumbnail(&mut self, slot: u32) -> Result<()> {
        let source = if let Some(video) = self.video_capture.as_ref() {
            Some(video.clone_fresh())
        } else if let Some(scene) = self.gameplay.scene.as_ref() {
            Some(ImageSurface::capture_screen(&scene.layers())?)
        } else {
            None
        };
        let Some(surface) = source else {
            return Ok(());
        };
        let thumb = surface.make_thumbnail_100x75()?;
        let npsi = encode_npsi(&thumb);
        let mut save_path = self.save_path_bytes();
        while matches!(save_path.last(), Some(b'/' | b'\\')) {
            save_path.pop();
        }
        let suffix = format!("/{slot:04}/thum.npf");
        let mut path = Vec::with_capacity(save_path.len() + suffix.len());
        path.extend_from_slice(&save_path);
        path.extend_from_slice(suffix.as_bytes());
        self.host.write_user_file(&path, &npsi)
    }
}

/// Resolve absolute `<n>`, relative `@<n>`, or relative `@$var` / `@#var` operands
/// for `SetPan` (`0x460C30`) and `SetFrequency` (`0x460D70`).
fn parse_relative_int(token: &[u8], vars: &Variables) -> Option<RelativeInt> {
    if let Some(rest) = token.strip_prefix(b"@") {
        if variable(rest) {
            let value = vars.get(rest)?;
            let delta = match value {
                Value::Number(n) => *n as i32,
                Value::Text(bytes) => decimal(bytes),
            };
            Some(RelativeInt::Relative(delta))
        } else {
            Some(RelativeInt::Relative(decimal(rest)))
        }
    } else {
        Some(RelativeInt::Absolute(decimal(token)))
    }
}
