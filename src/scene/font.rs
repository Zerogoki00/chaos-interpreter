use super::color::read_color;
use super::{integer_token, Kind, Object, Scene, SceneScope};
use crate::sound::AudioBackend;
use crate::vfs::guest_char_width;
use anyhow::{ensure, Context, Result};

/// Operands after NSS binding. The name, face and roster use the string reader.
#[derive(Debug, PartialEq)]
pub struct FontArgs {
    pub name: Vec<u8>,
    pub face: Option<Vec<u8>>,
    pub size: Vec<u8>,
    pub fill: Vec<u8>,
    pub outline: Vec<u8>,
    pub weight: Vec<u8>,
    pub direction: Vec<u8>,
    pub roster: Option<Vec<u8>>,
}

impl FontArgs {
    pub fn operands(&self) -> [&[u8]; 8] {
        [
            &self.name,
            self.face.as_deref().unwrap_or_default(),
            &self.size,
            &self.fill,
            &self.outline,
            &self.weight,
            &self.direction,
            self.roster.as_deref().unwrap_or_default(),
        ]
    }
}

#[derive(Debug)]
pub struct Font {
    pub(crate) node: crate::scene::Node,
    pub face: Vec<u8>,
    pub size: i32,
    pub fill_rgb: u32,
    pub outline_rgb: u32,
    pub weight: i32,
    pub direction: u32,
    pub glyphs: Vec<FontGlyph>,
}

#[derive(Debug)]
pub struct FontGlyph {
    /// The one- or two-byte guest character passed to the native cache.
    pub code: u16,
    /// Each roster occurrence receives its own nonzero handle in the scene.
    pub handle: u64,
}

impl Scene {
    pub(crate) fn load_font(
        &mut self,
        scope: SceneScope<'_>,
        args: &FontArgs,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let roster = args
            .roster
            .as_deref()
            .context("missing LoadFont argument 8")?;
        let Some(size) = integer_token(&args.size) else {
            return Ok(());
        };
        if args.name.is_empty() || args.fill.is_empty() || args.outline.is_empty() {
            return Ok(());
        }
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, &args.name)?
        else {
            return Ok(());
        };
        let face = args
            .face
            .as_deref()
            .context("missing LoadFont argument 2")?;
        ensure!(
            face.len() < 32,
            "LoadFont face exceeds the native 32-byte field"
        );
        let (fill_rgb, _) = read_color(&args.fill, false)?;
        let (outline_rgb, _) = read_color(&args.outline, false)?;
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }

        let mut glyphs = Vec::new();
        let mut handle = self.last_glyph_handle;
        let mut bytes = roster;
        while !bytes.is_empty() {
            let (glyph, rest) = bytes.split_at(guest_char_width(bytes, 0));
            let code = match *glyph {
                [high, low] => u16::from_be_bytes([high, low]),
                [single] => u16::from(single),
                _ => unreachable!(),
            };
            handle = handle
                .checked_add(1)
                .context("font glyph handles exhausted")?;
            glyphs.push(FontGlyph { code, handle });
            bytes = rest;
        }
        self.insert_object(
            target_manager,
            &canonical_name,
            Kind::Font,
            0,
            0,
            0,
            audio,
            |node| {
                Object::Font(Font {
                    node,
                    face: face.into(),
                    size,
                    fill_rgb,
                    outline_rgb,
                    weight: parse_weight(&args.weight),
                    direction: parse_direction(&args.direction),
                    glyphs,
                })
            },
        );
        self.last_glyph_handle = handle;
        Ok(())
    }
}

pub(crate) fn parse_weight(token: &[u8]) -> i32 {
    const WEIGHTS: &[(&[u8], i32)] = &[
        (b"DONTCARE", 0),
        (b"THIN", 100),
        (b"EXTRALIGHT", 200),
        (b"LIGHT", 300),
        (b"NORMAL", 400),
        (b"MEDIUM", 500),
        (b"SEMIBOLD", 600),
        (b"BOLD", 700),
        (b"EXTRABOLD", 800),
        (b"HEAVY", 900),
    ];
    let upper = token.to_ascii_uppercase();
    WEIGHTS
        .iter()
        .find(|(prefix, _)| upper.starts_with(prefix))
        .map_or_else(
            || integer_token(token).unwrap_or(400),
            |&(_, weight)| weight,
        )
}

pub(crate) fn parse_direction(token: &[u8]) -> u32 {
    match token.to_ascii_uppercase().as_slice() {
        b"LEFT" => 0x0001,
        b"RIGHT" => 0x0010,
        b"DOWN" => 0x0100,
        b"UP" => 0x1000,
        b"LEFTDOWN" => 0x0101,
        b"LEFTUP" => 0x1001,
        b"RIGHTDOWN" => 0x0110,
        b"RIGHTUP" => 0x1010,
        b"AROUND" => 0x1111,
        _ => 0,
    }
}

impl std::ops::Deref for Font {
    type Target = crate::scene::Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}
