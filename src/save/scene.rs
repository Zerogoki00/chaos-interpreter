use super::codec::{
    decode_inline_surface, encode_inline_surface, GuestBytes, MAX_INLINE_IMAGE_DIM,
};
use super::schema::*;
use crate::config::SystemConfig;
use crate::font::{allocate_text_surface, FontEngine, FontStyle};
use crate::image::{decode_image, ImageSurface};
use crate::movie::MovieDecoder;
use crate::render::{QuadCornersMode, Rect};
use crate::scene::{
    bresenham_points,
    text::{layout_create_text, layout_text, load_text_surface_size},
    ActiveTextIcon, BacklogLayout, BacklogView, BezierMove, BezierSegment, BlurState, Camera,
    ColorRect, Cube, DrawEffectState, Ease, Font, FontGlyph, ForegroundMovie, Kind as SceneKind,
    LensEffect, LoadedImage, ManagerIndex, Movie, Node, Object, ObjectId, Scene, Scrollbar,
    ScrollbarOrientation, ShakeState, SolidSurface, SplitKind, SplitShard, SplitState,
    SurfaceFilter, Text, TextSource, TextVoice, Texture, TextureSource, Transition, Tween,
    WaveKind, WaveState, Window, CHOICE_STATES,
};
use crate::sound::{find_asset, AudioBackend, Category, Playback, SoundId};
use crate::vfs::{display_bytes, Vfs};
use anyhow::{ensure, Context, Result};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

const MAX_CLIP_SOURCE_DEPTH: usize = 32;

fn validate_ease(ease: SavedEase) -> Result<Ease> {
    match ease {
        SavedEase::Accel { power } | SavedEase::Decel { power } => {
            ensure!(
                (1..=16).contains(&power),
                "invalid snapshot ease power {power}"
            );
        }
        _ => {}
    }
    Ok(ease.into())
}

fn validate_tween1(tween: &SavedTween1, now: u64) -> Result<Tween<1>> {
    ensure!(
        tween.start <= tween.end && tween.start <= now,
        "invalid snapshot tween bounds ({}..={}) at time {now}",
        tween.start,
        tween.end
    );
    Ok(Tween {
        start: tween.start,
        end: tween.end,
        from: tween.from,
        to: tween.to,
        ease: validate_ease(tween.ease)?,
    })
}

fn validate_tween2(tween: &SavedTween2, now: u64) -> Result<Tween<2>> {
    ensure!(
        tween.start <= tween.end && tween.start <= now,
        "invalid snapshot tween bounds ({}..={}) at time {now}",
        tween.start,
        tween.end
    );
    Ok(Tween {
        start: tween.start,
        end: tween.end,
        from: tween.from,
        to: tween.to,
        ease: validate_ease(tween.ease)?,
    })
}

fn validate_tween3(tween: &SavedTween3, now: u64) -> Result<Tween<3>> {
    ensure!(
        tween.start <= tween.end && tween.start <= now,
        "invalid snapshot tween bounds ({}..={}) at time {now}",
        tween.start,
        tween.end
    );
    Ok(Tween {
        start: tween.start,
        end: tween.end,
        from: tween.from,
        to: tween.to,
        ease: validate_ease(tween.ease)?,
    })
}

fn capture_bezier(b: &BezierMove) -> SavedBezierMove {
    SavedBezierMove {
        start: b.start,
        end: b.end,
        ease: b.ease.into(),
        segments: b
            .segments
            .iter()
            .map(|s| SavedBezierSegment {
                p0: s.p0,
                c1: s.c1,
                c2: s.c2,
                p3: s.p3,
            })
            .collect(),
    }
}

fn restore_bezier(saved: &SavedBezierMove, now: u64) -> Result<BezierMove> {
    ensure!(
        saved.start <= saved.end && saved.start <= now && !saved.segments.is_empty(),
        "invalid snapshot bezier bounds ({}..={}) at time {now}",
        saved.start,
        saved.end
    );
    Ok(BezierMove {
        start: saved.start,
        end: saved.end,
        ease: validate_ease(saved.ease)?,
        segments: saved
            .segments
            .iter()
            .map(|s| BezierSegment {
                p0: s.p0,
                c1: s.c1,
                c2: s.c2,
                p3: s.p3,
            })
            .collect(),
    })
}

fn capture_shake(s: &ShakeState) -> SavedShake {
    SavedShake {
        start: s.start,
        end: s.end,
        from: s.from,
        to: s.to,
        period: s.period,
        ease: s.ease.into(),
        interval_ms: s.interval_ms,
        last_flip_ms: s.last_flip_ms,
        sign: s.sign,
        offset: s.offset,
    }
}

fn restore_shake(saved: &SavedShake, now: u64) -> Result<ShakeState> {
    ensure!(
        saved.start <= saved.end
            && saved.start <= now
            && saved.last_flip_ms <= now
            && (0..=1000).contains(&saved.period)
            && matches!(saved.sign, -1 | 1),
        "invalid snapshot shake state at time {now}"
    );
    Ok(ShakeState {
        start: saved.start,
        end: saved.end,
        from: saved.from,
        to: saved.to,
        period: saved.period,
        ease: validate_ease(saved.ease)?,
        interval_ms: saved.interval_ms,
        last_flip_ms: saved.last_flip_ms,
        sign: saved.sign,
        offset: saved.offset,
    })
}

fn capture_blur(b: &BlurState) -> SavedBlur {
    SavedBlur {
        samples: b.samples,
        level: b.level,
        delay_ms: b.delay_ms,
        last_move: b.last_move.map(Into::into),
        last_bezier: b.last_bezier.as_ref().map(capture_bezier),
        last_rotate: b.last_rotate.map(Into::into),
        last_zoom: b.last_zoom.map(Into::into),
    }
}

fn restore_blur(saved: &SavedBlur, now: u64) -> Result<BlurState> {
    ensure!(
        (1..=3).contains(&saved.samples) && (1..=1000).contains(&saved.level),
        "invalid snapshot blur parameters (samples={}, level={})",
        saved.samples,
        saved.level
    );
    Ok(BlurState {
        samples: saved.samples,
        level: saved.level,
        delay_ms: saved.delay_ms,
        last_move: saved
            .last_move
            .as_ref()
            .map(|t| validate_tween3(t, now))
            .transpose()?,
        last_bezier: saved
            .last_bezier
            .as_ref()
            .map(|b| restore_bezier(b, now))
            .transpose()?,
        last_rotate: saved
            .last_rotate
            .as_ref()
            .map(|t| validate_tween3(t, now))
            .transpose()?,
        last_zoom: saved
            .last_zoom
            .as_ref()
            .map(|t| validate_tween2(t, now))
            .transpose()?,
    })
}

