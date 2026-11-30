mod color;
mod fade;
mod font;
mod position;
mod texture;

use crate::sound::Sounds;
use crate::vfs::{display_bytes, Vfs};
use anyhow::{bail, ensure, Context, Result};
pub use color::{ColorArgs, ColorRect, SolidSurface};
pub use fade::FadeArgs;
pub use font::{Font, FontArgs, FontGlyph};
use position::sprite_position;
pub use texture::{Texture, TextureArgs};

pub(crate) fn matches_target(name: &[u8], alias: Option<&[u8]>, target: &[u8]) -> bool {
    match target.strip_prefix(b"@") {
        Some(wanted) => alias.unwrap_or_default() == wanted,
        None => !target.is_empty() && name == target,
    }
}

pub struct Scene<'a> {
    vfs: &'a Vfs,
    pub(crate) sounds: Sounds<'a>,
    rectangles: Vec<ColorRect>,
    textures: Vec<Texture<'a>>,
    fonts: Vec<Font>,
    last_glyph_handle: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sound,
    Rectangle,
    Texture,
    Font,
}

/// The fields shared by the targets of root-scene commands.
struct ObjectMut<'a> {
    name: &'a [u8],
    alias: &'a mut Option<Vec<u8>>,
    locked: &'a mut bool,
    opacity: Option<&'a mut u8>,
    kind: Kind,
}

impl ObjectMut<'_> {
    fn matches(&self, target: &[u8]) -> bool {
        matches_target(self.name, self.alias.as_deref(), target)
    }
}

impl<'a> Scene<'a> {
    pub fn new(vfs: &'a Vfs) -> Self {
        Self {
            vfs,
            sounds: Sounds::new(vfs),
            rectangles: Vec::new(),
            textures: Vec::new(),
            fonts: Vec::new(),
            last_glyph_handle: 0,
        }
    }

