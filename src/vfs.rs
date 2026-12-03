use crate::npa::{Archive, Member, MemberStream};
use anyhow::{bail, ensure, Context, Result};
use encoding_rs::SHIFT_JIS;
use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub fn guest_bytes(text: &str) -> Result<Cow<'_, [u8]>> {
    let (bytes, _, errors) = SHIFT_JIS.encode(text);
    ensure!(!errors, "path cannot be encoded in CP932: {text}");
    Ok(bytes)
}

pub fn display_bytes(bytes: &[u8]) -> Cow<'_, str> {
    SHIFT_JIS.decode_without_bom_handling(bytes).0
}

pub(crate) fn guest_char_width(bytes: &[u8], offset: usize) -> usize {
    if matches!(bytes[offset], 0x81..=0x9f | 0xe0..=0xfc) && offset + 1 < bytes.len() {
        2
    } else {
        1
    }
}

/// Canonical cache key matching VFS separator, `file:` prefix, and CP932-aware ASCII case rules.
pub(crate) fn normalize_guest_path(path: &[u8]) -> Vec<u8> {
    let path = path.strip_prefix(b"file:").unwrap_or(path);
    let mut normalized = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        while i < path.len() && guest_char_width(path, i) == 1 && matches!(path[i], b'/' | b'\\') {
            i += 1;
        }
        let start = i;
        while i < path.len() {
            let w = guest_char_width(path, i);
            if w == 1 && matches!(path[i], b'/' | b'\\') {
                break;
            }
            i += w;
        }
        let component = &path[start..i];
        if component.is_empty() || component == b"." {
            continue;
        }
        if !normalized.is_empty() {
            normalized.push(b'/');
        }
        let mut j = 0;
        while j < component.len() {
            let w = guest_char_width(component, j);
            if w == 1 {
                normalized.push(component[j].to_ascii_lowercase());
            } else {
                normalized.extend_from_slice(&component[j..j + w]);
            }
            j += w;
        }
    }
    normalized
}

fn archive_path(path: &[u8]) -> Vec<u8> {
    let mut folded = path.to_vec();
    for (i, b) in folded.iter_mut().enumerate() {
        if *b == b'/' {
            *b = b'\\';
        } else if i == 0 || path[i - 1] < 0x81 {
            *b = b.to_ascii_lowercase();
        }
    }
    folded
}

pub struct Vfs {
    root: PathBuf,
    archives: Vec<(Vec<u8>, Arc<Archive>)>,
}

impl Vfs {
    pub fn mount(root: &Path) -> Result<Arc<Self>> {
        let mut files = Vec::new();
        for item in fs::read_dir(root).with_context(|| format!("opening {}", root.display()))? {
            let item = item?;
            let ft = item.file_type()?;
            if ft.is_file()
                || (ft.is_symlink() && fs::metadata(item.path()).is_ok_and(|m| m.is_file()))
            {
                files.push(item.path());
            }
        }
        // Define a reproducible mount order on hosts with different directory enumeration.
        files.sort();
        let mut archives = Vec::new();
        for path in files {
            if let Some(archive) =
                Archive::probe(&path).with_context(|| format!("probing {}", path.display()))?
            {
                let basename = path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .context("invalid archive filename")?;
                archives.push((archive_path(&guest_bytes(basename)?), Arc::new(archive)));
            }
        }
        Ok(Arc::new(Self {
            root: root.to_owned(),
            archives,
        }))
    }

    pub fn archives(&self) -> impl Iterator<Item = &Archive> {
        self.archives.iter().map(|(_, archive)| archive.as_ref())
    }

    pub fn resolve(&self, requested: &[u8]) -> Result<Asset> {
        self.find(requested)?
            .with_context(|| format!("guest file not found: {}", display_bytes(requested)))
    }

    pub fn has_asset(&self, requested: &[u8]) -> Result<bool> {
        Ok(self.find(requested)?.is_some())
    }

    pub(crate) fn find(&self, requested: &[u8]) -> Result<Option<Asset>> {
        let path = requested.strip_prefix(b"file:").unwrap_or(requested);
        ensure!(!path.is_empty() && !path.contains(&0), "invalid guest path");
        let normalized = archive_path(path);
        let start = normalized
            .iter()
            .position(|&b| b != b'.' && b != b'\\')
            .unwrap_or(normalized.len());
        let (hint, key) = match normalized[start..].iter().position(|&b| b == b'\\') {
            Some(i) => (&normalized[start..start + i], &normalized[start + i + 1..]),
            None => (&[][..], normalized.as_slice()),
        };
        let preferred = self
            .archives
            .iter()
            .filter(|(name, _)| name.starts_with(hint));
        let rest = self
            .archives
            .iter()
            .filter(|(name, _)| !name.starts_with(hint));
        for (_, archive) in preferred.chain(rest) {
            if let Some(member) = archive.lookup_index(key) {
                return Ok(Some(Asset::Packed(PackedAsset {
                    archive: Arc::clone(archive),
                    member,
                })));
            }
        }
        Ok(self.find_loose(path)?.map(Asset::Loose))
    }