fn capture_draw_effect(e: &DrawEffectState) -> SavedDrawEffect {
    match e {
        DrawEffectState::Wave(w) => SavedDrawEffect::Wave {
            wave_kind: match w.kind {
                WaveKind::LowWave => SavedWaveKind::LowWave,
                WaveKind::MiddleWave => SavedWaveKind::MiddleWave,
                WaveKind::HighWave => SavedWaveKind::HighWave,
                WaveKind::SuperWave => SavedWaveKind::SuperWave,
            },
            tween: w.tween.into(),
            from: w.from,
            to: w.to,
            current_amp: w.current_amp,
            phase_offset: w.phase_offset,
            last_step_ms: w.last_step_ms,
        },
        DrawEffectState::Split(s) => SavedDrawEffect::Split {
            split_kind: match s.kind {
                SplitKind::SoftSplit => SavedSplitKind::SoftSplit,
                SplitKind::Split => SavedSplitKind::Split,
                SplitKind::HardSplit => SavedSplitKind::HardSplit,
            },
            tween: s.tween.into(),
            from: s.from,
            to: s.to,
            start_y: s.start_y,
            last_step_ms: s.last_step_ms,
            settled: s.settled,
            shards: s
                .shards
                .iter()
                .map(|sh| SavedSplitShard {
                    local_xy: sh.local_xy,
                    uv: sh.uv,
                    offset: sh.offset,
                    rot_deg: sh.rot_deg,
                    speed: sh.speed,
                    alt_sign: sh.alt_sign,
                })
                .collect(),
        },
    }
}

fn restore_draw_effect(saved: &SavedDrawEffect, now: u64) -> Result<DrawEffectState> {
    match saved {
        SavedDrawEffect::Wave {
            wave_kind,
            tween,
            from,
            to,
            current_amp,
            phase_offset,
            last_step_ms,
        } => {
            ensure!(
                (0..=1000).contains(from) && (0..=1000).contains(to) && *last_step_ms <= now,
                "invalid snapshot wave effect parameters"
            );
            Ok(DrawEffectState::Wave(WaveState {
                kind: match wave_kind {
                    SavedWaveKind::LowWave => WaveKind::LowWave,
                    SavedWaveKind::MiddleWave => WaveKind::MiddleWave,
                    SavedWaveKind::HighWave => WaveKind::HighWave,
                    SavedWaveKind::SuperWave => WaveKind::SuperWave,
                },
                tween: validate_tween1(tween, now)?,
                from: *from,
                to: *to,
                current_amp: *current_amp,
                phase_offset: *phase_offset,
                last_step_ms: *last_step_ms,
            }))
        }
        SavedDrawEffect::Split {
            split_kind,
            tween,
            from,
            to,
            start_y,
            last_step_ms,
            settled,
            shards,
        } => {
            ensure!(
                (0..=1000).contains(from)
                    && (0..=1000).contains(to)
                    && *last_step_ms <= now
                    && shards.len() <= 300,
                "invalid snapshot split effect parameters"
            );
            Ok(DrawEffectState::Split(SplitState {
                kind: match split_kind {
                    SavedSplitKind::SoftSplit => SplitKind::SoftSplit,
                    SavedSplitKind::Split => SplitKind::Split,
                    SavedSplitKind::HardSplit => SplitKind::HardSplit,
                },
                tween: validate_tween1(tween, now)?,
                from: *from,
                to: *to,
                start_y: *start_y,
                last_step_ms: *last_step_ms,
                settled: *settled,
                shards: shards
                    .iter()
                    .map(|sh| SplitShard {
                        local_xy: sh.local_xy,
                        uv: sh.uv,
                        offset: sh.offset,
                        rot_deg: sh.rot_deg,
                        speed: sh.speed,
                        alt_sign: sh.alt_sign,
                    })
                    .collect(),
            }))
        }
    }
}

fn capture_node(node: &Node) -> SavedNode {
    let (movement, movement_z) = match node.movement {
        Some(m) => (
            Some(SavedTween2 {
                start: m.start,
                end: m.end,
                from: [m.from[0], m.from[1]],
                to: [m.to[0], m.to[1]],
                ease: m.ease.into(),
            }),
            (m.from[2] != 0 || m.to[2] != 0).then_some((m.from[2], m.to[2])),
        ),
        None => (None, None),
    };
    SavedNode {
        id: node.id.0,
        manager: node.manager,
        parent: node.parent.map(|id| id.0),
        children: node.children.iter().map(|id| id.0).collect(),
        name: GuestBytes(node.name.clone()),
        alias: node.alias.clone().map(GuestBytes),
        locked: node.locked,
        disused: node.disused,
        hideable: node.hideable,
        priority: node.priority,
        x: node.x,
        y: node.y,
        z: node.z,
        camera_z_offset: node.camera_z_offset,
        inherit_position: Some(node.inherit_position),
        parent_origin: node.parent_origin,
        opacity: node.opacity,
        pivot: node.pivot,
        corners_mode: Some(node.corners_mode.into()),
        smoothing: node.smoothing,
        rotation: node.rotation,
        rot_int: node.rot_int,
        zoom: node.zoom,
        mode: node.mode.into(),
        erased: node.erased,
        fade: node.fade.map(Into::into),
        movement,
        movement_z,
        scaling: node.scaling.map(Into::into),
        rotation_tween: node.rotation_tween.map(Into::into),
        bezier: node.bezier.as_ref().map(capture_bezier),
        shake: node.shake.as_ref().map(capture_shake),
        chip: node.chip.map(|c| SavedRect {
            x: c.x,
            y: c.y,
            width: c.width,
            height: c.height,
        }),
        blur: node.blur.as_ref().map(capture_blur),
        draw_effect: node.draw_effect.as_ref().map(capture_draw_effect),
    }
}

fn restore_node(
    saved: &SavedNode,
    kind: SceneKind,
    default_inherit_position: bool,
    action_now: u64,
) -> Result<Node> {
    for &angle in &saved.rotation {
        ensure!(angle.is_finite(), "snapshot node rotation is not finite");
    }
    let movement = saved
        .movement
        .as_ref()
        .map(|t| {
            let m2 = validate_tween2(t, action_now)?;
            let (fz, tz) = saved.movement_z.unwrap_or((0, 0));
            Ok::<_, anyhow::Error>(Tween {
                start: m2.start,
                end: m2.end,
                from: [m2.from[0], m2.from[1], fz],
                to: [m2.to[0], m2.to[1], tz],
                ease: m2.ease,
            })
        })
        .transpose()?;
    let chip = saved
        .chip
        .map(|c| {
            ensure!(
                c.x >= 0 && c.y >= 0 && c.width > 0 && c.height > 0,
                "invalid snapshot chip rect"
            );
            Ok::<_, anyhow::Error>(Rect {
                x: c.x,
                y: c.y,
                width: c.width,
                height: c.height,
            })
        })
        .transpose()?;
    let corners_mode = match saved.corners_mode {
        Some(m) => m.into(),
        None if chip.is_some() => QuadCornersMode::Chip,
        None if saved.pivot.is_some() => QuadCornersMode::Vertex,
        None => QuadCornersMode::Default,
    };
    Ok(Node {
        id: ObjectId(saved.id),
        manager: saved.manager,
        parent: saved.parent.map(ObjectId),
        children: saved.children.iter().copied().map(ObjectId).collect(),
        name: saved.name.0.clone(),
        alias: saved.alias.as_ref().map(|a| a.0.clone()),
        locked: saved.locked,
        disused: saved.disused,
        hideable: saved.hideable,
        priority: saved.priority,
        x: saved.x,
        y: saved.y,
        z: saved.z,
        camera_z_offset: saved.camera_z_offset,
        inherit_position: saved.inherit_position.unwrap_or(default_inherit_position),
        parent_origin: saved.parent_origin,
        opacity: saved.opacity,
        pivot: saved.pivot,
        corners_mode,
        smoothing: saved.smoothing,
        rotation: saved.rotation,
        rot_int: saved.rot_int,
        kind,
        zoom: saved.zoom,
        mode: saved.mode.into(),
        erased: saved.erased,
        fade: saved
            .fade
            .as_ref()
            .map(|t| validate_tween1(t, action_now))
            .transpose()?,
        movement,
        scaling: saved
            .scaling
            .as_ref()
            .map(|t| validate_tween2(t, action_now))
            .transpose()?,
        rotation_tween: saved
            .rotation_tween
            .as_ref()
            .map(|t| validate_tween3(t, action_now))
            .transpose()?,
        bezier: saved
            .bezier
            .as_ref()
            .map(|b| restore_bezier(b, action_now))
            .transpose()?,
        shake: saved
            .shake
            .as_ref()
            .map(|s| restore_shake(s, action_now))
            .transpose()?,
        chip,
        blur: saved
            .blur
            .as_ref()
            .map(|b| restore_blur(b, action_now))
            .transpose()?,
        draw_effect: saved
            .draw_effect
            .as_ref()
            .map(|e| restore_draw_effect(e, action_now))
            .transpose()?,
        spans: OnceLock::new(),
    })
}

