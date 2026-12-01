use super::hierarchy::Content;
use super::node::parent;
use super::{Kind, Node, Scene};
use crate::image::ImageSurface;
use crate::render::{Layer, Mask, Rect, Surface, Transition};

impl Scene<'_> {
    fn source(&self, node: &Node) -> Option<(Surface<'_>, i32, i32, bool)> {
        match node.kind {
            Kind::Texture | Kind::Movie => {
                let image = if node.kind == Kind::Movie {
                    self.movies.iter().find(|m| m.id == node.id)?.surface()
                } else {
                    &self.textures.iter().find(|t| t.id == node.id)?.surface
                };
                Some((
                    image_surface(image),
                    image.width,
                    image.height,
                    image.has_alpha,
                ))
            }
            Kind::Rectangle => {
                let fill = &self.rectangles.iter().find(|r| r.id == node.id)?.surface;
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
        let mut name = node.name.as_slice();
        while let Some(path) = parent(name) {
            if let Some(extra) = self
                .extras
                .iter()
                .find(|e| e.node.manager == node.manager && e.node.name == path)
            {
                if let Content::Mask { image, independent } = &extra.content {
                    return Some((&extra.node, &image.surface, *independent));
                }
            }
            name = path;
        }
        None
    }

    pub(super) fn hit(&self, node: &Node, x: i32, y: i32) -> bool {
        let Some((source, w, h, _)) = self.source(node) else {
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
            .nodes()
            .filter(|n| {
                matches!(n.kind, Kind::Rectangle | Kind::Texture | Kind::Movie)
                    && n.opacity != 0
                    && !n.erased
                    && self.choice_visible(n)
            })
            .collect();
        drawables.sort_unstable_by_key(|n| (n.priority, n.id));
        drawables
            .into_iter()
            .filter_map(|node| {
                let (surface, w, h, has_alpha) = self.source(node)?;
                let mut destination = placement(node, w, h);
                let mask = self.mask_of(node).map(|(parent, image, inherit)| {
                    let rect = placement(parent, image.width, image.height);
                    if inherit {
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
                })
            })
            .collect()
    }
}

fn image_surface(image: &ImageSurface) -> Surface<'_> {
    Surface::Bgra {
        pixels: &image.pixels,
        width: image.width as u32,
        height: image.height as u32,
        stride: image.stride,
    }
}

fn placement(n: &Node, w: i32, h: i32) -> Rect {
    let scaled = |size: i32, zoom: i32| {
        (i64::from(size) * i64::from(zoom) / 1000).clamp(0, u32::MAX as i64) as u32
    };
    let width = scaled(w, n.zoom[0]);
    let height = scaled(h, n.zoom[1]);
    let origin = |pos: i32, src: i32, dst: u32| {
        (i64::from(pos) + (i64::from(src) - i64::from(dst)) / 2)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32
    };
    Rect {
        x: origin(n.x, w, width),
        y: origin(n.y, h, height),
        width,
        height,
    }
}
