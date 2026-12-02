use super::{decimal, exact_target, qualify, sprite_position, Kind, Object, Scene, SceneScope};
use crate::image::{decode_image, ImageSurface};
use crate::sound::AudioBackend;
use crate::vfs::Asset;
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
pub enum TextureSource {
    Asset(Asset),
    Screen,
}

pub struct Texture {
    pub(crate) node: crate::scene::Node,
    pub source: TextureSource,
    pub(crate) source_path: Option<Vec<u8>>,
    pub surface: Rc<ImageSurface>,
}

#[derive(Clone)]
pub(crate) struct LoadedImage {
    pub source: TextureSource,
    pub source_path: Option<Vec<u8>>,
    pub surface: Rc<ImageSurface>,
}

impl Scene {
    fn named_image(&self, scope: SceneScope<'_>, source: &[u8]) -> Option<LoadedImage> {
        // Native 0x43A180 resolves @alias globally and qualifies non-@ names with the
        // calling frame's scene/process prefix inside the current manager.
        let target = qualify(scope, source);
        if !target.starts_with(b"@") && !target.contains(&b'*') {
            return match self
                .id_at(scope.manager, &target)
                .and_then(|id| self.objects.get(&id))
            {
                Some(Object::Image { image, .. }) => Some(image.clone()),
                _ => None,
            };
        }
        self.objects.values().find_map(|obj| match obj {
            Object::Image { node, image } if self.matches(node, &target, Some(scope.manager)) => {
                Some(image.clone())
            }
            _ => None,
        })
    }

    pub(super) fn file_image(
        &self,
        source: &[u8],
        record_gallery: bool,
    ) -> Result<Option<(LoadedImage, Option<Vec<u8>>)>> {
        match source {
            b"" => return Ok(None),
            b"SCREEN" => {
                let surface = ImageSurface::capture_screen(&self.layers())?;
                return Ok(Some((
                    LoadedImage {
                        source: TextureSource::Screen,
                        source_path: None,
                        surface: Rc::new(surface),
                    },
                    None,
                )));
            }
            b"VIDEO" => bail!("CreateTexture VIDEO capture is pending"),
            _ => {}
        }
        let Some(asset) = self.vfs.find(source)? else {
            return Ok(None);
        };
        let bytes = asset.read_all()?;
        let Some(surface) =
            decode_image(&bytes).with_context(|| format!("loading texture {asset}"))?
        else {
            return Ok(None);
        };
        let gallery = record_gallery
            .then(|| gallery_progress_flag(source))
            .flatten();
        Ok(Some((
            LoadedImage {
                source: TextureSource::Asset(asset),
                source_path: Some(source.to_vec()),
                surface: Rc::new(surface),
            },
            gallery,
        )))
    }

    /// Native CreateTexture (0x4083C0): checks named image first when raw source has `/`,
    /// then file/SCREEN/VIDEO (with gallery hook), then named image fallback.
    fn texture_image_source(
        &self,
        scope: SceneScope<'_>,
        source: &[u8],
    ) -> Result<Option<(LoadedImage, Option<Vec<u8>>)>> {
        if matches!(source, b"" | b"SCREEN" | b"VIDEO") {
            return self.file_image(source, true);
        }
        if source.contains(&b'/') {
            if let Some(image) = self.named_image(scope, source) {
                return Ok(Some((image, None)));
            }
        }
        match self.file_image(source, true)? {
            Some(found) => Ok(Some(found)),
            None => Ok(self.named_image(scope, source).map(|image| (image, None))),
        }
    }

    /// Native CreateMask (0x408DE0): tries file/SCREEN/VIDEO first, then named image.
    pub(super) fn mask_image_source(
        &self,
        scope: SceneScope<'_>,
        source: &[u8],
    ) -> Result<Option<LoadedImage>> {
        if matches!(source, b"" | b"SCREEN" | b"VIDEO") {
            return Ok(self.file_image(source, false)?.map(|(image, _)| image));
        }
        match self.file_image(source, false)? {
            Some((image, _)) => Ok(Some(image)),
            None => Ok(self.named_image(scope, source)),
        }
    }

    /// Create a texture sprite and return any `#<basename>` gallery flag recorded by `0x450690`.
    pub(crate) fn create_texture(
        &mut self,
        scope: SceneScope<'_>,
        args: &TextureArgs,
        audio: &mut dyn AudioBackend,
    ) -> Result<Option<Vec<u8>>> {
        let Some((image, gallery)) = self.texture_image_source(scope, &args.source)? else {
            return Ok(None);
        };
        exact_target(&args.name)?;
        if !self.can_create(scope.manager, &args.name) {
            return Ok(gallery);
        }
        let position =
            sprite_position(&args.x, &args.y, image.surface.width, image.surface.height)?;
        if let Some((x, y)) = position {
            self.insert_object(
                scope.manager,
                &args.name,
                Kind::Texture,
                decimal(&args.priority),
                x,
                y,
                audio,
                |node| {
                    Object::Texture(Texture {
                        node,
                        source: image.source,
                        source_path: image.source_path,
                        surface: image.surface,
                    })
                },
            );
        } else {
            self.remove_at(scope.manager, &args.name, audio);
        }
        Ok(gallery)
    }
}

/// Native gallery progress helper (`0x450690`): for file-backed textures whose basename
/// (after stripping `.jpg`/`.png`/`.bmp` or final byte) starts with lowercase `ev` or `bg`,
/// returns `#<basename>`.
pub(crate) fn gallery_progress_flag(source: &[u8]) -> Option<Vec<u8>> {
    if source.len() < 6 {
        return None;
    }
    let extension = &source[source.len() - 4..];
    let end = if [b".jpg", b".png", b".bmp"]
        .iter()
        .any(|ext| extension.eq_ignore_ascii_case(*ext))
    {
        source.len() - 4
    } else {
        source.len() - 1
    };
    let prefix = &source[..end];
    // Walk on CP932 boundaries so 0x5C trail bytes are never mistaken for a '\' path separator.
    let mut start = 0;
    let mut p = 0;
    while p < prefix.len() {
        let len = crate::vfs::guest_char_width(prefix, p);
        if len == 1 && matches!(prefix[p], b'/' | b'\\') {
            start = p + 1;
        }
        p += len;
    }
    let basename = &prefix[start..];
    if basename.starts_with(b"ev") || basename.starts_with(b"bg") {
        let mut flag = Vec::with_capacity(basename.len() + 1);
        flag.push(b'#');
        flag.extend_from_slice(basename);
        Some(flag)
    } else {
        None
    }
}

impl std::ops::Deref for Texture {
    type Target = crate::scene::Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}
