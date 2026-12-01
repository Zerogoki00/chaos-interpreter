use super::{decimal, exact_target, sprite_position, Scene};
use super::{hierarchy::Content, Kind};
use crate::image::{decode_image, ImageSurface};
use crate::vfs::{display_bytes, Asset};
use anyhow::{bail, Context, Result};
use std::rc::Rc;

/// Bound CreateTexture operands. The name and image source use string mode.
#[derive(Debug, PartialEq)]
pub struct TextureArgs {
    pub name: Vec<u8>,
    pub priority: Vec<u8>,
    pub x: Vec<u8>,
    pub y: Vec<u8>,
    pub source: Vec<u8>,
}

impl TextureArgs {
    pub fn operands(&self) -> [&[u8]; 5] {
        [&self.name, &self.priority, &self.x, &self.y, &self.source]
    }
}

/// Origin of a sprite's pixels, retained when it borrows a named image.
#[derive(Clone)]
pub enum TextureSource<'a> {
    Asset(Asset<'a>),
    Screen,
}

pub struct Texture<'a> {
    pub(crate) node: crate::scene::Node,
    pub source: TextureSource<'a>,
    pub surface: Rc<ImageSurface>,
}

#[derive(Clone)]
pub(super) struct LoadedImage<'a> {
    pub source: TextureSource<'a>,
    pub surface: Rc<ImageSurface>,
}

impl<'a> Scene<'a> {
    pub(super) fn image_source(&self, source: &[u8]) -> Result<Option<LoadedImage<'a>>> {
        match source {
            b"" => return Ok(None),
            b"SCREEN" => {
                let surface = ImageSurface::capture_screen(&self.layers())?;
                return Ok(Some(LoadedImage {
                    source: TextureSource::Screen,
                    surface: Rc::new(surface),
                }));
            }
            b"VIDEO" => bail!("CreateTexture VIDEO capture is pending"),
            _ => {}
        }
        let named = || {
            self.extras.iter().find_map(|e| {
                if !self.matches(&e.node, source, Some(self.manager)) {
                    return None;
                }
                match &e.content {
                    Content::Image(resource) => Some(resource.clone()),
                    _ => None,
                }
            })
        };
        if source.contains(&b'/') {
            if let Some(image) = named() {
                return Ok(Some(image));
            }
        }
        let Some(asset) = self.vfs.find(source)? else {
            return Ok(named());
        };
        let bytes = asset.read_all()?;
        let Some(surface) =
            decode_image(&bytes).with_context(|| format!("loading texture {asset}"))?
        else {
            return Ok(named());
        };
        if records_gallery_progress(source) {
            bail!(
                "CreateTexture gallery progress is pending for {}",
                display_bytes(source)
            );
        }
        Ok(Some(LoadedImage {
            source: TextureSource::Asset(asset),
            surface: Rc::new(surface),
        }))
    }

    pub(crate) fn create_texture(&mut self, args: &TextureArgs) -> Result<()> {
        let Some(image) = self.image_source(&args.source)? else {
            return Ok(());
        };
        exact_target(&args.name)?;
        if !self.can_create(&args.name) {
            return Ok(());
        }
        let position =
            sprite_position(&args.x, &args.y, image.surface.width, image.surface.height)?;
        if let Some((x, y)) = position {
            let node = self.register(&args.name, Kind::Texture, decimal(&args.priority), x, y);
            self.textures.push(Texture {
                node,
                source: image.source,
                surface: image.surface,
            });
        } else {
            self.remove(&args.name);
        }
        Ok(())
    }
}

fn records_gallery_progress(source: &[u8]) -> bool {
    if source.len() < 6 {
        return false;
    }
    // The x86 hook strips these extensions. For other names it omits the final byte.
    let extension = &source[source.len() - 4..];
    let end = if [b".jpg", b".png", b".bmp"]
        .iter()
        .any(|ext| extension.eq_ignore_ascii_case(*ext))
    {
        source.len() - 4
    } else {
        source.len() - 1
    };
    let basename = source[..end].rsplit(|&b| b == b'/').next().unwrap();
    basename.starts_with(b"ev") || basename.starts_with(b"bg")
}

impl std::ops::Deref for Texture<'_> {
    type Target = crate::scene::Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}