    /// DirectShow scene movies open a filesystem path even when an NPA contains the same name.
    pub(crate) fn find_loose(&self, path: &[u8]) -> Result<Option<PathBuf>> {
        ensure!(!path.is_empty() && !path.contains(&0), "invalid guest path");
        // Decode before splitting: 0x5c is also a valid CP932 trail byte.
        let text = SHIFT_JIS
            .decode_without_bom_handling_and_without_replacement(path)
            .context("invalid CP932 loose path")?;
        let mut resolved = self.root.clone();
        for component in text
            .split(['/', '\\'])
            .filter(|c| !c.is_empty() && *c != ".")
        {
            ensure!(
                matches!(
                    Path::new(component).components().next(),
                    Some(Component::Normal(_))
                ) && !component.contains(':'),
                "invalid guest path component {component:?}"
            );
            if !fs::metadata(&resolved)?.is_dir() {
                return Ok(None);
            }
            let exact = resolved.join(component);
            if exact.try_exists()? {
                resolved = exact;
                continue;
            }
            let mut matching = None;
            for entry in fs::read_dir(&resolved)
                .with_context(|| format!("opening {}", resolved.display()))?
            {
                let entry = entry?;
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(component))
                {
                    matching = Some(entry.path());
                    break;
                }
            }
            let Some(path) = matching else {
                return Ok(None);
            };
            resolved = path;
        }
        Ok(fs::metadata(&resolved)?.is_file().then_some(resolved))
    }
}

#[derive(Clone)]
pub struct PackedAsset {
    archive: Arc<Archive>,
    member: usize,
}

impl PackedAsset {
    pub fn archive(&self) -> &Archive {
        &self.archive
    }

    pub fn member(&self) -> &Member {
        &self.archive.members()[self.member]
    }
}

impl fmt::Debug for PackedAsset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackedAsset")
            .field("archive", &self.archive.path)
            .field("member", &display_bytes(&self.member().name))
            .finish()
    }
}

#[derive(Clone, Debug)]
pub enum Asset {
    Loose(PathBuf),
    Packed(PackedAsset),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AssetKey {
    Loose(PathBuf),
    Packed(PathBuf, Vec<u8>),
}

impl Asset {
    pub(crate) fn cache_key(&self) -> AssetKey {
        match self {
            Self::Loose(path) => AssetKey::Loose(path.clone()),
            Self::Packed(packed) => {
                AssetKey::Packed(packed.archive().path.clone(), packed.member().name.clone())
            }
        }
    }

    pub fn read_all(&self) -> Result<Vec<u8>> {
        match self {
            Self::Loose(path) => fs::read(path).with_context(|| format!("reading {self}")),
            Self::Packed(packed) => packed
                .archive()
                .read_all(packed.member())
                .with_context(|| format!("reading {self}")),
        }
    }

    pub fn open_stream(&self) -> io::Result<AssetStream> {
        match self {
            Self::Loose(path) => File::open(path).map(AssetStream::Loose),
            Self::Packed(packed) => packed
                .archive()
                .open_stream(packed.member())
                .map(AssetStream::Packed),
        }
    }
}

impl fmt::Display for Asset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loose(path) => write!(f, "{}", path.display()),
            Self::Packed(packed) => write!(
                f,
                "{} :: {}",
                packed.archive().path.display(),
                display_bytes(&packed.member().name)
            ),
        }
    }
}

pub enum AssetStream {
    Loose(File),
    Packed(MemberStream),
}

impl Read for AssetStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Loose(file) => file.read(buf),
            Self::Packed(stream) => stream.read(buf),
        }
    }
}

impl Seek for AssetStream {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Loose(file) => file.seek(from),
            Self::Packed(stream) => stream.seek(from),
        }
    }
}

impl AssetStream {
    /// Total byte length of the underlying loose file or stored archive member.
    pub fn byte_len(&self) -> io::Result<u64> {
        match self {
            Self::Loose(file) => file.metadata().map(|meta| meta.len()),
            Self::Packed(stream) => Ok(stream.len()),
        }
    }

    /// Translate the original slot callback's signed offset for an end-relative seek.
    pub fn seek_guest_end(&mut self, offset: i32) -> io::Result<u64> {
        let offset = i64::from(offset);
        self.seek(SeekFrom::End(if matches!(self, Self::Packed(_)) {
            -offset
        } else {
            offset
        }))
    }
}

/// The INI section name is the original CP932 spelling of "script".
pub fn boot_path(config: &[u8]) -> Result<&[u8]> {
    const SCRIPT: &[u8] = b"[\x83\x58\x83\x4e\x83\x8a\x83\x76\x83\x67]";
    let mut script = false;
    for line in config.split(|&b| b == b'\n').map(<[u8]>::trim_ascii) {
        if line.starts_with(b"[") {
            script = line == SCRIPT;
        } else if script {
            if let Some(i) = line.iter().position(|&b| b == b'=') {
                if line[..i].trim_ascii().eq_ignore_ascii_case(b"start") {
                    let value = line[i + 1..].trim_ascii();
                    ensure!(!value.is_empty(), "empty NSS start path in system.ini");
                    return Ok(value);
                }
            }
        }
    }
    bail!("missing NSS start path in system.ini")
}

#[cfg(test)]
mod tests {
    use super::normalize_guest_path;

    #[test]
    fn normalize_guest_path_folds_separators_prefix_and_ascii_while_preserving_cp932_trails() {
        assert_eq!(normalize_guest_path(b"nss/boot.nss"), b"nss/boot.nss");
        assert_eq!(normalize_guest_path(b"NSS\\BOOT.NSS"), b"nss/boot.nss");
        assert_eq!(normalize_guest_path(b"./nss/./boot.nss"), b"nss/boot.nss");
        assert_eq!(
            normalize_guest_path(b"file:./NSS\\\\Boot.NSS"),
            b"nss/boot.nss"
        );
        // CP932 0x83 0x5C (ソ) has a backslash trail byte; 0x83 0x41 (ア) and 0x8A 0x4A (開)
        // have uppercase ASCII trail bytes. None may be split or lowercased.
        assert_eq!(
            normalize_guest_path(b"NSS\\\x83\x5c\x83\x41\x8a\x4a.NSS"),
            b"nss/\x83\x5c\x83\x41\x8a\x4a.nss"
        );
        assert_eq!(normalize_guest_path(b""), b"");
        assert_eq!(normalize_guest_path(b"./."), b"");
    }
}
