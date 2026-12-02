use anyhow::{bail, ensure, Context, Result};
use flate2::read::ZlibDecoder;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const HEADER_SIZE: u64 = 41;
const DIRECTORY: u8 = 1;
const FILE: u8 = 2;

#[derive(Debug)]
pub struct Member {
    pub name: Vec<u8>,
    pub is_directory: bool,
    pub directory_id: u32,
    pub offset: u32,
    pub stored_len: u32,
    pub original_len: u32,
    pub hash: u32,
}

pub struct Archive {
    pub path: PathBuf,
    members: Vec<Member>,
    by_hash: HashMap<u32, Vec<usize>>,
    data_start: u64,
    key_product: u32,
    compressed: bool,
    encrypted: bool,
}

fn u32le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

pub fn name_hash(name: &[u8]) -> u32 {
    let base = name
        .iter()
        .fold(0x8765_4321_u32, |v, &b| v.wrapping_sub(b.into()));
    base.wrapping_mul(name.len() as u32)
}

fn byte_sum(word: u32) -> u8 {
    word.to_le_bytes().into_iter().fold(0, u8::wrapping_add)
}

impl Archive {
    /// Probe the signature and version, including on files without an NPA extension.
    pub fn probe(path: &Path) -> Result<Option<Self>> {
        let file = File::open(path)?;
        let file_size = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        let mut header = [0; HEADER_SIZE as usize];
        if file_size < 7 {
            return Ok(None);
        }
        reader.read_exact(&mut header[..7])?;
        if &header[..7] != b"NPA\x01\0\0\0" {
            return Ok(None);
        }
        reader
            .read_exact(&mut header[7..])
            .context("incomplete NPA header")?;
        let key_product = u32le(&header[7..]).wrapping_mul(u32le(&header[11..]));
        let count = u32le(&header[17..]);
        let dir_count = u32le(&header[21..]);
        let file_count = u32le(&header[25..]);
        let toc_size = u64::from(u32le(&header[37..]));
        let data_start = HEADER_SIZE + toc_size;
        ensure!(data_start <= file_size, "NPA table extends beyond EOF");
        ensure!(
            dir_count.checked_add(file_count) == Some(count),
            "invalid NPA record counts"
        );
        ensure!(
            u64::from(count) <= toc_size / 21,
            "NPA records cannot fit in the table"
        );

        let mut toc = reader.take(toc_size);
        let mut members = Vec::new();
        let mut by_hash: HashMap<u32, Vec<usize>> = HashMap::new();
        let mut directories = 0;
        for index in 0..count {
            let mut length = [0; 4];
            toc.read_exact(&mut length)?;
            let length = u32le(&length);
            ensure!(
                u64::from(length) + 17 <= toc.limit(),
                "truncated NPA record {index}"
            );
            let mut name = Vec::new();
            (&mut toc).take(length.into()).read_to_end(&mut name)?;
            let base = byte_sum(key_product).wrapping_add(byte_sum(index));
            for (j, byte) in name.iter_mut().enumerate() {
                *byte = byte
                    .wrapping_sub(base)
                    .wrapping_sub((j as u8).wrapping_mul(4));
            }
            let mut meta = [0; 17];
            toc.read_exact(&mut meta)?;
            let hash = name_hash(&name);
            let member = Member {
                name,
                is_directory: meta[0] == DIRECTORY,
                directory_id: u32le(&meta[1..]),
                offset: u32le(&meta[5..]),
                stored_len: u32le(&meta[9..]),
                original_len: u32le(&meta[13..]),
                hash,
            };
            match meta[0] {
                DIRECTORY => directories += 1,
                FILE => {
                    let end = data_start + u64::from(member.offset) + u64::from(member.stored_len);
                    ensure!(end <= file_size, "NPA member {index} extends beyond EOF");
                    by_hash.entry(hash).or_default().push(members.len());
                }
                kind => bail!("unknown NPA record type {kind} at record {index}"),
            }
            members.push(member);
        }
        ensure!(
            toc.limit() == 0 && directories == dir_count,
            "NPA table disagrees with header"
        );
        Ok(Some(Self {
            path: path.to_owned(),
            members,
            by_hash,
            data_start,
            key_product,
            compressed: header[15] == 1,
            encrypted: header[16] == 1,
        }))
    }

    pub fn members(&self) -> &[Member] {
        &self.members
    }

    pub fn lookup(&self, key: &[u8]) -> Option<&Member> {
        self.lookup_index(key).map(|i| &self.members[i])
    }

    pub(crate) fn lookup_index(&self, key: &[u8]) -> Option<usize> {
        self.by_hash
            .get(&name_hash(key))?
            .iter()
            .copied()
            .find(|&i| self.members[i].name == key)
    }

    pub(crate) fn open_stream(&self, member: &Member) -> io::Result<MemberStream> {
        let mut file = File::open(&self.path)?;
        let start = self.data_start + u64::from(member.offset);
        file.seek(SeekFrom::Start(start))?;
        let seed = member
            .hash
            .wrapping_add(self.key_product)
            .wrapping_mul(member.original_len);
        Ok(MemberStream {
            file,
            start,
            length: member.stored_len.into(),
            position: 0,
            seed: seed as u8,
            encrypted_prefix: if self.encrypted {
                4096 + member.name.len() as u64
            } else {
                0
            },
        })
    }