fn capture_image_source(
    source: &TextureSource,
    source_path: Option<&[u8]>,
    surface: &ImageSurface,
) -> Result<SavedImageSource> {
    match (source, source_path) {
        (TextureSource::Asset(_), Some(path)) => Ok(SavedImageSource::Asset {
            path: GuestBytes(path.to_vec()),
        }),
        (TextureSource::UserFile(path), _) => Ok(SavedImageSource::UserFile {
            path: GuestBytes(path.clone()),
            width: surface.width,
            height: surface.height,
            has_alpha: surface.has_alpha,
            pixels_zlib_b64: encode_inline_surface(surface)?,
        }),
        (TextureSource::Color(argb), _) => Ok(SavedImageSource::Color {
            width: surface.width,
            height: surface.height,
            argb: *argb,
        }),
        (
            TextureSource::Clip {
                origin,
                origin_path: Some(path),
                src_x,
                src_y,
                width,
                height,
            },
            _,
        ) if matches!(origin.as_ref(), TextureSource::Asset(_)) => Ok(SavedImageSource::Clip {
            origin: Box::new(SavedImageSource::Asset {
                path: GuestBytes(path.clone()),
            }),
            src_x: *src_x,
            src_y: *src_y,
            width: *width,
            height: *height,
        }),
        (TextureSource::Video, _) => Ok(SavedImageSource::Video {
            width: surface.width,
            height: surface.height,
            has_alpha: surface.has_alpha,
            pixels_zlib_b64: encode_inline_surface(surface)?,
        }),
        _ => Ok(SavedImageSource::Screen {
            width: surface.width,
            height: surface.height,
            has_alpha: surface.has_alpha,
            pixels_zlib_b64: encode_inline_surface(surface)?,
        }),
    }
}

fn restore_image_source(saved: &SavedImageSource, vfs: &Vfs) -> Result<LoadedImage> {
    restore_image_source_inner(saved, vfs, 0)
}

fn restore_image_source_inner(
    saved: &SavedImageSource,
    vfs: &Vfs,
    depth: usize,
) -> Result<LoadedImage> {
    ensure!(
        depth <= MAX_CLIP_SOURCE_DEPTH,
        "snapshot nested clip source depth exceeds limit ({MAX_CLIP_SOURCE_DEPTH})"
    );
    match saved {
        SavedImageSource::Asset { path } => {
            let asset = vfs.resolve(&path.0)?;
            let bytes = asset.read_all()?;
            let surface = decode_image(&bytes)?
                .with_context(|| format!("unrecognized image asset {}", display_bytes(&path.0)))?;
            Ok(LoadedImage {
                source: TextureSource::Asset(asset),
                source_path: Some(path.0.clone()),
                surface: Rc::new(surface),
                filter: SurfaceFilter::default(),
            })
        }
        SavedImageSource::UserFile {
            path,
            width,
            height,
            has_alpha,
            pixels_zlib_b64,
        } => {
            let surface = decode_inline_surface(*width, *height, *has_alpha, pixels_zlib_b64)?;
            Ok(LoadedImage {
                source: TextureSource::UserFile(path.0.clone()),
                source_path: Some(path.0.clone()),
                surface: Rc::new(surface),
                filter: SurfaceFilter::default(),
            })
        }
        SavedImageSource::Screen {
            width,
            height,
            has_alpha,
            pixels_zlib_b64,
        } => {
            let surface = decode_inline_surface(*width, *height, *has_alpha, pixels_zlib_b64)?;
            Ok(LoadedImage {
                source: TextureSource::Screen,
                source_path: None,
                surface: Rc::new(surface),
                filter: SurfaceFilter::default(),
            })
        }
        SavedImageSource::Video {
            width,
            height,
            has_alpha,
            pixels_zlib_b64,
        } => {
            let surface = decode_inline_surface(*width, *height, *has_alpha, pixels_zlib_b64)?;
            Ok(LoadedImage {
                source: TextureSource::Video,
                source_path: None,
                surface: Rc::new(surface),
                filter: SurfaceFilter::default(),
            })
        }
        SavedImageSource::Color {
            width,
            height,
            argb,
        } => {
            ensure!(
                *width > 0
                    && *height > 0
                    && *width <= MAX_INLINE_IMAGE_DIM
                    && *height <= MAX_INLINE_IMAGE_DIM,
                "invalid saved LoadColor dimensions ({width}x{height})"
            );
            let surface = ImageSurface::solid(*width, *height, *argb)?;
            Ok(LoadedImage {
                source: TextureSource::Color(*argb),
                source_path: None,
                surface: Rc::new(surface),
                filter: SurfaceFilter::default(),
            })
        }
        SavedImageSource::Clip {
            origin,
            src_x,
            src_y,
            width,
            height,
        } => {
            let base = restore_image_source_inner(origin, vfs, depth + 1)?;
            let cropped = base
                .surface
                .crop(*src_x, *src_y, *width, *height)?
                .with_context(|| {
                    format!(
                        "snapshot clip rect ({src_x}, {src_y}, {width}, {height}) out of bounds"
                    )
                })?;
            Ok(LoadedImage {
                source: TextureSource::Clip {
                    origin: Box::new(base.source),
                    origin_path: base.source_path,
                    src_x: *src_x,
                    src_y: *src_y,
                    width: *width,
                    height: *height,
                },
                source_path: None,
                surface: Rc::new(cropped),
                filter: SurfaceFilter::default(),
            })
        }
    }
}

