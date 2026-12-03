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

    /// `CreateAnimation(name, priority, x, y, path)` (`0x4079B0`): file-backed sprite load
    /// registered as a regular texture object.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_animation(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
        source: &[u8],
        user_reader: Option<UserFileReader<'_>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<Option<Vec<u8>>> {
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
        let parent = self.parent_placement(target_manager, &canonical_name);
        if let Some((x, y)) = sprite_position(
            x_tok,
            y_tok,
            image.surface.width,
            image.surface.height,
            parent,
            true,
        )? {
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

    /// `CreateFrame(name, priority, x, y, color, image)` (`0x408A50` -> `0x452EB0` -> `0x412880`):
    /// builds a `(w + 16) × (h + 16)` feathered border around `image` using 4 in-place 3×3 box-blur
    /// passes over an initial alpha-127 inset fill, then blits `image` at `(8, 8)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_frame(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
        color_tok: &[u8],
        source: &[u8],
        user_reader: Option<UserFileReader<'_>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<Option<Vec<u8>>> {
        if name.is_empty() || source.is_empty() || color_tok.is_empty() {
            return Ok(None);
        }
        let (rgb, _) = read_color(color_tok, false)?;
        let frame_px_zero = [
            (rgb & 0xFF) as u8,
            ((rgb >> 8) & 0xFF) as u8,
            ((rgb >> 16) & 0xFF) as u8,
            0u8,
        ];
        let frame_px_fill = [frame_px_zero[0], frame_px_zero[1], frame_px_zero[2], 127u8];

        let Some((image, gallery)) = (match self.file_image(source, true, user_reader)? {
            Some(found) => Some(found),
            None => self.named_image(scope, source).map(|img| (img, None)),
        }) else {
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

        let src = &image.surface;
        if src.width <= 0 || src.height <= 0 {
            return Ok(gallery);
        }
        let dst_w = src.width.saturating_add(16);
        let dst_h = src.height.saturating_add(16);
        let backing_w = (i64::from(dst_w) + 3) & !3;
        let mut dst = ImageSurface::allocate(dst_w, dst_h, backing_w, true)?;
        for chunk in dst.pixels.as_chunks_mut::<4>().0 {
            *chunk = frame_px_zero;
        }
        let w = dst_w as usize;
        let h = dst_h as usize;
        let stride = dst.stride;
        for y in 4..(h - 4) {
            let row = y * stride;
            for x in 4..(w - 4) {
                let p = row + x * 4;
                dst.pixels[p..p + 4].copy_from_slice(&frame_px_fill);
            }
        }
        // Native `0x412880`: 4 in-place passes of 3×3 neighborhood average across the entire
        // `[0..w, 0..h)` surface, dividing each pixel by its actual in-bounds neighbor count (4/6/9).
        if w > 4 && h > 4 {
            for _ in 0..4 {
                for y in 0..h {
                    let y0 = y.saturating_sub(1);
                    let y1 = (y + 1).min(h - 1);
                    for x in 0..w {
                        let x0 = x.saturating_sub(1);
                        let x1 = (x + 1).min(w - 1);
                        let mut sum = [0u32; 4];
                        let mut count = 0u32;
                        for oy in y0..=y1 {
                            let row = oy * stride;
                            for ox in x0..=x1 {
                                let p = row + ox * 4;
                                sum[0] += u32::from(dst.pixels[p]);
                                sum[1] += u32::from(dst.pixels[p + 1]);
                                sum[2] += u32::from(dst.pixels[p + 2]);
                                sum[3] += u32::from(dst.pixels[p + 3]);
                                count += 1;
                            }
                        }
                        let out = y * stride + x * 4;
                        dst.pixels[out] = (sum[0] / count) as u8;
                        dst.pixels[out + 1] = (sum[1] / count) as u8;
                        dst.pixels[out + 2] = (sum[2] / count) as u8;
                        dst.pixels[out + 3] = (sum[3] / count) as u8;
                    }
                }
            }
        }
        let src_w = src.width as usize;
        let src_h = src.height as usize;
        for sy in 0..src_h {
            let src_row = sy * src.stride;
            let dst_row = (sy + 8) * stride + 8 * 4;
            for sx in 0..src_w {
                let sp = src_row + sx * 4;
                let dp = dst_row + sx * 4;
                dst.pixels[dp] = src.pixels[sp];
                dst.pixels[dp + 1] = src.pixels[sp + 1];
                dst.pixels[dp + 2] = src.pixels[sp + 2];
                dst.pixels[dp + 3] = if src.has_alpha {
                    src.pixels[sp + 3]
                } else {
                    255
                };
            }
        }

        let parent = self.parent_placement(target_manager, &canonical_name);
        if let Some((x, y)) = sprite_position(x_tok, y_tok, dst.width, dst.height, parent, true)? {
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
                        source: TextureSource::Screen,
                        source_path: None,
                        surface: Rc::new(dst),
                        filter: SurfaceFilter::default(),
                    })
                },
            );
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
        }
        Ok(gallery)
    }

    /// `CreateStencil(name, priority, x, y, image, inherit_position)` (`0x409000`):
    /// builds a binary alpha stencil mask (`alpha != 0` -> `0xFFFFFFFF`, else `0x00000000`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_stencil(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
        source: &[u8],
        inherit_tok: Option<&[u8]>,
        user_reader: Option<UserFileReader<'_>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let Some(image) = self.mask_image_source(scope, source, user_reader)? else {
            return Ok(());
        };
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }
        let src = &image.surface;
        if src.width <= 0 || src.height <= 0 {
            return Ok(());
        }
        let backing_w = (i64::from(src.width) + 3) & !3;
        let mut stencil = ImageSurface::allocate(src.width, src.height, backing_w, true)?;
        let w = src.width as usize;
        let h = src.height as usize;
        for y in 0..h {
            let sr = y * src.stride;
            let dr = y * stencil.stride;
            for x in 0..w {
                let sp = sr + x * 4;
                let dp = dr + x * 4;
                let opaque = !src.has_alpha || src.pixels[sp + 3] != 0;
                let px = if opaque {
                    [255, 255, 255, 255]
                } else {
                    [0, 0, 0, 0]
                };
                stencil.pixels[dp..dp + 4].copy_from_slice(&px);
            }
        }
        let loaded = LoadedImage {
            source: TextureSource::Screen,
            source_path: None,
            surface: Rc::new(stencil),
            filter: SurfaceFilter::default(),
        };
        let parent = self.parent_placement(target_manager, &canonical_name);
        let inherit_position = inherit_tok.is_some_and(|v| v.eq_ignore_ascii_case(b"true"));
        if let Some((x, y)) = sprite_position(
            x_tok,
            y_tok,
            loaded.surface.width,
            loaded.surface.height,
            parent,
            true,
        )? {
            self.insert_object(
                target_manager,
                &canonical_name,
                Kind::Mask,
                decimal(priority),
                x,
                y,
                audio,
                |mut node| {
                    node.inherit_position = inherit_position;
                    Object::Mask {
                        node,
                        image: loaded,
                        inherit_position,
                    }
                },
            );
        } else {
            self.remove_at(target_manager, &canonical_name, audio);
        }
        Ok(())
    }

    /// `SetComposite(target, x, y, image)` (`0x40E530` -> `0x4430E0`):
    ///
    /// Compatibility decision: native `0x4430E0` contains an inline-MMX bug that copies raw 32-bit
    /// source-row pointer addresses instead of dereferencing pixels and shifts width right by 2,
    /// and is uncalled in all 260 shipped scripts. We instead perform clean clamped copy-on-write
    /// BGRA pixel blitting of `image` onto each matched `Texture`/`Image`/`Mask` target at `(x, y)`,
    /// promoting the target surface to `TextureSource::Screen` so snapshots persist the result.
    pub(crate) fn set_composite(
        &mut self,
        scope: SceneScope<'_>,
        target: &[u8],
        x_tok: &[u8],
        y_tok: &[u8],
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
        let Some(src_image) = self.mask_image_source(scope, source, user_reader)? else {
            return Ok(());
        };
        let dx = decimal(x_tok);
        let dy = decimal(y_tok);
        for id in ids {
            match self.objects.get_mut(&id) {
                Some(Object::Texture(tex)) => {
                    if blit_composite_surface(&mut tex.surface, &src_image.surface, dx, dy) {
                        tex.source = TextureSource::Screen;
                        tex.source_path = None;
                        tex.filter.reset();
                        tex.node.invalidate_spans();
                    }
                }
                Some(Object::Image { image, .. }) | Some(Object::Mask { image, .. }) => {
                    if blit_composite_surface(&mut image.surface, &src_image.surface, dx, dy) {
                        image.source = TextureSource::Screen;
                        image.source_path = None;
                        image.filter.reset();
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn blit_composite_surface(
    dst_rc: &mut Rc<ImageSurface>,
    src: &ImageSurface,
    dx: i32,
    dy: i32,
) -> bool {
    let dst_w = i64::from(dst_rc.width);
    let dst_h = i64::from(dst_rc.height);
    let src_w = i64::from(src.width);
    let src_h = i64::from(src.height);
    if dst_w <= 0 || dst_h <= 0 || src_w <= 0 || src_h <= 0 {
        return false;
    }
    let x0 = i64::from(dx).max(0);
    let y0 = i64::from(dy).max(0);
    let x1 = (i64::from(dx) + src_w).min(dst_w);
    let y1 = (i64::from(dy) + src_h).min(dst_h);
    if x0 >= x1 || y0 >= y1 {
        return false;
    }
    if Rc::strong_count(dst_rc) > 1 {
        *dst_rc = Rc::new(dst_rc.clone_fresh());
    }
    let dst = Rc::get_mut(dst_rc).expect("unique surface rc");
    if !dst.has_alpha && src.has_alpha {
        for px in dst.pixels.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        dst.has_alpha = true;
    }
    let copy_w = (x1 - x0) as usize;
    let src_x0 = (x0 - i64::from(dx)) as usize;
    let dst_x0 = x0 as usize;
    for y in y0..y1 {
        let sy = (y - i64::from(dy)) as usize;
        let dy_u = y as usize;
        let sr = sy * src.stride + src_x0 * 4;
        let dr = dy_u * dst.stride + dst_x0 * 4;
        for col in 0..copy_w {
            let sp = sr + col * 4;
            let dp = dr + col * 4;
            dst.pixels[dp] = src.pixels[sp];
            dst.pixels[dp + 1] = src.pixels[sp + 1];
            dst.pixels[dp + 2] = src.pixels[sp + 2];
            dst.pixels[dp + 3] = if src.has_alpha {
                src.pixels[sp + 3]
            } else {
                255
            };
        }
    }
    dst.mark_dirty();
    true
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
