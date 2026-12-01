use crate::npa::{Archive, Member, MemberStream};
use anyhow::{bail, ensure, Context, Result};
use encoding_rs::SHIFT_JIS;
use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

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
    archives: Vec<(Vec<u8>, Archive)>,
}

impl Vfs {
    pub fn mount(root: &Path) -> Result<Self> {
        let mut files = Vec::new();
        for item in fs::read_dir(root).with_context(|| format!("opening {}", root.display()))? {
            let item = item?;
            if item.file_type()?.is_file() {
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
                archives.push((archive_path(&guest_bytes(basename)?), archive));
            }
        }
        Ok(Self {
            root: root.to_owned(),
            archives,
        })
    }

    pub fn archives(&self) -> impl Iterator<Item = &Archive> {
        self.archives.iter().map(|(_, archive)| archive)
    }

    pub fn resolve(&self, requested: &[u8]) -> Result<Asset<'_>> {
        self.find(requested)?
            .with_context(|| format!("guest file not found: {}", display_bytes(requested)))
    }

    pub(crate) fn find(&self, requested: &[u8]) -> Result<Option<Asset<'_>>> {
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
            if let Some(member) = archive.lookup(key) {
                return Ok(Some(Asset::Packed(archive, member)));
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
pub enum Asset<'a> {
    Loose(PathBuf),
    Packed(&'a Archive, &'a Member),
}

impl Asset<'_> {
    pub fn read_all(&self) -> Result<Vec<u8>> {
        match self {
            Self::Loose(path) => fs::read(path).with_context(|| format!("reading {self}")),
            Self::Packed(archive, member) => archive
                .read_all(member)
                .with_context(|| format!("reading {self}")),
        }
    }

    pub fn open_stream(&self) -> io::Result<AssetStream> {
        match self {
            Self::Loose(path) => File::open(path).map(AssetStream::Loose),
            Self::Packed(archive, member) => archive.open_stream(member).map(AssetStream::Packed),
        }
    }
}

impl fmt::Display for Asset<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loose(path) => write!(f, "{}", path.display()),
            Self::Packed(archive, member) => write!(
                f,
                "{} :: {}",
                archive.path.display(),
                display_bytes(&member.name)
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