pub(super) fn capture_scene(scene: &Scene, audio: &dyn AudioBackend) -> Result<SavedScene> {
    let mut objects = Vec::with_capacity(scene.objects.len());
    for obj in scene.objects.values() {
        let node = capture_node(obj.node());
        let payload = match obj {
            Object::Rectangle(r) => SavedObjectPayload::Rectangle {
                width: r.surface.width,
                height: r.surface.height,
                argb: r.surface.argb,
                original_argb: r.original_argb,
                tone: r.tone.map(Into::into),
            },
            Object::Texture(t) => SavedObjectPayload::Texture {
                source: capture_image_source(
                    &t.source,
                    t.source_path.as_deref(),
                    t.filter.original.as_deref().unwrap_or(&t.surface),
                )?,
                filter: SavedSurfaceFilter::from_filter(&t.filter),
            },
            Object::Movie(m) => SavedObjectPayload::Movie {
                path: GuestBytes(m.guest_path.clone()),
                looping: m.looping,
                packed_alpha: m.packed_alpha,
                clock: m.clock.into(),
                last_copy: m.last_copy,
                seek_offset_ms: m.seek_offset_ms,
                finished: m.is_finished(),
                filter: SavedSurfaceFilter::from_filter(&m.filter),
            },
            Object::Sound(s) => {
                let (playing, raw_pos) = audio.playback_state(s.sound_id());
                let finished_on_backend = !s.menu_suspended
                    && s.playback == Playback::Playing
                    && (s.backend_playing || audio.tracks_playback())
                    && !playing;
                let (playback, position_ms) = if finished_on_backend {
                    (Playback::Stopped, 0)
                } else {
                    (s.playback, raw_pos)
                };
                SavedObjectPayload::Sound {
                    category: s.category.into(),
                    path: GuestBytes(s.guest_path.clone()),
                    volume: s.volume,
                    pan: s.pan,
                    frequency: s.frequency,
                    loop_points_ms: s.loop_points_ms,
                    playback: playback.into(),
                    looping: s.looping,
                    compulsory_suspend: s.compulsory_suspend,
                    position_ms,
                    volume_action: s.volume_action.map(Into::into),
                    pan_action: s.pan_action.map(Into::into),
                    frequency_action: s.frequency_action.map(Into::into),
                }
            }
            Object::Font(f) => SavedObjectPayload::Font {
                face: GuestBytes(f.face.clone()),
                size: f.size,
                fill_rgb: f.fill_rgb,
                outline_rgb: f.outline_rgb,
                weight: f.weight,
                direction: f.direction,
                glyphs: f
                    .glyphs
                    .iter()
                    .map(|g| SavedFontGlyph {
                        code: g.code,
                        handle: g.handle,
                    })
                    .collect(),
            },
            Object::Text(t) => {
                let (voice_playing, voice_position_ms) = if t.voice_audio_active {
                    let (playing, pos) = audio.playback_state(t.sound_id());
                    (playing || t.voice_menu_suspended, pos)
                } else {
                    (false, 0)
                };
                let source = match &t.source {
                    TextSource::LoadText {
                        frame_name,
                        box_name,
                        text_id,
                        source_file,
                        raw_bytes,
                        value_expansions,
                        file_base_offset,
                        box_w,
                        box_h,
                        x_spacing,
                        y_spacing,
                        initial_style,
                    } => SavedTextSource::LoadText {
                        frame_name: GuestBytes(frame_name.clone()),
                        box_name: GuestBytes(box_name.clone()),
                        text_id: GuestBytes(text_id.clone()),
                        source_file: GuestBytes(source_file.clone()),
                        raw_bytes: GuestBytes(raw_bytes.clone()),
                        value_expansions: value_expansions
                            .iter()
                            .map(|(off, v)| (*off, GuestBytes(v.clone())))
                            .collect(),
                        file_base_offset: *file_base_offset,
                        box_w: *box_w,
                        box_h: *box_h,
                        x_spacing: *x_spacing,
                        y_spacing: *y_spacing,
                        initial_style: SavedFontStyle::from(initial_style),
                    },
                    TextSource::CreateText {
                        raw_bytes,
                        value_expansions,
                        box_w,
                        box_h,
                        auto_w,
                        auto_h,
                        initial_style,
                    } => SavedTextSource::CreateText {
                        raw_bytes: GuestBytes(raw_bytes.clone()),
                        value_expansions: value_expansions
                            .iter()
                            .map(|(off, v)| (*off, GuestBytes(v.clone())))
                            .collect(),
                        box_w: *box_w,
                        box_h: *box_h,
                        auto_w: *auto_w,
                        auto_h: *auto_h,
                        initial_style: SavedFontStyle::from(initial_style),
                    },
                };
                SavedObjectPayload::Text {
                    source: Box::new(source),
                    slot_index: t.slot_index,
                    waiting_state: t.waiting_state,
                    active_inline: t.active_inline,
                    pending_wait_ms: t.pending_wait_ms,
                    interval_override_ms: t.interval_override_ms,
                    last_tick_ms: t.last_tick_ms,
                    revealed_chars: t.revealed_chars,
                    prompt_revealed_chars: Some(t.prompt_revealed_chars),
                    page_last_text_captured: Some(t.page_last_text_captured),
                    auto_timer_armed: t.auto_timer_armed,
                    log_enabled: t.log_enabled,
                    icon_enabled: t.icon_enabled,
                    push_text: t.push_text,
                    finished: t.finished,
                    active_voice: t.active_voice.as_ref().map(|v| SavedTextVoice {
                        name: GuestBytes(v.name.clone()),
                        class: GuestBytes(v.class.clone()),
                        src: GuestBytes(v.src.clone()),
                        should_play: v.should_play,
                    }),
                    voice_playing,
                    voice_position_ms,
                    slot_read_checked: t.slot_read_checked,
                    slot_header_applied: t.slot_header_applied,
                    filter: SavedSurfaceFilter {
                        tone: t.tone.map(Into::into),
                        shade: t.shade.map(Into::into),
                        shade_first: t.shade_first,
                        ops: t.filter_ops.iter().copied().map(Into::into).collect(),
                    },
                    filter_op_slots: if t.filter_op_slots.iter().any(|&s| s != t.slot_index) {
                        t.filter_op_slots.clone()
                    } else {
                        Vec::new()
                    },
                }
            }
            Object::Image { image, .. } => SavedObjectPayload::Image {
                source: capture_image_source(
                    &image.source,
                    image.source_path.as_deref(),
                    image.filter.original.as_deref().unwrap_or(&image.surface),
                )?,
                filter: SavedSurfaceFilter::from_filter(&image.filter),
            },
            Object::Mask {
                image,
                inherit_position,
                ..
            } => SavedObjectPayload::Mask {
                source: capture_image_source(
                    &image.source,
                    image.source_path.as_deref(),
                    image.filter.original.as_deref().unwrap_or(&image.surface),
                )?,
                inherit_position: *inherit_position,
                filter: SavedSurfaceFilter::from_filter(&image.filter),
            },
            Object::Choice { state, .. } => SavedObjectPayload::Choice {
                state: GuestBytes(state.to_vec()),
            },
            Object::Window(w) => SavedObjectPayload::Window {
                width: w.width,
                height: w.height,
                inherit_transform: w.inherit_transform,
            },
            Object::Group(_) => SavedObjectPayload::Group,
            Object::Process {
                function, active, ..
            } => SavedObjectPayload::Process {
                function: GuestBytes(function.clone()),
                active: *active,
            },
            Object::Cube(cube) => {
                let mut faces = Vec::with_capacity(6);
                for face in &cube.faces {
                    faces.push(SavedCubeFace {
                        source: capture_image_source(
                            &face.source,
                            face.source_path.as_deref(),
                            face.filter.original.as_deref().unwrap_or(&face.surface),
                        )?,
                        filter: SavedSurfaceFilter::from_filter(&face.filter),
                    });
                }
                SavedObjectPayload::Cube {
                    faces,
                    fov_deg: cube.fov_deg,
                    scale: cube.scale,
                }
            }
            Object::Camera(cam) => SavedObjectPayload::Camera {
                orig_z: Some(cam.orig_z),
            },
            Object::Effect(lens) => SavedObjectPayload::Effect {
                width: lens.width,
                height: lens.height,
                curvature: lens.curvature,
                distance: lens.distance,
            },
            Object::Scrollbar(bar) => SavedObjectPayload::Scrollbar {
                source: capture_image_source(
                    &bar.source,
                    bar.source_path.as_deref(),
                    &bar.surface,
                )?,
                orientation: match bar.orientation {
                    ScrollbarOrientation::Horizontal => SavedScrollbarOrientation::Horizontal,
                    ScrollbarOrientation::Vertical => SavedScrollbarOrientation::Vertical,
                },
                x1: bar.x1,
                y1: bar.y1,
                x2: bar.x2,
                y2: bar.y2,
                position: bar.position,
                enabled: bar.enabled,
                bound_backlog: bar.bound_backlog.map(|id| id.0),
            },
            Object::Backlog(bv) => SavedObjectPayload::Backlog {
                layout: SavedBacklogLayout {
                    row_max: bv.layout.row_max,
                    voice_icon_x: bv.layout.voice_icon_x,
                    position_x: bv.layout.position_x,
                    position_y: bv.layout.position_y,
                    row_interval: bv.layout.row_interval,
                    character_width: bv.layout.character_width,
                },
                font_style: SavedFontStyle::from(&bv.font_style),
            },
        };
        objects.push(SavedObject { node, payload });
    }

    let mut links: Vec<SavedLink> = scene
        .links
        .iter()
        .map(|((from, direction), to)| SavedLink {
            from: from.0,
            direction: GuestBytes(direction.clone()),
            to: to.0,
        })
        .collect();
    links.sort_by(|a, b| (a.from, &a.direction, a.to).cmp(&(b.from, &b.direction, b.to)));

    let mut transitions: Vec<SavedTransition> = Vec::with_capacity(scene.transitions.len());
    for (&id, t) in &scene.transitions {
        transitions.push(SavedTransition {
            target_id: id.0,
            source: capture_image_source(&t.source, t.source_path.as_deref(), &t.image)?,
            time: t.time.into(),
            edge: t.edge,
            from: t.from,
            to: t.to,
        });
    }
    transitions.sort_by_key(|t| t.target_id);

    Ok(SavedScene {
        now: scene.now,
        action_now: Some(scene.action_now),
        action_frac: scene.action_frac,
        last_order: scene.last_order,
        last_glyph_handle: scene.last_glyph_handle,
        focus: scene.focus.map(|id| id.0),
        links,
        transitions,
        objects,
        active_font: Some(SavedFontStyle::from(&scene.active_font)),
        text_icon: scene.text_icon.map(|ic| SavedTextIcon {
            owner: ic.owner.0,
            kind: ic.kind,
            x: ic.x,
            y: ic.y,
            started_at: ic.started_at,
        }),
        foreground_movie: scene
            .foreground_movie
            .as_ref()
            .map(|fg| SavedForegroundMovie {
                path: GuestBytes(fg.guest_path.clone()),
                allow_interrupt: fg.allow_interrupt,
                saved_skip: fg.saved_skip,
                started_at: fg.started_at(),
                last_copy: fg.last_copy(),
                finished: fg.is_finished(),
            }),
        video_capture: scene
            .video_capture
            .as_ref()
            .map(|v| capture_image_source(&TextureSource::Video, None, v))
            .transpose()?,
    })
}

