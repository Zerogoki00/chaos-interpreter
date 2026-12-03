use super::color::read_color;
use super::effects::SurfaceFilter;
use super::{
    decimal, integer_token, qualify, sprite_position, Kind, Object, Scene, SceneScope,
    UserFileReader,
};
use crate::image::{decode_image, ImageSurface};
use crate::sound::AudioBackend;
use crate::vfs::{display_bytes, Asset};
use anyhow::{Context, Result};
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

/// Origin of a sprite's pixels, retained when it borrows a named image or crops a source.
#[derive(Clone)]
pub enum TextureSource {
    Asset(Asset),
    /// Loaded from the host's user-writable save store (e.g. `#SYSTEM_save_path/0001/thum.npf`).
    UserFile(Vec<u8>),
    Screen,
    Video,
    Color(u32),
    Clip {
        origin: Box<TextureSource>,
        origin_path: Option<Vec<u8>>,
        src_x: i32,
        src_y: i32,
        width: i32,
        height: i32,
    },
}

pub struct Texture {
    pub(crate) node: crate::scene::Node,
    pub source: TextureSource,
    pub(crate) source_path: Option<Vec<u8>>,
    pub surface: Rc<ImageSurface>,
    pub(crate) filter: SurfaceFilter,
}

impl Texture {
    pub fn tone(&self) -> Option<super::effects::ToneKind> {
        self.filter.tone
    }

    pub fn shade(&self) -> Option<super::effects::ShadeLevel> {
        self.filter.shade
    }
}

#[derive(Clone)]
pub(crate) struct LoadedImage {
    pub source: TextureSource,
    pub source_path: Option<Vec<u8>>,
    pub surface: Rc<ImageSurface>,
    pub filter: SurfaceFilter,
}

impl Scene {
    fn borrowed_loaded_image(image: &LoadedImage) -> LoadedImage {
        if image.filter.is_empty() {
            image.clone()
        } else {
            // Native `0x442634` / `0x442704`: derived textures/masks copy-on-write from the
            // named image's current (already-filtered) surface without inheriting its backup.
            // Store `TextureSource::Screen` so `Snapshot` persists the filtered base pixels
            // inline rather than reloading the unfiltered underlying asset.
            LoadedImage {
                source: TextureSource::Screen,
                source_path: None,
                surface: Rc::clone(&image.surface),
                filter: SurfaceFilter::default(),
            }
        }
    }

    pub(super) fn named_image(&self, scope: SceneScope<'_>, source: &[u8]) -> Option<LoadedImage> {
        // Native 0x43A180 resolves @alias globally and qualifies non-@ names with the
        // calling frame's scene/process prefix inside the current manager.
        let target = qualify(scope, source);
        if !target.starts_with(b"@") && !target.contains(&b'*') {
            return match self
                .id_at(scope.manager, &target)
                .and_then(|id| self.objects.get(&id))
            {
                Some(Object::Image { image, .. }) => Some(Self::borrowed_loaded_image(image)),
                _ => None,
            };
        }
        self.objects.values().find_map(|obj| match obj {
            Object::Image { node, image } if self.matches(node, &target, Some(scope.manager)) => {
                Some(Self::borrowed_loaded_image(image))
            }
            _ => None,
        })
    }

