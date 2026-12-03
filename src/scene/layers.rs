use super::effects::DrawEffectState;
use super::node::LazySpans;
use super::{Kind, Node, Object, ObjectId, Scene};
use crate::image::ImageSurface;
use crate::render::{
    apply_wave_offsets, build_quad_spans, build_triangle_spans, BlendMode, CameraParams, Layer,
    Mask, QuadTransform, Rect, SpanSource, Surface, Transition, FRAME_HEIGHT, FRAME_WIDTH,
};

impl Scene {
    pub(super) fn ancestor_camera(&self, node: &Node) -> Option<CameraParams> {
        let mut cursor = node.parent;
        while let Some(id) = cursor {
            let obj = self.objects.get(&id)?;
            if let Object::Camera(cam) = obj {
                return Some(CameraParams {
                    x: cam.node.x,
                    y: cam.node.y,
                    z: cam.node.z,
                    rot_deg: cam.node.rotation,
                });
            }
            cursor = obj.node().parent;
        }
        None
    }

    /// Invalidate cached scanline spans for `root` and all of its descendants (e.g. when a camera moves).
    pub(crate) fn invalidate_subtree_spans(&mut self, root: ObjectId) {
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if let Some(node) = self.node_mut(id) {
                node.invalidate_spans();
                stack.extend_from_slice(&node.children);
            }
        }
    }

    /// Lazily compute scanline span tables (`0x470EB0`, `Wave`, `Split`, and `Blur` trails)
    /// for a single visible sprite on demand during `Scene::layers()`.
    fn compute_node_spans(&self, obj: &Object) -> LazySpans {
        let node = obj.node();
        let Some((full_w, full_h)) = (match obj {
            Object::Texture(t) => Some((t.surface.width, t.surface.height)),
            Object::Movie(m) => Some((m.surface().width, m.surface().height)),
            Object::Text(t) => Some((t.surface.width, t.surface.height)),
            Object::Rectangle(r) => Some((r.surface.width, r.surface.height)),
            Object::Scrollbar(bar) => Some((bar.surface.width, bar.surface.height)),
            Object::Backlog(bv) => Some((bv.surface.width, bv.surface.height)),
            _ => None,
        }) else {
            return LazySpans::default();
        };
        let (u0, v0, w, h) = match node.chip {
            Some(chip) => (chip.x, chip.y, chip.width as i32, chip.height as i32),
            None => (0, 0, full_w, full_h),
        };
        if w <= 0 || h <= 0 {
            return LazySpans::default();
        }
        let camera = self.ancestor_camera(node);
        let action_now = self.action_now;
        let uv_rect = (u0, v0, u0 + w - 1, v0 + h - 1);
        let pivot = node.pivot.unwrap_or((w >> 1, h >> 1));
        let shake = node.shake_offset();
        let pos = (
            node.x.saturating_add(shake[0]),
            node.y.saturating_add(shake[1]),
        );

        let main = match &node.draw_effect {
            Some(DrawEffectState::Split(split)) => {
                let mut tables = Vec::with_capacity(split.shards.len());
                for shard in &split.shards {
                    let local_xy = shard.local_xy.map(|p| [f64::from(p[0]), f64::from(p[1])]);
                    let uv_xy = shard
                        .uv
                        .map(|uv| [i32::from(uv[0]) + u0, i32::from(uv[1]) + v0]);
                    let shard_pos = (
                        pos.0.saturating_add(shard.offset[0]),
                        pos.1.saturating_add(shard.offset[1]),
                    );
                    let rot = [
                        f64::from(shard.rot_deg[0]),
                        0.0,
                        f64::from(shard.rot_deg[1]),
                    ];
                    let table = build_triangle_spans(
                        local_xy,
                        uv_xy,
                        (0, 0),
                        shard_pos,
                        node.zoom,
                        rot,
                        camera,
                        w,
                    );
                    if !table.rows.is_empty() {
                        tables.push(table);
                    }
                }
                tables
            }
            Some(DrawEffectState::Wave(wave)) => {
                let mut table = build_quad_spans(&QuadTransform {
                    width: w,
                    height: h,
                    pivot,
                    corners_mode: node.corners_mode,
                    pos,
                    z_offset: node.camera_z_offset,
                    scale: node.zoom,
                    rot_deg: node.rotation,
                    uv_rect,
                    camera,
                });
                if !table.rows.is_empty() {
                    // Native `0x425804` / `0x425ADA`: wave table spans `surface_height`
                    // and each scanline indexes by `span.v0 >> 16`.
                    let wave_rows = wave.row_offsets(full_h.max(1) as usize);
                    apply_wave_offsets(&mut table, &wave_rows);
                    vec![table]
                } else {
                    Vec::new()
                }
            }
            None => {
                let is_scaled_image =
                    node.kind != Kind::Rectangle && (node.zoom[0] != 1000 || node.zoom[1] != 1000);
                if node.is_rotated() || camera.is_some() || is_scaled_image {
                    let table = build_quad_spans(&QuadTransform {
                        width: w,
                        height: h,
                        pivot,
                        corners_mode: node.corners_mode,
                        pos,
                        z_offset: node.camera_z_offset,
                        scale: node.zoom,
                        rot_deg: node.rotation,
                        uv_rect,
                        camera,
                    });
                    if !table.rows.is_empty() {
                        vec![table]
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            }
        };

        let trails = if let Some(blur) = &node.blur {
            if blur.is_trailing(node, action_now) {
                let mut out = Vec::with_capacity(usize::from(blur.samples));
                for i in 0..usize::from(blur.samples) {
                    let sample_t =
                        action_now.saturating_sub(u64::from(i as u8 + 1) * blur.delay_ms);
                    let pose = blur.sample_pose(node, sample_t);
                    let pose_rotated = pose.rot_int != [0, 0, 0]
                        || pose.rotation[0] != 0.0
                        || pose.rotation[1] != 0.0
                        || pose.rotation[2] != 0.0;
                    let pose_scaled = node.kind != Kind::Rectangle
                        && (pose.zoom[0] != 1000 || pose.zoom[1] != 1000);
                    if pose_rotated || camera.is_some() || pose_scaled {
                        let table = build_quad_spans(&QuadTransform {
                            width: w,
                            height: h,
                            pivot,
                            corners_mode: node.corners_mode,
                            pos: (
                                pose.x.saturating_add(shake[0]),
                                pose.y.saturating_add(shake[1]),
                            ),
                            z_offset: node.camera_z_offset,
                            scale: pose.zoom,
                            rot_deg: pose.rotation,
                            uv_rect,
                            camera,
                        });
                        out.push(Some(table));
                    } else {
                        out.push(None);
                    }
                }
                out
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        LazySpans { main, trails }
    }

    fn source_of(obj: &Object) -> Option<(Surface<'_>, SpanSource<'_>, i32, i32, bool)> {
        let chip = obj.node().chip;
        match obj {
            Object::Texture(tex) => {
                let image = &tex.surface;
                Some(bgra_source(image, chip))
            }
            Object::Movie(movie) => {
                let image = movie.surface();
                Some(bgra_source(image, chip))
            }
            Object::Text(text) => {
                let image = &text.surface;
                Some(bgra_source(image, chip))
            }
            Object::Scrollbar(bar) => {
                let image = &bar.surface;
                Some(bgra_source(image, chip))
            }
            Object::Backlog(bv) => {
                let image = &bv.surface;
                Some(bgra_source(image, chip))
            }
            Object::Rectangle(rect) => {
                let fill = &rect.surface;
                let (w, h) = match chip {
                    Some(c) => (c.width as i32, c.height as i32),
                    None => (fill.width, fill.height),
                };
                Some((
                    Surface::Solid(fill.argb),
                    SpanSource::Solid(fill.argb),
                    w,
                    h,
                    fill.argb >> 24 < 255,
                ))
            }
            _ => None,
        }
    }

    pub(super) fn window_clip_of(&self, node: &Node) -> Option<Rect> {
        let mut cursor = node.parent;
        let mut clip: Option<(i32, i32, i32, i32)> = None;
        while let Some(id) = cursor {
            let obj = self.objects.get(&id)?;
            if let Object::Window(win) = obj {
                let x0 = win.x.clamp(0, FRAME_WIDTH as i32);
                let y0 = win.y.clamp(0, FRAME_HEIGHT as i32);
                let x1 = win.x.saturating_add(win.width).clamp(0, FRAME_WIDTH as i32);
                let y1 = win
                    .y
                    .saturating_add(win.height)
                    .clamp(0, FRAME_HEIGHT as i32);
                clip = Some(match clip {
                    Some((cx0, cy0, cx1, cy1)) => {
                        (cx0.max(x0), cy0.max(y0), cx1.min(x1), cy1.min(y1))
                    }
                    None => (x0, y0, x1, y1),
                });
            }
            cursor = obj.node().parent;
        }
        clip.map(|(x0, y0, x1, y1)| Rect {
            x: x0,
            y: y0,
            width: x1.saturating_sub(x0).max(0) as u32,
            height: y1.saturating_sub(y0).max(0) as u32,
        })
    }

    fn mask_of(&self, node: &Node) -> Option<(&Node, &ImageSurface)> {
        let mut cursor = node.parent;
        while let Some(id) = cursor {
            let obj = self.objects.get(&id)?;
            if let Object::Mask { node, image, .. } = obj {
                return Some((node, &image.surface));
            }
            cursor = obj.node().parent;
        }
        None
    }

    pub(super) fn hit(&self, node: &Node, x: i32, y: i32) -> bool {
        // Native `0x441030`: enforce ancestor `CreateWindow` clip bounds during hit-testing.
        if let Some(clip) = self.window_clip_of(node) {
            if x < clip.x
                || y < clip.y
                || x >= clip.x.saturating_add(clip.width as i32)
                || y >= clip.y.saturating_add(clip.height as i32)
            {
                return false;
            }
        }
        let Some((source, _, w, h, _)) = self.objects.get(&node.id).and_then(Self::source_of)
        else {
            return false;
        };
        let rect = placement(node, w, h);
        let (local_x, local_y) = (
            i64::from(x) - i64::from(rect.x),
            i64::from(y) - i64::from(rect.y),
        );
        if local_x < 0
            || local_y < 0
            || local_x >= i64::from(rect.width)
            || local_y >= i64::from(rect.height)
        {
            return false;
        }
        match source {
            Surface::Solid(argb) => argb >> 24 != 0,
            Surface::Bgra { pixels, stride, .. } => {
                let sx = local_x * w as i64 / i64::from(rect.width);
                let sy = local_y * h as i64 / i64::from(rect.height);
                pixels[sy as usize * stride + sx as usize * 4 + 3] != 0
            }
            Surface::SubRect {
                pixels,
                stride,
                src_x,
                src_y,
                src_width,
                src_height,
                ..
            } => {
                let sx = src_x as i64 + local_x * src_width as i64 / i64::from(rect.width);
                let sy = src_y as i64 + local_y * src_height as i64 / i64::from(rect.height);
                pixels[sy as usize * stride + sx as usize * 4 + 3] != 0
            }
            Surface::Spans { .. } | Surface::Cube(_) | Surface::Lens { .. } => true,
        }
    }

    /// Scene order, active transforms and the original borrowed sources for each draw.
    pub fn layers(&self) -> Vec<Layer<'_>> {
        // Foreground `MoviePlay` renders fullscreen over the scene (`0x4566F0`).
        if let Some(movie) = &self.foreground_movie {
            let image = movie.surface();
            return vec![Layer {
                surface: image_surface(image),
                destination: Rect {
                    x: 0,
                    y: 0,
                    width: FRAME_WIDTH,
                    height: FRAME_HEIGHT,
                },
                clip: None,
                mask: None,
                transition: None,
                has_alpha: false,
                opacity: 255,
                mode: BlendMode::Normal,
                smoothing: false,
            }];
        }

        let mut drawables: Vec<_> = self
            .objects
            .values()
            .filter(|obj| {
                let n = obj.node();
                matches!(
                    obj,
                    Object::Rectangle(_)
                        | Object::Texture(_)
                        | Object::Movie(_)
                        | Object::Text(_)
                        | Object::Cube(_)
                        | Object::Effect(_)
                        | Object::Scrollbar(_)
                        | Object::Backlog(_)
                ) && n.opacity != 0
                    && !n.erased
                    && !(self.text_erase && n.hideable)
                    && self.choice_visible(n)
            })
            .collect();
        drawables.sort_unstable_by_key(|obj| {
            let n = obj.node();
            (n.priority, n.id)
        });
        let mut out: Vec<Layer<'_>> = Vec::with_capacity(drawables.len());
        for obj in drawables {
            let node = obj.node();
            let clip = self.window_clip_of(node);
            let mask = self.mask_of(node).map(|(parent, image)| Mask {
                surface: image_surface(image),
                destination: placement(parent, image.width, image.height),
            });
            let transition = self.transitions.get(&node.id).map(|t| {
                let byte = |v| (v * 255 / 1000) as u8;
                Transition::new(
                    image_surface(&t.image),
                    byte(t.from),
                    byte(t.to),
                    t.time.value(self.action_now)[0] as u8,
                    t.edge as u16,
                    t.time.advanced(self.action_now),
                )
            });

            match obj {
                Object::Cube(cube) => {
                    let shake = node.shake_offset();
                    // `MoveCube` translates the 3D camera inside the cube (`cube.spec().pos`),
                    // while `Zoom`/`Shake` transform the 800×600 2D output sprite.
                    let destination = placement_at(
                        shake[0],
                        shake[1],
                        node.zoom,
                        node.pivot,
                        FRAME_WIDTH as i32,
                        FRAME_HEIGHT as i32,
                    );
                    out.push(Layer {
                        surface: Surface::Cube(cube.spec()),
                        destination,
                        clip,
                        mask,
                        transition,
                        has_alpha: false,
                        opacity: node.opacity,
                        mode: node.mode,
                        smoothing: node.smoothing,
                    });
                }
                Object::Effect(lens) => {
                    let shake = node.shake_offset();
                    let origin = (
                        node.x.saturating_add(shake[0]),
                        node.y.saturating_add(shake[1]),
                    );
                    // Pass 2 (`0x432778`) blits the warped surface via its `0x470EB0` quad bounds.
                    let destination = if node.zoom != [1000, 1000] {
                        let w = lens.width as i32;
                        let h = lens.height as i32;
                        let pivot = node.pivot.unwrap_or((w >> 1, h >> 1));
                        let (left, right, top, bottom) = match node.corners_mode {
                            crate::render::QuadCornersMode::Default => {
                                let hw = w >> 1;
                                let hh = h >> 1;
                                (-hw, hw, hh, (1 - (h & 1)) - hh)
                            }
                            crate::render::QuadCornersMode::Vertex => {
                                (-pivot.0, w - pivot.0, pivot.1, pivot.1 - h)
                            }
                            crate::render::QuadCornersMode::Chip => {
                                (-(w >> 1), w >> 1, h >> 1, -(h >> 1))
                            }
                        };
                        let sx = f64::from(node.zoom[0]) / 1000.0;
                        let sy = f64::from(node.zoom[1]) / 1000.0;
                        let x0 = (f64::from(left) * sx) as i32 + origin.0 + pivot.0;
                        let x1 = (f64::from(right) * sx) as i32 + origin.0 + pivot.0;
                        let y0 = -(f64::from(top) * sy) as i32 + origin.1 + pivot.1;
                        let y1 = -(f64::from(bottom) * sy) as i32 + origin.1 + pivot.1;
                        let (min_x, max_x) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
                        let (min_y, max_y) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
                        Rect {
                            x: min_x,
                            y: min_y,
                            width: (max_x - min_x).max(0) as u32,
                            height: (max_y - min_y + 1).max(0) as u32,
                        }
                    } else {
                        Rect {
                            x: origin.0,
                            y: origin.1,
                            width: lens.width,
                            height: lens.height,
                        }
                    };
                    out.push(Layer {
                        surface: Surface::Lens {
                            map: &lens.map,
                            origin,
                        },
                        destination,
                        clip,
                        mask,
                        transition,
                        has_alpha: false,
                        opacity: node.opacity,
                        mode: BlendMode::Normal,
                        smoothing: false,
                    });
                }
                _ => {
                    let Some((surface, span_source, w, h, has_alpha)) = Self::source_of(obj) else {
                        continue;
                    };
                    let destination = placement(node, w, h);
                    let is_scaled_image = node.kind != Kind::Rectangle
                        && (node.zoom[0] != 1000 || node.zoom[1] != 1000);
                    let uses_spans = node.draw_effect.is_some()
                        || node.is_rotated()
                        || is_scaled_image
                        || self.ancestor_camera(node).is_some();
                    let lazy_spans = (uses_spans || node.blur.is_some())
                        .then(|| node.spans.get_or_init(|| self.compute_node_spans(obj)));

                    // Main sprite FIRST (native `0x444FB0` + `0x4454B0` blur draw order).
                    if uses_spans {
                        if let Some(spans) = lazy_spans {
                            for table in &spans.main {
                                if table.rows.is_empty() {
                                    continue;
                                }
                                out.push(Layer {
                                    surface: Surface::Spans {
                                        source: span_source,
                                        spans: &table.rows,
                                        min_y: table.min_y,
                                    },
                                    destination,
                                    clip,
                                    mask,
                                    transition,
                                    has_alpha,
                                    opacity: node.opacity,
                                    mode: node.mode,
                                    smoothing: node.smoothing,
                                });
                            }
                        }
                    } else {
                        out.push(Layer {
                            surface,
                            destination,
                            clip,
                            mask,
                            transition,
                            has_alpha,
                            opacity: node.opacity,
                            mode: node.mode,
                            smoothing: node.smoothing,
                        });
                    }

                    // Motion-trail samples (`SetBlur`): oldest (`samples - 1`) down to newest (`0`).
                    if let Some(blur) = &node.blur {
                        if blur.is_trailing(node, self.action_now) {
                            let trail_opacity = blur.trail_opacity(node.opacity);
                            if trail_opacity > 0 {
                                let shake = node.shake_offset();
                                let trail_cache = lazy_spans.map(|s| s.trails.as_slice());
                                for i in (0..usize::from(blur.samples)).rev() {
                                    let sample_t = self
                                        .action_now
                                        .saturating_sub(u64::from(i as u8 + 1) * blur.delay_ms);
                                    let pose = blur.sample_pose(node, sample_t);
                                    let trail_dest = placement_at(
                                        pose.x.saturating_add(shake[0]),
                                        pose.y.saturating_add(shake[1]),
                                        pose.zoom,
                                        node.pivot,
                                        w,
                                        h,
                                    );
                                    if let Some(Some(table)) = trail_cache.and_then(|c| c.get(i)) {
                                        if table.rows.is_empty() {
                                            continue;
                                        }
                                        out.push(Layer {
                                            surface: Surface::Spans {
                                                source: span_source,
                                                spans: &table.rows,
                                                min_y: table.min_y,
                                            },
                                            destination: trail_dest,
                                            clip,
                                            mask,
                                            transition,
                                            has_alpha,
                                            opacity: trail_opacity,
                                            mode: node.mode,
                                            smoothing: node.smoothing,
                                        });
                                    } else {
                                        out.push(Layer {
                                            surface,
                                            destination: trail_dest,
                                            clip,
                                            mask,
                                            transition,
                                            has_alpha,
                                            opacity: trail_opacity,
                                            mode: node.mode,
                                            smoothing: node.smoothing,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Topmost line/page prompt icon (`0x43BB40`), hidden when `$SYSTEM_text_erase` is active.
        if !self.text_erase {
            if let Some(icon) = self.text_icon {
                let frames = if icon.kind == 1 {
                    &self.line_icon_frames
                } else {
                    &self.page_icon_frames
                };
                if !frames.is_empty() {
                    let idx =
                        ((self.now.saturating_sub(icon.started_at)) / 80) as usize % frames.len();
                    let image = &frames[idx];
                    out.push(Layer {
                        surface: image_surface(image),
                        destination: Rect {
                            x: icon.x,
                            y: icon.y,
                            width: image.width.max(0) as u32,
                            height: image.height.max(0) as u32,
                        },
                        clip: None,
                        mask: None,
                        transition: None,
                        has_alpha: image.has_alpha,
                        opacity: 255,
                        mode: BlendMode::Normal,
                        smoothing: false,
                    });
                }
            }
        }
        out
    }
}

fn bgra_source<'a>(
    image: &'a ImageSurface,
    chip: Option<Rect>,
) -> (Surface<'a>, SpanSource<'a>, i32, i32, bool) {
    let span_source = SpanSource::Bgra {
        pixels: &image.pixels,
        width: image.width as u32,
        height: image.height as u32,
        stride: image.stride,
        key: Some(image.surface_key()),
    };
    match chip {
        Some(c) => (
            Surface::SubRect {
                pixels: &image.pixels,
                width: image.width as u32,
                height: image.height as u32,
                stride: image.stride,
                src_x: c.x as u32,
                src_y: c.y as u32,
                src_width: c.width,
                src_height: c.height,
                key: Some(image.surface_key()),
            },
            span_source,
            c.width as i32,
            c.height as i32,
            image.has_alpha,
        ),
        None => (
            Surface::from_image(image),
            span_source,
            image.width,
            image.height,
            image.has_alpha,
        ),
    }
}

fn image_surface(image: &ImageSurface) -> Surface<'_> {
    Surface::from_image(image)
}

pub(crate) fn placement(n: &Node, w: i32, h: i32) -> Rect {
    let shake = n.shake_offset();
    placement_at(
        n.x.saturating_add(shake[0]),
        n.y.saturating_add(shake[1]),
        n.zoom,
        n.pivot,
        w,
        h,
    )
}

pub(crate) fn placement_at(
    pos_x: i32,
    pos_y: i32,
    zoom: [i32; 2],
    pivot: Option<(i32, i32)>,
    w: i32,
    h: i32,
) -> Rect {
    let scaled = |size: i32, zoom: i32| {
        (i64::from(size) * i64::from(zoom) / 1000).clamp(0, u32::MAX as i64) as u32
    };
    let width = scaled(w, zoom[0]);
    let height = scaled(h, zoom[1]);
    let (x, y) = match pivot {
        Some((px, py)) => {
            let origin = |pos: i32, pivot: i32, zoom: i32| {
                (i64::from(pos) + i64::from(pivot) - i64::from(pivot) * i64::from(zoom) / 1000)
                    .clamp(i32::MIN as i64, i32::MAX as i64) as i32
            };
            (origin(pos_x, px, zoom[0]), origin(pos_y, py, zoom[1]))
        }
        None => {
            let origin = |pos: i32, src: i32, dst: u32| {
                (i64::from(pos) + (i64::from(src) - i64::from(dst)) / 2)
                    .clamp(i32::MIN as i64, i32::MAX as i64) as i32
            };
            (origin(pos_x, w, width), origin(pos_y, h, height))
        }
    };
    Rect {
        x,
        y,
        width,
        height,
    }
}
