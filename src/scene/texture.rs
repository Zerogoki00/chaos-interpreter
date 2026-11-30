use super::{decimal, exact_target, sprite_position, Scene};
use crate::image::{decode_image, ImageSurface};
use crate::vfs::{display_bytes, Asset};
use anyhow::{bail, ensure, Context, Result};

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

pub struct Texture<'a> {
    pub name: Vec<u8>,
    pub alias: Option<Vec<u8>>,
    pub locked: bool,
    pub priority: i32,
    pub x: i32,
    pub y: i32,
    pub asset: Asset<'a>,
    pub surface: ImageSurface,
    pub opacity: u8,
}

impl Scene<'_> {
    pub(crate) fn create_texture(&mut self, args: &TextureArgs) -> Result<()> {
        let source = args.source.as_slice();
        if source.is_empty() {
            return Ok(());
        }
        ensure!(
            !matches!(source, b"SCREEN" | b"VIDEO"),
            "CreateTexture {} capture is pending",
            display_bytes(source)
        );
        let Some(asset) = self.vfs.find(source)? else {
            // The native file and named-image lookups can both miss without replacing the target.
            return Ok(());
        };
        let bytes = asset.read_all()?;
        let Some(surface) =
            decode_image(&bytes).with_context(|| format!("loading texture {asset}"))?
        else {
            return Ok(());
        };

        // A successful load records some CGs in the common variable table before registration.
        if records_gallery_progress(source) {
            bail!(
                "CreateTexture gallery progress is pending for {}",
                display_bytes(source)
            );
        }
        if args.name.is_empty() {
            return Ok(());
        }
        exact_target(&args.name)?;
        ensure!(
            !args.name.starts_with(b"@"),
            "creating a texture by alias is pending"
        );
        if self.locked(&args.name) {
            return Ok(());
        }
        let position = sprite_position(&args.x, &args.y, surface.width, surface.height)?;
        self.remove(&args.name);
        if let Some((x, y)) = position {
            self.textures.push(Texture {
                name: args.name.clone(),
                alias: None,
                locked: false,
                priority: decimal(&args.priority),
                x,
                y,
                asset,
                surface,
                opacity: 255,
            });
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