    pub(crate) fn read_all(&self, member: &Member) -> Result<Vec<u8>> {
        let mut stream = self.open_stream(member)?;
        let mut bytes = Vec::new();
        if self.compressed {
            ZlibDecoder::new(stream)
                .take(u64::from(member.original_len) + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() == member.original_len as usize,
                "inflated NPA size mismatch"
            );
        } else {
            stream.read_to_end(&mut bytes)?;
            ensure!(bytes.len() == member.stored_len as usize, "short NPA read");
        }
        Ok(bytes)
    }
}

/// A cursor over stored bytes. The native ranged callback decrypts the prefix
/// even on compressed members; only the whole-file callback runs zlib.
pub struct MemberStream {
    file: File,
    start: u64,
    length: u64,
    position: u64,
    encrypted_prefix: u64,
    seed: u8,
}

impl MemberStream {
    pub(crate) fn len(&self) -> u64 {
        self.length
    }
}

impl Read for MemberStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let limit = self
            .length
            .saturating_sub(self.position)
            .min(buf.len() as u64) as usize;
        let n = self.file.read(&mut buf[..limit])?;
        let encrypted = self
            .encrypted_prefix
            .saturating_sub(self.position)
            .min(n as u64) as usize;
        for (i, byte) in buf[..encrypted].iter_mut().enumerate() {
            let position = (self.position + i as u64) as u8;
            *byte = INVERSE[*byte as usize]
                .wrapping_sub(self.seed)
                .wrapping_sub(position);
        }
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for MemberStream {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let target = match from {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.length.checked_add_signed(delta),
        };
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid NPA seek");
        let target = target.ok_or_else(invalid)?;
        self.file.seek(SeekFrom::Start(
            self.start.checked_add(target).ok_or_else(invalid)?,
        ))?;
        self.position = target;
        Ok(target)
    }
}

// Inverse of the NPA v1 permutation at 0x51B830 in this engine build.
#[rustfmt::skip]
const INVERSE: [u8; 256] = [
    0xf1, 0x21, 0x30, 0x69, 0x67, 0x51, 0x24, 0x2d, 0x40, 0x97, 0xf9, 0x18, 0xde, 0xb4, 0x74, 0x90,
    0x23, 0x4e, 0x0b, 0x88, 0x9c, 0x8a, 0x7a, 0x5d, 0x7e, 0xb9, 0x0c, 0xe9, 0xce, 0xe8, 0x8e, 0x89,
    0xa2, 0xf8, 0xa8, 0x0e, 0x6d, 0x6b, 0xd3, 0x73, 0xcb, 0x4b, 0xb0, 0xd5, 0x09, 0xf0, 0x8b, 0x59,
    0x9d, 0xe4, 0x9a, 0x80, 0x2f, 0x39, 0x94, 0xa0, 0x2a, 0x8c, 0xee, 0x5e, 0x16, 0xbf, 0xc9, 0x96,
    0x27, 0x71, 0x36, 0x28, 0x1e, 0x3e, 0xe6, 0x49, 0x83, 0x7b, 0x5c, 0xea, 0x92, 0x35, 0xd2, 0x3f,
    0x0f, 0x44, 0xda, 0xac, 0x26, 0xb7, 0x01, 0xba, 0x5b, 0xd4, 0x41, 0x78, 0x22, 0xae, 0xe7, 0xd6,
    0xbd, 0x03, 0xa3, 0x9f, 0x4d, 0xc5, 0xcc, 0x0d, 0x68, 0x46, 0x52, 0xa5, 0xc2, 0x13, 0xf4, 0x50,
    0x1b, 0xeb, 0x29, 0x45, 0x33, 0xa7, 0x3c, 0x4a, 0xab, 0x3a, 0x9e, 0xd7, 0xdb, 0xca, 0x12, 0x77,
    0x5a, 0xd1, 0xdd, 0x98, 0xc6, 0x38, 0xb6, 0xa9, 0x91, 0x60, 0xfe, 0x05, 0xe0, 0xd9, 0x56, 0x79,
    0x15, 0x1a, 0xed, 0xe5, 0x48, 0x02, 0xff, 0x3d, 0x93, 0xf6, 0xa4, 0xcf, 0xa6, 0xf2, 0x47, 0x63,
    0x62, 0x54, 0xfd, 0x75, 0x31, 0x37, 0xef, 0x7f, 0x1c, 0x34, 0x7c, 0xaa, 0xa1, 0xaf, 0x86, 0xcd,
    0x42, 0x5f, 0x7d, 0x17, 0x95, 0xe2, 0x14, 0xb3, 0x70, 0x00, 0x9b, 0xf3, 0x2b, 0x6f, 0x6c, 0x53,
    0xc4, 0xc1, 0x66, 0x11, 0x1f, 0xc7, 0xbe, 0x55, 0xad, 0x72, 0x84, 0xb2, 0x04, 0x87, 0xf7, 0xd0,
    0xfa, 0x10, 0x3b, 0x64, 0x58, 0xbc, 0xec, 0xbb, 0x76, 0x4c, 0x07, 0x82, 0x0a, 0x8f, 0x85, 0x1d,
    0xc8, 0xc3, 0x19, 0x2c, 0x81, 0x08, 0xe3, 0x25, 0xd8, 0xe1, 0xc0, 0x4f, 0x61, 0xb5, 0x43, 0x06,
    0xf5, 0x6e, 0xb1, 0x6a, 0x20, 0x8d, 0xfb, 0x32, 0xdc, 0xdf, 0x2e, 0x57, 0x65, 0x99, 0xfc, 0xb8,
];
