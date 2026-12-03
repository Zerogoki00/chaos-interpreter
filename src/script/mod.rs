mod call;
mod expression;
mod index;
pub(crate) mod source;
pub mod verify;
pub mod vm;

use crate::vfs::{boot_path, display_bytes, Asset, Vfs};
use anyhow::{ensure, Context, Result};
pub use index::index_file;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Chapter = 1,
    Scene = 2,
    Cut = 4,
    Function = 8,
    Inline = 10,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Formal {
    pub quoted: bool,
    pub name: Vec<u8>,
}

#[derive(Debug)]
pub struct Label {
    pub skip: usize,
    pub box_name: Vec<u8>,
    pub text_id: Vec<u8>,
    pub start: usize,
    pub end: usize,
}

/// Offsets address the original file bytes. The native stored body end is
/// the byte *before* the matching right brace, including on inline frames.
#[derive(Debug)]
pub struct Frame {
    pub kind: Kind,
    pub name: Vec<u8>,
    pub body: usize,
    pub begin: usize,
    pub end: usize,
    pub formals: Vec<Formal>,
    pub skips: Vec<(usize, usize)>,
    pub labels: Vec<Label>,
}

impl Frame {
    fn new(kind: Kind, body: usize, close: usize) -> Self {
        Self {
            kind,
            name: Vec::new(),
            body,
            begin: body,
            end: close - 1,
            formals: Vec::new(),
            skips: Vec::new(),
            labels: Vec::new(),
        }
    }
}

pub struct ScriptFile {
    pub path: Vec<u8>,
    pub bytes: Box<[u8]>,
    pub frames: Vec<Frame>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FrameId {
    pub slot: usize,
    pub frame: usize,
}

pub struct ScriptContext {
    pub files: Vec<Arc<ScriptFile>>,
    pub entry: FrameId,
}

impl ScriptContext {
    pub fn boot(vfs: &Vfs) -> Result<Self> {
        let config = vfs.resolve(b"system/System.ini")?.read_all()?;
        Self::load(vfs, boot_path(&config)?, b"main")
    }

    pub fn load(vfs: &Vfs, root: &[u8], name: &[u8]) -> Result<Self> {
        let files = Self::read_files(vfs, root, vfs.resolve(root)?)?;
        let entry = Self::entry(&files, name).with_context(|| {
            format!(
                "missing NSS entry {:?} in {}",
                display_bytes(name),
                display_bytes(root)
            )
        })?;
        Ok(Self { files, entry })
    }

    fn entry(files: &[Arc<ScriptFile>], name: &[u8]) -> Option<FrameId> {
        files.iter().enumerate().find_map(|(slot, file)| {
            let frame = file
                .frames
                .iter()
                .position(|f| matches!(f.kind, Kind::Chapter | Kind::Scene) && f.name == name)?;
            Some(FrameId { slot, frame })
        })
    }

    fn read_files(vfs: &Vfs, root: &[u8], asset: Asset) -> Result<Vec<Arc<ScriptFile>>> {
        let mut files = Vec::new();
        Self::load_slot(vfs, root, asset, &mut files)?;
        Ok(files)
    }

    fn load_slot(
        vfs: &Vfs,
        path: &[u8],
        asset: Asset,
        files: &mut Vec<Arc<ScriptFile>>,
    ) -> Result<()> {
        ensure!(
            files.len() < 128,
            "exceeded 128 NSS file slots loading {}",
            display_bytes(path)
        );
        let bytes = asset.read_all()?.into_boxed_slice();
        let frames = index_file(&bytes, files.is_empty())
            .with_context(|| format!("indexing {}", display_bytes(path)))?;
        let includes = index::includes(&bytes)
            .with_context(|| format!("reading includes in {}", display_bytes(path)))?;
        files.push(Arc::new(ScriptFile {
            path: path.into(),
            bytes,
            frames,
        }));
        for include in includes {
            // Native `sub_45DF90` (`0x45E0B2`) ignores `-1` from `sub_45BDE0` when an included
            // file is absent (e.g., `nss/boot_第二章.nss` includes the missing
            // `nss/ch02_047_インターミッション０７.nss`).
            if let Some(asset) = vfs
                .find(&include)
                .with_context(|| format!("included from {}", display_bytes(path)))?
            {
                Self::load_slot(vfs, &include, asset, files)
                    .with_context(|| format!("included from {}", display_bytes(path)))?;
            }
        }
        Ok(())
    }

    pub fn frame(&self, id: FrameId) -> &Frame {
        &self.files[id.slot].frames[id.frame]
    }
}