    pub fn sounds(&self) -> &Sounds<'a> {
        &self.sounds
    }

    pub fn rectangles(&self) -> &[ColorRect] {
        &self.rectangles
    }

    pub fn rectangle(&self, target: &[u8]) -> Option<&ColorRect> {
        self.rectangles
            .iter()
            .find(|rect| matches_target(&rect.name, rect.alias.as_deref(), target))
    }

    pub fn textures(&self) -> &[Texture<'a>] {
        &self.textures
    }

    pub fn texture(&self, target: &[u8]) -> Option<&Texture<'a>> {
        self.textures
            .iter()
            .find(|texture| matches_target(&texture.name, texture.alias.as_deref(), target))
    }

    pub fn fonts(&self) -> &[Font] {
        &self.fonts
    }

    pub fn font(&self, target: &[u8]) -> Option<&Font> {
        self.fonts
            .iter()
            .find(|font| matches_target(&font.name, font.alias.as_deref(), target))
    }

    fn objects_mut(&mut self) -> impl Iterator<Item = ObjectMut<'_>> + use<'_, 'a> {
        let sounds = self.sounds.objects.iter_mut().map(|sound| ObjectMut {
            name: &sound.name,
            alias: &mut sound.alias,
            locked: &mut sound.locked,
            opacity: None,
            kind: Kind::Sound,
        });
        let rectangles = self.rectangles.iter_mut().map(|rect| ObjectMut {
            name: &rect.name,
            alias: &mut rect.alias,
            locked: &mut rect.locked,
            opacity: Some(&mut rect.opacity),
            kind: Kind::Rectangle,
        });
        let textures = self.textures.iter_mut().map(|texture| ObjectMut {
            name: &texture.name,
            alias: &mut texture.alias,
            locked: &mut texture.locked,
            opacity: Some(&mut texture.opacity),
            kind: Kind::Texture,
        });
        let fonts = self.fonts.iter_mut().map(|font| ObjectMut {
            name: &font.name,
            alias: &mut font.alias,
            locked: &mut font.locked,
            opacity: None,
            kind: Kind::Font,
        });
        sounds.chain(rectangles).chain(textures).chain(fonts)
    }

    fn locked(&mut self, name: &[u8]) -> bool {
        self.objects_mut().any(|o| o.name == name && *o.locked)
    }

    fn remove(&mut self, name: &[u8]) {
        self.sounds.objects.retain(|s| s.name != name);
        self.rectangles.retain(|r| r.name != name);
        self.textures.retain(|t| t.name != name);
        self.fonts.retain(|f| f.name != name);
    }

    pub(crate) fn create_sound(&mut self, name: &[u8], category: &[u8], path: &[u8]) -> Result<()> {
        if let Some(sound) = self.sounds.load(name, category, path)? {
            if !self.locked(name) {
                self.remove(name);
                self.sounds.objects.push(sound);
            }
        }
        Ok(())
    }

    pub(crate) fn create_color(&mut self, args: &ColorArgs) -> Result<()> {
        let Some(surface) = args.surface()? else {
            return Ok(());
        };
        if args.name.is_empty() {
            return Ok(());
        }
        exact_target(&args.name)?;
        ensure!(
            !args.name.starts_with(b"@"),
            "creating a rectangle by alias is pending"
        );
        if self.locked(&args.name) {
            return Ok(());
        }
        // A failed placement discards the new node after the old node has been removed.
        let position = sprite_position(&args.x, &args.y, surface.width, surface.height)?;
        self.remove(&args.name);
        if let Some((x, y)) = position {
            self.rectangles.push(ColorRect {
                name: args.name.clone(),
                alias: None,
                locked: false,
                priority: args.priority_value(),
                x,
                y,
                surface,
                opacity: 255,
            });
        }
        Ok(())
    }

    pub(crate) fn set_loop_point(
        &mut self,
        target: &[u8],
        start_ms: i32,
        end_ms: i32,
    ) -> Result<()> {
        ensure!(
            !self
                .objects_mut()
                .any(|o| o.matches(target) && o.kind != Kind::Sound),
            "SetLoopPoint requires a sound target"
        );
        self.sounds.set_loop_point(target, start_ms, end_ms)
    }

    pub(crate) fn set_alias(&mut self, target: &[u8], alias: Option<&[u8]>) -> Result<()> {
        if target.is_empty() {
            return Ok(());
        }
        exact_target(target)?;
        let alias = alias.context("missing SetAlias argument 2")?;
        // The native handler uses @alias as a selector to clear owners before looking up the target.
        exact_target(alias)?;
        for object in self.objects_mut() {
            if object.alias.as_deref() == Some(alias) {
                *object.alias = None;
            }
        }
        for object in self.objects_mut().filter(|o| o.matches(target)) {
            *object.alias = (!alias.is_empty()).then(|| alias.into());
        }
        Ok(())
    }

    pub(crate) fn request(&mut self, target: &[u8], verb: Option<&[u8]>) -> Result<()> {
        exact_target(target)?;
        let word = verb.and_then(|bytes| bytes.split(|b| matches!(b, b' ' | b'\t' | 0)).next());
        for object in self.objects_mut().filter(|o| o.matches(target)) {
            let word = word.context("missing Request argument 2")?;
            match word {
                b"Lock" => *object.locked = true,
                b"UnLock" => *object.locked = false,
                b"Play" | b"Stop" | b"Pause" | b"Resume" | b"CompulsorySuspend"
                | b"EntrustSuspend"
                    if object.kind == Kind::Sound =>
                {
                    bail!("sound request {} is pending", display_bytes(word))
                }
                // Native type-5 color surfaces ignore Smoothing.
                b"NormalRender" | b"AddRender" | b"SubRender" | b"UnSmoothing"
                    if object.kind == Kind::Rectangle =>
                {
                    bail!("rectangle request {} is pending", display_bytes(word))
                }
                b"NormalRender" | b"AddRender" | b"SubRender" | b"Smoothing" | b"UnSmoothing"
                    if object.kind == Kind::Texture =>
                {
                    bail!("texture request {} is pending", display_bytes(word))
                }
                // Font nodes keep the common request callback, which ignores these verbs.
                b"Erase" | b"Enter" if object.kind == Kind::Font => {}
                b"Erase" | b"Enter" | b"Disused" | b"Hideable" => {
                    let kind = match object.kind {
                        Kind::Sound => "sound",
                        Kind::Rectangle => "rectangle",
                        Kind::Texture => "texture",
                        Kind::Font => "font",
                    };
                    bail!("{kind} request {} is pending", display_bytes(word))
                }
                _ => {}
            }
        }
        Ok(())
    }
}

pub(crate) fn exact_target(target: &[u8]) -> Result<()> {
    ensure!(
        !target.contains(&b'*') && !target.contains(&b'/'),
        "scene hierarchy and wildcard selection are pending for {:?}",
        display_bytes(target)
    );
    Ok(())
}

// The native integer-token check accepts signs anywhere. Its caller then uses atol.
fn integer_token(s: &[u8]) -> Option<i32> {
    (!s.is_empty()
        && s.iter()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-')))
    .then(|| decimal(s))
}

fn decimal(mut s: &[u8]) -> i32 {
    // The CRT also treats vertical tab as leading whitespace.
    while let Some((b' ' | b'\t'..=b'\r', rest)) = s.split_first() {
        s = rest;
    }
    let negative = s.starts_with(b"-");
    let digits = s
        .strip_prefix(b"-")
        .or_else(|| s.strip_prefix(b"+"))
        .unwrap_or(s);
    let mut result = 0i32;
    for &c in digits.iter().take_while(|c| c.is_ascii_digit()) {
        let digit = i32::from(c - b'0');
        result = result
            .saturating_mul(10)
            .saturating_add(if negative { -digit } else { digit });
    }
    result
}