pub(super) fn restore_scene(
    saved: &SavedScene,
    vfs: Arc<Vfs>,
    config: &SystemConfig,
    font_engine: Rc<RefCell<FontEngine>>,
) -> Result<Scene> {
    let mut scene = Scene::with_config_and_fonts(Arc::clone(&vfs), config.clone(), font_engine);
    let action_now = saved.action_now.unwrap_or(saved.now);
    let action_frac = if saved.action_frac.is_finite() {
        saved.action_frac.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut objects = BTreeMap::new();
    let mut managers: HashMap<u64, ManagerIndex> = HashMap::new();
    let mut max_order = saved.last_order;
    let mut max_glyph = saved.last_glyph_handle;

    for entry in &saved.objects {
        let id = ObjectId(entry.node.id);
        ensure!(id.0 > 0, "snapshot object has zero ObjectId");
        ensure!(
            !objects.contains_key(&id),
            "duplicate snapshot ObjectId {}",
            id.0
        );
        max_order = max_order.max(id.0);

        let object = match &entry.payload {
            SavedObjectPayload::Rectangle {
                width,
                height,
                argb,
                original_argb,
                tone,
            } => {
                ensure!(*width > 0 && *height > 0, "invalid saved rectangle size");
                Object::Rectangle(ColorRect {
                    node: restore_node(&entry.node, SceneKind::Rectangle, true, action_now)?,
                    surface: SolidSurface {
                        width: *width,
                        height: *height,
                        argb: *argb,
                    },
                    original_argb: *original_argb,
                    tone: tone.map(Into::into),
                })
            }
            SavedObjectPayload::Texture { source, filter } => {
                let image = restore_image_source(source, &vfs)?;
                let mut tex = Texture {
                    node: restore_node(&entry.node, SceneKind::Texture, true, action_now)?,
                    source: image.source,
                    source_path: image.source_path,
                    surface: image.surface,
                    filter: SurfaceFilter::default(),
                };
                filter.apply_to_texture(&mut tex)?;
                Object::Texture(tex)
            }
            SavedObjectPayload::Movie {
                path,
                looping,
                packed_alpha,
                clock,
                last_copy,
                seek_offset_ms,
                finished,
                filter,
            } => {
                ensure!(
                    *last_copy <= saved.now,
                    "snapshot movie last_copy ({last_copy}) exceeds scene time {}",
                    saved.now
                );
                if let SavedMovieClock::Playing { started_at } = clock {
                    ensure!(
                        *started_at <= saved.now,
                        "snapshot movie started_at ({started_at}) exceeds scene time {}",
                        saved.now
                    );
                }
                let file = vfs
                    .find_loose(&path.0)?
                    .with_context(|| format!("missing movie asset {}", display_bytes(&path.0)))?;
                let decoder = MovieDecoder::open(&file, *packed_alpha)?
                    .with_context(|| format!("unrecognized movie {}", file.display()))?;
                let mut movie = Movie::from_restored(
                    restore_node(&entry.node, SceneKind::Movie, true, action_now)?,
                    path.0.clone(),
                    *packed_alpha,
                    decoder,
                    *looping,
                    (*clock).into(),
                    *last_copy,
                    *seek_offset_ms,
                    *finished,
                    saved.now,
                )?;
                filter.apply_to_movie(&mut movie)?;
                Object::Movie(Box::new(movie))
            }
            SavedObjectPayload::Sound {
                category,
                path,
                volume,
                pan,
                frequency,
                loop_points_ms,
                playback,
                looping,
                compulsory_suspend,
                position_ms,
                volume_action,
                pan_action,
                frequency_action,
            } => {
                let cat = Category::from(*category);
                let asset = if cat == Category::Silent {
                    None
                } else {
                    Some(find_asset(&vfs, &path.0)?.with_context(|| {
                        format!("missing sound asset {}", display_bytes(&path.0))
                    })?)
                };
                Object::Sound(crate::scene::Sound {
                    node: restore_node(&entry.node, SceneKind::Sound, true, action_now)?,
                    sound_id: SoundId::next(),
                    category: cat,
                    guest_path: path.0.clone(),
                    asset,
                    volume: *volume,
                    pan: (*pan).clamp(-1000, 1000),
                    frequency: (*frequency).max(1),
                    loop_points_ms: *loop_points_ms,
                    playback: (*playback).into(),
                    backend_playing: false,
                    menu_suspended: false,
                    looping: *looping,
                    compulsory_suspend: *compulsory_suspend,
                    restored_position_ms: *position_ms,
                    volume_action: volume_action
                        .as_ref()
                        .map(|t| validate_tween1(t, action_now))
                        .transpose()?,
                    pan_action: pan_action
                        .as_ref()
                        .map(|t| validate_tween1(t, action_now))
                        .transpose()?,
                    frequency_action: frequency_action
                        .as_ref()
                        .map(|t| validate_tween1(t, action_now))
                        .transpose()?,
                })
            }
            SavedObjectPayload::Font {
                face,
                size,
                fill_rgb,
                outline_rgb,
                weight,
                direction,
                glyphs,
            } => {
                let restored_glyphs: Vec<FontGlyph> = glyphs
                    .iter()
                    .map(|g| {
                        max_glyph = max_glyph.max(g.handle);
                        FontGlyph {
                            code: g.code,
                            handle: g.handle,
                        }
                    })
                    .collect();
                Object::Font(Font {
                    node: restore_node(&entry.node, SceneKind::Font, true, action_now)?,
                    face: face.0.clone(),
                    size: *size,
                    fill_rgb: *fill_rgb,
                    outline_rgb: *outline_rgb,
                    weight: *weight,
                    direction: *direction,
                    glyphs: restored_glyphs,
                })
            }
            SavedObjectPayload::Text {
                source,
                slot_index,
                waiting_state,
                active_inline,
                pending_wait_ms,
                interval_override_ms,
                last_tick_ms,
                revealed_chars,
                prompt_revealed_chars,
                page_last_text_captured,
                auto_timer_armed,
                log_enabled,
                icon_enabled,
                push_text,
                finished,
                active_voice,
                voice_playing,
                voice_position_ms,
                slot_read_checked,
                slot_header_applied,
                filter,
                filter_op_slots,
            } => {
                let (restored_source, layout, surf_w, surf_h) = match source.as_ref() {
                    SavedTextSource::LoadText {
                        frame_name,
                        box_name,
                        text_id,
                        source_file,
                        raw_bytes,
                        value_expansions,
                        file_base_offset,
                        box_w,
                        box_h,
                        x_spacing,
                        y_spacing,
                        initial_style,
                    } => {
                        let style = FontStyle::from(initial_style);
                        let exps: Vec<(usize, Vec<u8>)> = value_expansions
                            .iter()
                            .map(|(off, v)| (*off, v.0.clone()))
                            .collect();
                        let layout = {
                            let mut engine = scene.font_engine.borrow_mut();
                            layout_text(
                                &raw_bytes.0,
                                &exps,
                                *file_base_offset,
                                *box_w,
                                *box_h,
                                *x_spacing,
                                *y_spacing,
                                &style,
                                true,
                                &scene.config,
                                &mut engine,
                            )
                        };
                        let (sw, sh) = load_text_surface_size(&layout, *box_w, *box_h);
                        (
                            TextSource::LoadText {
                                frame_name: frame_name.0.clone(),
                                box_name: box_name.0.clone(),
                                text_id: text_id.0.clone(),
                                source_file: source_file.0.clone(),
                                raw_bytes: raw_bytes.0.clone(),
                                value_expansions: exps,
                                file_base_offset: *file_base_offset,
                                box_w: *box_w,
                                box_h: *box_h,
                                x_spacing: *x_spacing,
                                y_spacing: *y_spacing,
                                initial_style: style,
                            },
                            layout,
                            sw,
                            sh,
                        )
                    }
                    SavedTextSource::CreateText {
                        raw_bytes,
                        value_expansions,
                        box_w,
                        box_h,
                        auto_w,
                        auto_h,
                        initial_style,
                    } => {
                        let style = FontStyle::from(initial_style);
                        let exps: Vec<(usize, Vec<u8>)> = value_expansions
                            .iter()
                            .map(|(off, v)| (*off, v.0.clone()))
                            .collect();
                        let (layout, sw, sh) = {
                            let mut engine = scene.font_engine.borrow_mut();
                            layout_create_text(
                                &raw_bytes.0,
                                &exps,
                                *box_w,
                                *box_h,
                                *auto_w,
                                *auto_h,
                                &style,
                                &scene.config,
                                &mut engine,
                            )
                        };
                        (
                            TextSource::CreateText {
                                raw_bytes: raw_bytes.0.clone(),
                                value_expansions: exps,
                                box_w: sw,
                                box_h: sh,
                                auto_w: *auto_w,
                                auto_h: *auto_h,
                                initial_style: style,
                            },
                            layout,
                            sw,
                            sh,
                        )
                    }
                };
                let restored_filter = filter.to_surface_filter()?;
                let clamped_slot = (*slot_index)
                    .min(crate::scene::text::MAX_TEXT_SLOTS)
                    .min(layout.slots.len());
                let restored_filter_op_slots = if filter_op_slots.is_empty() {
                    vec![clamped_slot; restored_filter.ops.len()]
                } else {
                    ensure!(
                        filter_op_slots.len() == restored_filter.ops.len(),
                        "snapshot text filter_op_slots length ({}) does not match filter ops ({})",
                        filter_op_slots.len(),
                        restored_filter.ops.len()
                    );
                    ensure!(
                        filter_op_slots.windows(2).all(|w| w[0] <= w[1])
                            && filter_op_slots.iter().all(|&s| s <= clamped_slot),
                        "snapshot text filter_op_slots must be non-decreasing and within slot_index ({clamped_slot})"
                    );
                    filter_op_slots.clone()
                };
                let surface = allocate_text_surface(surf_w, surf_h)?;
                let mut text = Text {
                    node: restore_node(&entry.node, SceneKind::Text, true, action_now)?,
                    sound_id: SoundId::next(),
                    source: restored_source,
                    source_slot: None,
                    surface,
                    slots: layout.slots,
                    slot_index: clamped_slot,
                    glyph_count: layout.glyph_count,
                    waiting_state: *waiting_state,
                    active_inline: *active_inline,
                    pending_wait_ms: *pending_wait_ms,
                    interval_override_ms: *interval_override_ms,
                    reveal_accum_ms: 0.0,
                    last_tick_ms: (*last_tick_ms).min(saved.now),
                    revealed_chars: *revealed_chars,
                    prompt_revealed_chars: prompt_revealed_chars.unwrap_or(*revealed_chars),
                    auto_timer_armed: *auto_timer_armed,
                    last_glyph_pos: (0, 0),
                    log_enabled: *log_enabled,
                    icon_enabled: *icon_enabled,
                    push_text: *push_text,
                    flush_requested: false,
                    advance_requested: false,
                    finished: *finished,
                    active_voice: active_voice.as_ref().map(|v| TextVoice {
                        name: v.name.0.clone(),
                        class: v.class.0.clone(),
                        src: v.src.0.clone(),
                        should_play: v.should_play,
                    }),
                    voice_audio_active: false,
                    voice_menu_suspended: false,
                    page_last_text_captured: page_last_text_captured
                        .unwrap_or_else(|| prompt_revealed_chars.unwrap_or(*revealed_chars) > 0),
                    restored_voice_pos_ms: *voice_position_ms,
                    restored_voice_playing: *voice_playing,
                    slot_read_checked: *slot_read_checked,
                    slot_header_applied: *slot_header_applied,
                    original_surface: None,
                    tone: restored_filter.tone,
                    shade: restored_filter.shade,
                    shade_first: restored_filter.shade_first,
                    filter_ops: restored_filter.ops,
                    filter_op_slots: restored_filter_op_slots,
                };
                text.rebuild_surface_up_to_slot();
                Object::Text(Box::new(text))
            }
            SavedObjectPayload::Image { source, filter } => {
                let mut image = restore_image_source(source, &vfs)?;
                filter.apply_to_loaded(&mut image)?;
                Object::Image {
                    node: restore_node(&entry.node, SceneKind::Image, true, action_now)?,
                    image,
                }
            }
            SavedObjectPayload::Mask {
                source,
                inherit_position,
                filter,
            } => {
                let mut image = restore_image_source(source, &vfs)?;
                filter.apply_to_loaded(&mut image)?;
                Object::Mask {
                    node: restore_node(
                        &entry.node,
                        SceneKind::Mask,
                        *inherit_position,
                        action_now,
                    )?,
                    image,
                    inherit_position: *inherit_position,
                }
            }
            SavedObjectPayload::Choice { state } => {
                let &static_state = CHOICE_STATES
                    .iter()
                    .find(|&&s| s == state.0.as_slice())
                    .with_context(|| {
                        format!("invalid saved choice state {:?}", display_bytes(&state.0))
                    })?;
                Object::Choice {
                    node: restore_node(&entry.node, SceneKind::Choice, false, action_now)?,
                    state: static_state,
                }
            }
            SavedObjectPayload::Window {
                width,
                height,
                inherit_transform,
            } => {
                ensure!(*width >= 0 && *height >= 0, "invalid saved window size");
                Object::Window(Window {
                    node: restore_node(
                        &entry.node,
                        SceneKind::Window,
                        *inherit_transform,
                        action_now,
                    )?,
                    width: *width,
                    height: *height,
                    inherit_transform: *inherit_transform,
                })
            }
            SavedObjectPayload::Group => Object::Group(restore_node(
                &entry.node,
                SceneKind::Group,
                false,
                action_now,
            )?),
            SavedObjectPayload::Process { function, active } => Object::Process {
                node: restore_node(&entry.node, SceneKind::Process, true, action_now)?,
                function: function.0.clone(),
                active: *active,
            },
            SavedObjectPayload::Cube {
                faces,
                fov_deg,
                scale,
            } => {
                ensure!(
                    faces.len() == 6,
                    "snapshot cube must have 6 faces, got {}",
                    faces.len()
                );
                let mut restored_faces = Vec::with_capacity(6);
                for f in faces {
                    let mut img = restore_image_source(&f.source, &vfs)?;
                    ensure!(
                        img.surface.width > 0 && img.surface.width == img.surface.height,
                        "snapshot cube face must be square"
                    );
                    if let Some(first) = restored_faces.first() {
                        let first: &LoadedImage = first;
                        ensure!(
                            img.surface.width == first.surface.width,
                            "snapshot cube faces must share dimensions"
                        );
                    }
                    f.filter.apply_to_loaded(&mut img)?;
                    restored_faces.push(img);
                }
                let arr: [LoadedImage; 6] = restored_faces.try_into().ok().expect("6 cube faces");
                let mut cube = Cube::new(
                    restore_node(&entry.node, SceneKind::Cube, true, action_now)?,
                    arr,
                );
                cube.fov_deg = *fov_deg;
                cube.scale = *scale;
                Object::Cube(Box::new(cube))
            }
            SavedObjectPayload::Camera { orig_z } => {
                let node = restore_node(&entry.node, SceneKind::Camera, false, action_now)?;
                let orig_z = orig_z.unwrap_or(node.z);
                Object::Camera(Camera::with_orig_z(node, orig_z))
            }
            SavedObjectPayload::Effect {
                width,
                height,
                curvature,
                distance,
            } => {
                ensure!(
                    *width > 0
                        && *width == *height
                        && *width <= MAX_INLINE_IMAGE_DIM as u32
                        && curvature.is_finite()
                        && distance.is_finite(),
                    "invalid snapshot lens effect parameters"
                );
                Object::Effect(Box::new(LensEffect::new(
                    restore_node(&entry.node, SceneKind::Effect, true, action_now)?,
                    *width,
                    *curvature,
                    *distance,
                )))
            }
            SavedObjectPayload::Scrollbar {
                source,
                orientation,
                x1,
                y1,
                x2,
                y2,
                position,
                enabled,
                bound_backlog,
            } => {
                let image = restore_image_source(source, &vfs)?;
                let points = bresenham_points(*x1, *y1, *x2, *y2);
                let extent = points.len().saturating_sub(1);
                let clamped_pos = (*position).min(extent);
                let node = restore_node(&entry.node, SceneKind::Scrollbar, true, action_now)?;
                Object::Scrollbar(Box::new(Scrollbar {
                    node,
                    source: image.source,
                    source_path: image.source_path,
                    surface: image.surface,
                    orientation: match orientation {
                        SavedScrollbarOrientation::Horizontal => ScrollbarOrientation::Horizontal,
                        SavedScrollbarOrientation::Vertical => ScrollbarOrientation::Vertical,
                    },
                    x1: *x1,
                    y1: *y1,
                    x2: *x2,
                    y2: *y2,
                    points,
                    position: clamped_pos,
                    enabled: *enabled,
                    bound_backlog: bound_backlog.map(ObjectId),
                }))
            }
            SavedObjectPayload::Backlog { layout, font_style } => {
                let node = restore_node(&entry.node, SceneKind::Backlog, true, action_now)?;
                let surface = ImageSurface::allocate(
                    crate::render::FRAME_WIDTH as i32,
                    crate::render::FRAME_HEIGHT as i32,
                    i64::from(crate::render::FRAME_WIDTH),
                    true,
                )?;
                Object::Backlog(Box::new(BacklogView {
                    node,
                    layout: BacklogLayout {
                        row_max: layout.row_max.clamp(1, 17),
                        voice_icon_x: layout.voice_icon_x,
                        position_x: layout.position_x,
                        position_y: layout.position_y,
                        row_interval: layout.row_interval,
                        character_width: layout.character_width,
                    },
                    font_style: FontStyle::from(font_style),
                    surface,
                    visible_voices: Vec::new(),
                    visible_row_count: 0,
                    hovered_row: None,
                    pressed_row: None,
                    replay_sound_id: None,
                    replay_suspended: false,
                }))
            }
        };

        if let Some(chip) = object.node().chip {
            let dims = match &object {
                Object::Texture(t) => Some((t.surface.width, t.surface.height)),
                Object::Movie(m) => Some((m.surface().width, m.surface().height)),
                Object::Text(t) => Some((t.surface.width, t.surface.height)),
                Object::Rectangle(r) => Some((r.surface.width, r.surface.height)),
                Object::Scrollbar(bar) => Some((bar.surface.width, bar.surface.height)),
                Object::Backlog(bv) => Some((bv.surface.width, bv.surface.height)),
                _ => None,
            };
            if let Some((sw, sh)) = dims {
                ensure!(
                    i64::from(chip.x) + i64::from(chip.width) <= i64::from(sw)
                        && i64::from(chip.y) + i64::from(chip.height) <= i64::from(sh),
                    "snapshot chip rect ({}, {}, {}, {}) exceeds surface bounds ({sw}x{sh})",
                    chip.x,
                    chip.y,
                    chip.width,
                    chip.height
                );
            }
        }

        let index = managers.entry(entry.node.manager).or_default();
        if entry.node.parent.is_none() {
            index.roots.push(id);
        }
        let replaced = index.by_path.insert(entry.node.name.0.clone(), id);
        ensure!(
            replaced.is_none(),
            "duplicate snapshot object path {:?} in manager {}",
            display_bytes(&entry.node.name.0),
            entry.node.manager
        );
        objects.insert(id, object);
    }

    let object_count = objects.len();
    for obj in objects.values() {
        let node = obj.node();
        if let Some(pid) = node.parent {
            let parent = objects.get(&pid).with_context(|| {
                format!(
                    "snapshot object {} references missing parent {}",
                    node.id.0, pid.0
                )
            })?;
            ensure!(
                parent.node().manager == node.manager,
                "snapshot object {} manager {} does not match parent {} manager {}",
                node.id.0,
                node.manager,
                pid.0,
                parent.node().manager
            );
            ensure!(
                parent.node().children.contains(&node.id),
                "snapshot parent {} does not list child {}",
                pid.0,
                node.id.0
            );
            let mut ancestor = Some(pid);
            let mut depth = 0usize;
            while let Some(cur) = ancestor {
                depth += 1;
                ensure!(
                    cur != node.id && depth <= object_count,
                    "snapshot object {} has cyclic parent chain",
                    node.id.0
                );
                ancestor = objects.get(&cur).and_then(|o| o.node().parent);
            }
        }
        let mut seen_children = HashSet::with_capacity(node.children.len());
        for &cid in &node.children {
            ensure!(
                seen_children.insert(cid),
                "snapshot object {} lists duplicate child {}",
                node.id.0,
                cid.0
            );
            let child = objects.get(&cid).with_context(|| {
                format!(
                    "snapshot object {} references missing child {}",
                    node.id.0, cid.0
                )
            })?;
            ensure!(
                child.node().parent == Some(node.id),
                "snapshot child {} does not reference parent {}",
                cid.0,
                node.id.0
            );
            ensure!(
                child.node().manager == node.manager,
                "snapshot child {} manager {} does not match parent {} manager {}",
                cid.0,
                child.node().manager,
                node.id.0,
                node.manager
            );
        }
    }

    for obj in objects.values() {
        if let Object::Scrollbar(bar) = obj {
            if let Some(bv_id) = bar.bound_backlog {
                ensure!(
                    matches!(objects.get(&bv_id), Some(Object::Backlog(_))),
                    "snapshot scrollbar {} bound_backlog {} does not reference a Backlog object",
                    bar.node.id.0,
                    bv_id.0
                );
            }
        }
    }

    let focus = saved.focus.map(ObjectId);
    if let Some(fid) = focus {
        ensure!(
            matches!(
                objects.get(&fid),
                Some(Object::Choice { .. } | Object::Scrollbar(_))
            ),
            "snapshot focus {} does not reference an interactive Choice or Scrollbar object",
            fid.0
        );
    }

    let mut links = HashMap::with_capacity(saved.links.len());
    for link in &saved.links {
        let from = ObjectId(link.from);
        let to = ObjectId(link.to);
        ensure!(
            objects.contains_key(&from) && objects.contains_key(&to),
            "snapshot focus link ({} -> {}) references missing object",
            from.0,
            to.0
        );
        links.insert((from, link.direction.0.clone()), to);
    }

    let mut transitions = HashMap::with_capacity(saved.transitions.len());
    for t in &saved.transitions {
        let id = ObjectId(t.target_id);
        let target = objects
            .get(&id)
            .with_context(|| format!("snapshot transition references missing object {}", id.0))?;
        ensure!(
            target.node().drawable(),
            "snapshot transition references non-drawable object {}",
            id.0
        );
        ensure!(
            (0..=1000).contains(&t.from)
                && (0..=1000).contains(&t.to)
                && (0..=1000).contains(&t.edge),
            "invalid snapshot transition range (from={}, to={}, edge={})",
            t.from,
            t.to,
            t.edge
        );
        let time = validate_tween1(&t.time, action_now)?;
        let image = restore_image_source(&t.source, &vfs)?;
        transitions.insert(
            id,
            Transition {
                source: image.source,
                source_path: image.source_path,
                image: image.surface,
                time,
                edge: t.edge,
                from: t.from,
                to: t.to,
            },
        );
    }

    scene.objects = objects;
    scene.managers = managers;
    scene.last_order = max_order;
    scene.last_glyph_handle = max_glyph;
    scene.now = saved.now;
    scene.action_now = action_now;
    scene.action_frac = action_frac;
    scene.focus = focus;
    scene.links = links;
    scene.transitions = transitions;
    if let Some(font) = &saved.active_font {
        scene.active_font = FontStyle::from(font);
    }
    if let Some(ic) = saved.text_icon {
        let owner = ObjectId(ic.owner);
        if matches!(scene.objects.get(&owner), Some(Object::Text(_))) {
            scene.text_icon = Some(ActiveTextIcon {
                owner,
                kind: ic.kind,
                x: ic.x,
                y: ic.y,
                started_at: ic.started_at,
            });
        }
    }
    if let Some(fg) = &saved.foreground_movie {
        ensure!(
            fg.started_at <= saved.now && fg.last_copy <= saved.now,
            "snapshot foreground movie timestamps exceed scene time {}",
            saved.now
        );
        let file = vfs.find_loose(&fg.path.0)?.with_context(|| {
            format!(
                "missing foreground movie asset {:?}",
                display_bytes(&fg.path.0)
            )
        })?;
        scene.foreground_movie = Some(ForegroundMovie::from_restored(
            &file,
            fg.path.0.clone(),
            fg.allow_interrupt,
            fg.saved_skip,
            fg.started_at,
            fg.last_copy,
            fg.finished,
            saved.now,
        )?);
    }
    if let Some(video) = &saved.video_capture {
        let loaded = restore_image_source(video, &vfs)?;
        scene.video_capture = Some(loaded.surface);
    }
    Ok(scene)
}
