use super::{Node, Object, Scene};
use crate::image::ImageSurface;
use crate::render::{Layer, Mask, Rect, Surface, Transition};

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
        let mut drawables: Vec<_> = self
            .objects
            .values()
            .filter(|obj| {
                let n = obj.node();
                matches!(
                    obj,
                    Object::Rectangle(_) | Object::Texture(_) | Object::Movie(_)
                ) && n.opacity != 0
                    && !n.erased
                    && self.choice_visible(n)
            })
            .collect();
        drawables.sort_unstable_by_key(|obj| {
            let n = obj.node();
            (n.priority, n.id)
        });
        drawables
            .into_iter()
            .filter_map(|obj| {
                let node = obj.node();
                let (surface, w, h, has_alpha) = Self::source_of(obj)?;
                let mut destination = placement(node, w, h);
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
                    clip: None,
                    mask,
                    transition,
                    has_alpha,
                    opacity: node.opacity,
                    mode: node.mode,
                    smoothing: node.smoothing,
                })
            })
            .collect()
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
