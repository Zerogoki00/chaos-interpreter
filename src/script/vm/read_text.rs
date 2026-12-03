//! Per-file read-text tracking (`0x45DB10`) for unread-line skip cancellation.

use crate::script::source::{comment, width};
use std::collections::BTreeMap;

/// Tracks which byte offsets of each script file have already been read by the player.
///
/// Matches native `0x45DB10`:
/// - Keyed by script basename (`ModuleFileName`).
/// - One byte per file byte (`0` = unread, `1` = read), with comment spans pre-marked `1`.
/// - Visiting an unread offset while `$SYSTEM_skip != 0 && !$SYSTEM_skip_absolute` cancels skip.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadTextMap {
    /// Map from script basename bytes -> read bitmap (`0` or `1` per byte offset).
    files: BTreeMap<Vec<u8>, Vec<u8>>,
}

/// Compact snapshot entry: `(basename, file_len, sorted inclusive [start, end] read spans)`.
pub type ReadTextSpanEntry = (Vec<u8>, usize, Vec<(usize, usize)>);

impl ReadTextMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ensure an entry exists for `basename` (pre-marking comment bytes as read), mark `offset`
    /// as read, and return whether `offset` had already been marked read beforehand.
    pub fn visit(&mut self, basename: &[u8], file_bytes: &[u8], offset: usize) -> bool {
        let bitmap = if let Some(existing) = self.files.get_mut(basename) {
            existing
        } else {
            self.files
                .entry(basename.to_vec())
                .or_insert_with(|| init_bitmap(file_bytes))
        };
        if bitmap.len() < file_bytes.len() {
            let old_len = bitmap.len();
            bitmap.resize(file_bytes.len(), 0);
            mark_comments(&file_bytes[old_len..], &mut bitmap[old_len..]);
        }
        let Some(slot) = bitmap.get_mut(offset) else {
            return true;
        };
        let was_read = *slot != 0;
        *slot = 1;
        was_read
    }

    pub fn is_read(&self, basename: &[u8], offset: usize) -> bool {
        self.files
            .get(basename)
            .and_then(|b| b.get(offset))
            .is_some_and(|&v| v != 0)
    }

    /// Number of distinct script files tracked in this read-text map.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Total allocated bitmap bytes across all tracked script files.
    pub fn total_bytes(&self) -> usize {
        self.files.values().map(Vec::len).sum()
    }

    /// Compact representation for snapshots: `(basename, file_len, sorted inclusive [start, end] read spans)`.
    pub fn to_spans(&self) -> Vec<ReadTextSpanEntry> {
        self.files
            .iter()
            .map(|(name, bitmap)| {
                let mut spans = Vec::new();
                let mut i = 0;
                while i < bitmap.len() {
                    if bitmap[i] != 0 {
                        let start = i;
                        while i < bitmap.len() && bitmap[i] != 0 {
                            i += 1;
                        }
                        spans.push((start, i - 1));
                    } else {
                        i += 1;
                    }
                }
                (name.clone(), bitmap.len(), spans)
            })
            .collect()
    }

    /// Restore from compact `(basename, file_len, spans)` entries.
    pub fn from_spans(entries: &[ReadTextSpanEntry]) -> Self {
        let mut map = Self::new();
        map.merge_spans(entries);
        map
    }

    /// Merge compact `(basename, file_len, spans)` read progress into this map without losing
    /// existing read flags (matching global `cqst.npf` persistence across saves/loads).
    pub fn merge_spans(&mut self, entries: &[ReadTextSpanEntry]) {
        const MAX_READ_MAP_LEN: usize = 16 * 1024 * 1024;
        for (name, len, spans) in entries {
            let capped = (*len).min(MAX_READ_MAP_LEN);
            let bitmap = self
                .files
                .entry(name.clone())
                .or_insert_with(|| vec![0u8; capped]);
            if bitmap.len() < capped {
                bitmap.resize(capped, 0);
            }
            for &(start, end) in spans {
                if start < bitmap.len() {
                    let hi = end.min(bitmap.len() - 1);
                    if start <= hi {
                        bitmap[start..=hi].fill(1);
                    }
                }
            }
        }
    }
}

fn init_bitmap(file_bytes: &[u8]) -> Vec<u8> {
    let mut bitmap = vec![0u8; file_bytes.len()];
    mark_comments(file_bytes, &mut bitmap);
    bitmap
}

fn mark_comments(bytes: &[u8], bitmap: &mut [u8]) {
    let mut p = 0;
    while p < bytes.len() {
        if let Some(end) = comment(bytes, p) {
            let hi = end.min(bitmap.len());
            bitmap[p..hi].fill(1);
            p = end;
        } else {
            p += width(bytes, p);
        }
    }
}

/// Extract basename of a guest script path on CP932 character boundaries (`ModuleFileName`).
pub(crate) fn script_basename(path: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut p = 0;
    while p < path.len() {
        let len = width(path, p);
        if len == 1 && matches!(path[p], b'/' | b'\\') {
            start = p + 1;
        }
        p += len;
    }
    &path[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_comments_and_tracks_unread_then_read_offsets() {
        let src = b"// comment\nchapter main { $a = 1; }\n";
        let mut map = ReadTextMap::new();
        // Comment bytes are pre-marked read.
        assert!(map.visit(b"a.nss", src, 3));
        // Code offset is initially unread, then read on revisit.
        let code_off = src.iter().position(|&b| b == b'$').unwrap();
        assert!(!map.visit(b"a.nss", src, code_off));
        assert!(map.visit(b"a.nss", src, code_off));

        // Round-trip via compact spans.
        let spans = map.to_spans();
        let restored = ReadTextMap::from_spans(&spans);
        assert_eq!(restored, map);
    }
}
