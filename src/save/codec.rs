use super::schema::{SavedValue, SavedVar};
use crate::image::ImageSurface;
use crate::vfs::display_bytes;
use anyhow::{bail, ensure, Context, Result};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::io::{Read, Write};

/// Safety cap for inline `SCREEN`/`VIDEO`/`UserFile` image surfaces decoded from untrusted JSON.
pub(super) const MAX_INLINE_IMAGE_DIM: i32 = 16_384;
const MAX_INLINE_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

/// Lossless JSON encoding for raw guest CP932 byte strings.
///
/// Valid UTF-8 sequences serialize as plain JSON strings; arbitrary non-UTF-8 byte sequences
/// (such as CP932 Japanese text and paths) serialize as `{"hex": "..."}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GuestBytes(pub Vec<u8>);

impl GuestBytes {
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for GuestBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl From<&[u8]> for GuestBytes {
    fn from(bytes: &[u8]) -> Self {
        Self(bytes.to_vec())
    }
}

#[derive(Serialize, Deserialize)]
struct HexBytes {
    hex: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GuestBytesRepr {
    Utf8(String),
    Hex(HexBytes),
}

impl Serialize for GuestBytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match std::str::from_utf8(&self.0) {
            Ok(text) => serializer.serialize_str(text),
            Err(_) => HexBytes {
                hex: hex::encode(&self.0),
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for GuestBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        match GuestBytesRepr::deserialize(deserializer)? {
            GuestBytesRepr::Utf8(text) => Ok(Self(text.into_bytes())),
            GuestBytesRepr::Hex(HexBytes { hex }) => hex::decode(&hex)
                .map(Self)
                .map_err(serde::de::Error::custom),
        }
    }
}

pub(super) fn validate_finite_vars(vars: &[SavedVar]) -> Result<()> {
    for var in vars {
        if let SavedValue::Number(n) = var.value {
            ensure!(
                n.is_finite(),
                "cannot serialize non-finite numeric variable {:?}",
                display_bytes(&var.name.0)
            );
        }
    }
    Ok(())
}

pub(super) fn encode_inline_surface(surface: &ImageSurface) -> Result<String> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    let row_bytes = (surface.width.max(0) as usize) * 4;
    if surface.stride == row_bytes {
        encoder
            .write_all(&surface.pixels)
            .context("compressing inline snapshot image")?;
    } else {
        for y in 0..surface.height.max(0) as usize {
            let start = y * surface.stride;
            encoder
                .write_all(&surface.pixels[start..start + row_bytes])
                .context("compressing inline snapshot image row")?;
        }
    }
    let compressed = encoder
        .finish()
        .context("finalizing inline snapshot image")?;
    Ok(base64_encode(&compressed))
}

pub(super) fn decode_inline_surface(
    width: i32,
    height: i32,
    has_alpha: bool,
    pixels_zlib_b64: &str,
) -> Result<ImageSurface> {
    ensure!(
        width > 0 && height > 0 && width <= MAX_INLINE_IMAGE_DIM && height <= MAX_INLINE_IMAGE_DIM,
        "invalid inline image dimensions ({width}x{height})"
    );
    let byte_len = u64::from(width as u32)
        .saturating_mul(u64::from(height as u32))
        .saturating_mul(4);
    ensure!(
        byte_len <= MAX_INLINE_IMAGE_BYTES,
        "inline image size ({width}x{height}) exceeds safety limit"
    );
    let mut surface = ImageSurface::allocate(width, height, i64::from(width), has_alpha)?;
    let expected = surface.pixels.len();
    let compressed = base64_decode(pixels_zlib_b64)?;
    let mut decoder = ZlibDecoder::new(compressed.as_slice()).take(expected as u64 + 1);
    let mut decoded = Vec::with_capacity(expected);
    decoder
        .read_to_end(&mut decoded)
        .context("decompressing inline snapshot image")?;
    ensure!(
        decoded.len() == expected,
        "inline snapshot image length mismatch: expected {expected}, got {}",
        decoded.len()
    );
    surface.pixels = decoded;
    Ok(surface)
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(super) fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(super) fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let bytes = input.as_bytes();
    ensure!(bytes.len().is_multiple_of(4), "invalid base64 length");
    let decode_char = |b: u8| -> Result<u32> {
        match b {
            b'A'..=b'Z' => Ok(u32::from(b - b'A')),
            b'a'..=b'z' => Ok(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Ok(u32::from(b - b'0' + 52)),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => bail!("invalid base64 byte {b:#04x}"),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let c0 = decode_char(chunk[0])?;
        let c1 = decode_char(chunk[1])?;
        if chunk[2] == b'=' {
            ensure!(is_last && chunk[3] == b'=', "invalid base64 padding");
            let triple = (c0 << 18) | (c1 << 12);
            out.push(((triple >> 16) & 0xff) as u8);
        } else if chunk[3] == b'=' {
            ensure!(is_last, "invalid base64 padding");
            let c2 = decode_char(chunk[2])?;
            let triple = (c0 << 18) | (c1 << 12) | (c2 << 6);
            out.push(((triple >> 16) & 0xff) as u8);
            out.push(((triple >> 8) & 0xff) as u8);
        } else {
            let c2 = decode_char(chunk[2])?;
            let c3 = decode_char(chunk[3])?;
            let triple = (c0 << 18) | (c1 << 12) | (c2 << 6) | c3;
            out.push(((triple >> 16) & 0xff) as u8);
            out.push(((triple >> 8) & 0xff) as u8);
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}
