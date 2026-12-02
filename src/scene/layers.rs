use super::{Node, Object, Scene};
use crate::image::ImageSurface;
use crate::render::{BlendMode, Layer, Mask, Rect, Surface, Transition, FRAME_HEIGHT, FRAME_WIDTH};

impl Scene {
    fn source_of(obj: &Object) -> Option<(Surface<'_>, i32, i32, bool)> {
        match obj {
            Object::Texture(tex) => {
                let image = &tex.surface;
                Some((
                    image_surface(image),
                    image.width,
                    image.height,
                    image.has_alpha,
                ))
            }
            Object::Movie(movie) => {
                let image = movie.surface();
                Some((
                    image_surface(image),
                    image.width,
                    image.height,
                    image.has_alpha,
                ))
            }
            Object::Text(text) => {
                let image = &text.surface;
                Some((
                    image_surface(image),
                    image.width,
                    image.height,
                    image.has_alpha,
                ))
            }
            Object::Rectangle(rect) => {
                let fill = &rect.surface;
                Some((
                    Surface::Solid(fill.argb),
                    fill.width,
                    fill.height,
                    fill.argb >> 24 < 255,
                ))
            }
            _ => None,
        }
    }

    fn window_clip_of(&self, node: &Node) -> Option<Rect> {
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

    fn mask_of(&self, node: &Node) -> Option<(&Node, &ImageSurface, bool)> {
        let mut cursor = node.parent;
        while let Some(id) = cursor {
            let obj = self.objects.get(&id)?;
            if let Object::Mask {
                node,
                image,
                inherit_position,
            } = obj
            {
                return Some((node, &image.surface, *inherit_position));
            }
            cursor = obj.node().parent;
        }
        None
    }

    pub(super) fn hit(&self, node: &Node, x: i32, y: i32) -> bool {
        let Some((source, w, h, _)) = self.objects.get(&node.id).and_then(Self::source_of) else {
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
                    Object::Rectangle(_) | Object::Texture(_) | Object::Movie(_) | Object::Text(_)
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
        let mut out: Vec<Layer<'_>> = drawables
            .into_iter()
            .filter_map(|obj| {
                let node = obj.node();
                let (surface, w, h, has_alpha) = Self::source_of(obj)?;
                let mut destination = placement(node, w, h);
                let clip = self.window_clip_of(node);
                let mask = self.mask_of(node).map(|(parent, image, inherit_position)| {
                    let rect = placement(parent, image.width, image.height);
                    if inherit_position {
                        destination.x = destination.x.saturating_add(parent.x);
                        destination.y = destination.y.saturating_add(parent.y);
                    }
                    Mask {
                        surface: image_surface(image),
                        destination: rect,
                    }
                });
                let transition = self.transitions.get(&node.id).map(|t| {
                    let byte = |v| (v * 255 / 1000) as u8;
                    Transition::new(
                        image_surface(&t.image),
                        byte(t.from),
                        byte(t.to),
                        t.time.value(self.now)[0] as u8,
                        t.edge as u16,
                        t.time.advanced(self.now),
                    )
                });
                Some(Layer {
                    surface,
                    destination,
                    clip,
                    mask,
                    transition,
                    has_alpha,
                    opacity: node.opacity,
                    mode: node.mode,
                    smoothing: node.smoothing,
                })
            })
            .collect();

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

fn image_surface(image: &ImageSurface) -> Surface<'_> {
    Surface::from_image(image)
}

pub(crate) fn placement(n: &Node, w: i32, h: i32) -> Rect {
    let scaled = |size: i32, zoom: i32| {
        (i64::from(size) * i64::from(zoom) / 1000).clamp(0, u32::MAX as i64) as u32
    };
    let width = scaled(w, n.zoom[0]);
    let height = scaled(h, n.zoom[1]);
    let (x, y) = match n.pivot {
        Some((px, py)) => {
            let origin = |pos: i32, pivot: i32, zoom: i32| {
                (i64::from(pos) + i64::from(pivot) - i64::from(pivot) * i64::from(zoom) / 1000)
                    .clamp(i32::MIN as i64, i32::MAX as i64) as i32
            };
            (origin(n.x, px, n.zoom[0]), origin(n.y, py, n.zoom[1]))
        }
        None => {
            let origin = |pos: i32, src: i32, dst: u32| {
                (i64::from(pos) + (i64::from(src) - i64::from(dst)) / 2)
                    .clamp(i32::MIN as i64, i32::MAX as i64) as i32
            };
            (origin(n.x, w, width), origin(n.y, h, height))
        }
    };
    Rect {
        x,
        y,
        width,
        height,
    }
}