    pub(super) fn file_image(
        &self,
        source: &[u8],
        record_gallery: bool,
        user_reader: Option<UserFileReader<'_>>,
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
                        filter: SurfaceFilter::default(),
                    },
                    None,
                )));
            }
            b"VIDEO" => {
                // Native `0x4523C0` reads the pre-menu captured buffer when present,
                // falling back to a live `SCREEN` capture when no menu capture is held.
                let surface = match &self.video_capture {
                    Some(video) => video.clone_fresh(),
                    None => ImageSurface::capture_screen(&self.layers())?,
                };
                return Ok(Some((
                    LoadedImage {
                        source: TextureSource::Video,
                        source_path: None,
                        surface: Rc::new(surface),
                        filter: SurfaceFilter::default(),
                    },
                    None,
                )));
            }
            _ => {}
        }
        // Route `#SYSTEM_save_path` images (e.g. save slot `thum.npf`) to `Host::read_user_file`.
        if let Some(read_user) = user_reader {
            if let Some(bytes) = read_user(source)? {
                let Some(surface) = decode_image(&bytes)
                    .with_context(|| format!("loading user texture {}", display_bytes(source)))?
                else {
                    return Ok(None);
                };
                return Ok(Some((
                    LoadedImage {
                        source: TextureSource::UserFile(source.to_vec()),
                        source_path: Some(source.to_vec()),
                        surface: Rc::new(surface),
                        filter: SurfaceFilter::default(),
                    },
                    None,
                )));
            }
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
                filter: SurfaceFilter::default(),
            },
            gallery,
        )))
    }

    /// Native CreateTexture (`0x4083C0`) / CreateClipTexture (`0x408620`): checks named image
    /// first when raw source has `/`, then file/SCREEN/VIDEO (with gallery hook), then named
    /// image fallback.
    fn texture_image_source(
        &self,
        scope: SceneScope<'_>,
        source: &[u8],
        user_reader: Option<UserFileReader<'_>>,
    ) -> Result<Option<(LoadedImage, Option<Vec<u8>>)>> {
        if matches!(source, b"" | b"SCREEN" | b"VIDEO") {
            return self.file_image(source, true, user_reader);
        }
        if source.contains(&b'/') {
            if let Some(image) = self.named_image(scope, source) {
                return Ok(Some((image, None)));
            }
        }
        match self.file_image(source, true, user_reader)? {
            Some(found) => Ok(Some(found)),
            None => Ok(self.named_image(scope, source).map(|image| (image, None))),
        }
    }

    /// Native CreateMask (`0x408DE0`) / SetImage (`0x40E470`): tries file/SCREEN/VIDEO first,
    /// then named image.
    pub(super) fn mask_image_source(
        &self,
        scope: SceneScope<'_>,
        source: &[u8],
        user_reader: Option<UserFileReader<'_>>,
    ) -> Result<Option<LoadedImage>> {
        if matches!(source, b"" | b"SCREEN" | b"VIDEO") {
            return Ok(self
                .file_image(source, false, user_reader)?
                .map(|(image, _)| image));
        }
        match self.file_image(source, false, user_reader)? {
            Some((image, _)) => Ok(Some(image)),
            None => Ok(self.named_image(scope, source)),
        }
    }

    /// Create a texture sprite and return any `#<basename>` gallery flag recorded by `0x450690`.
    pub(crate) fn create_texture(
        &mut self,
        scope: SceneScope<'_>,
        args: &TextureArgs,
        user_reader: Option<UserFileReader<'_>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<Option<Vec<u8>>> {
        let Some((image, gallery)) = self.texture_image_source(scope, &args.source, user_reader)?
        else {
            return Ok(None);
        };
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, &args.name)?
        else {
            return Ok(gallery);
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(gallery);
        }
        let parent = self.parent_placement(target_manager, &canonical_name);
        let position = sprite_position(
            &args.x,
            &args.y,
            image.surface.width,
            image.surface.height,
            parent,
            true,
        )?;
        if let Some((x, y)) = position {
            self.insert_object(
                target_manager,
                &canonical_name,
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
                        filter: SurfaceFilter::default(),
                    })
                },
            );
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
        }
        Ok(gallery)
    }

    /// `CreateClipTexture(name, priority, x, y, srcX, srcY, w, h, image)` (`0x408620`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_clip_texture(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
        src_x_tok: &[u8],
        src_y_tok: &[u8],
        w_tok: &[u8],
        h_tok: &[u8],
        source: &[u8],
        user_reader: Option<UserFileReader<'_>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<Option<Vec<u8>>> {
        let (Some(src_x), Some(src_y), Some(w), Some(h)) = (
            integer_token(src_x_tok),
            integer_token(src_y_tok),
            integer_token(w_tok),
            integer_token(h_tok),
        ) else {
            return Ok(None);
        };
        if w <= 0 || h <= 0 || name.is_empty() {
            return Ok(None);
        }
        let Some((image, gallery)) = self.texture_image_source(scope, source, user_reader)? else {
            return Ok(None);
        };
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(gallery);
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(gallery);
        }
        let Some(cropped) = image.surface.crop(src_x, src_y, w, h)? else {
            return Ok(gallery);
        };
        let parent = self.parent_placement(target_manager, &canonical_name);
        if let Some((x, y)) =
            sprite_position(x_tok, y_tok, cropped.width, cropped.height, parent, true)?
        {
            let clip_source = TextureSource::Clip {
                origin: Box::new(image.source),
                origin_path: image.source_path,
                src_x,
                src_y,
                width: w,
                height: h,
            };
            self.insert_object(
                target_manager,
                &canonical_name,
                Kind::Texture,
                decimal(priority),
                x,
                y,
                audio,
                |node| {
                    Object::Texture(Texture {
                        node,
                        source: clip_source,
                        source_path: None,
                        surface: Rc::new(cropped),
                        filter: SurfaceFilter::default(),
                    })
                },
            );
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
        }
        Ok(gallery)
    }

    /// `LoadClipImage(name, x, y, w, h, path)` (`0x40AA30`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn load_clip_image(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        src_x_tok: &[u8],
        src_y_tok: &[u8],
        w_tok: &[u8],
        h_tok: &[u8],
        source: &[u8],
        user_reader: Option<UserFileReader<'_>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<Option<Vec<u8>>> {
        let (Some(src_x), Some(src_y), Some(w), Some(h)) = (
            integer_token(src_x_tok),
            integer_token(src_y_tok),
            integer_token(w_tok),
            integer_token(h_tok),
        ) else {
            return Ok(None);
        };
        if w <= 0 || h <= 0 || name.is_empty() {
            return Ok(None);
        }
        let Some((image, gallery)) = self.file_image(source, true, user_reader)? else {
            return Ok(None);
        };
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(gallery);
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(gallery);
        }
        let Some(cropped) = image.surface.crop(src_x, src_y, w, h)? else {
            return Ok(gallery);
        };
        let loaded = LoadedImage {
            source: TextureSource::Clip {
                origin: Box::new(image.source),
                origin_path: image.source_path,
                src_x,
                src_y,
                width: w,
                height: h,
            },
            source_path: None,
            surface: Rc::new(cropped),
            filter: SurfaceFilter::default(),
        };
        self.insert_object(
            target_manager,
            &canonical_name,
            Kind::Image,
            0,
            0,
            0,
            audio,
            |node| Object::Image {
                node,
                image: loaded,
            },
        );
        Ok(gallery)
    }

    /// `LoadColor(name, w, h, color)` (`0x40AD50`).
    pub(crate) fn load_color(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        w_tok: &[u8],
        h_tok: &[u8],
        color_tok: &[u8],
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let (Some(w), Some(h)) = (integer_token(w_tok), integer_token(h_tok)) else {
            return Ok(());
        };
        if w <= 0 || h <= 0 || name.is_empty() || color_tok.is_empty() {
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
        let (rgb, alpha) = read_color(color_tok, true)?;
        let argb = (u32::from(alpha) << 24) | rgb;
        let surface = ImageSurface::solid(w, h, argb)?;
        let loaded = LoadedImage {
            source: TextureSource::Color(argb),
            source_path: None,
            surface: Rc::new(surface),
            filter: SurfaceFilter::default(),
        };
        self.insert_object(
            target_manager,
            &canonical_name,
            Kind::Image,
            0,
            0,
            0,
            audio,
            |node| Object::Image {
                node,
                image: loaded,
            },
        );
        Ok(())
    }

    /// `SetImage(target, image)` (`0x40E470` → `0x4427C0`).
    pub(crate) fn set_image(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        source: &[u8],
        user_reader: Option<UserFileReader<'_>>,
    ) -> Result<()> {
        if target.is_empty() || source.is_empty() {
            return Ok(());
        }
        let ids = self.selected_recursive(scope.manager, target);
        if ids.is_empty() {
            return Ok(());
        }
        let Some(new_image) = self.mask_image_source(scope, source, user_reader)? else {
            return Ok(());
        };
        for id in ids {
            match self.objects.get_mut(&id) {
                Some(Object::Texture(tex)) => {
                    tex.source = new_image.source.clone();
                    tex.source_path = new_image.source_path.clone();
                    tex.surface = Rc::clone(&new_image.surface);
                    tex.filter.reset();
                    tex.node.chip = None;
                    // Native `0x442908..0x4429F3`: rebuilds default `0x470A40` quad corners while
                    // copying the previous pivot (`+0xd8/+0xe0`) verbatim without shifting corners.
                    tex.node.corners_mode = crate::render::QuadCornersMode::Default;
                    tex.node.invalidate_spans();
                }
                Some(Object::Image { image, .. }) | Some(Object::Mask { image, .. }) => {
                    *image = new_image.clone();
                }
                _ => {}
            }
        }
        Ok(())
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
