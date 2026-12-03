//! Guest dialogue backlog store (`ClearBacklog`, `SetBacklog`, and backlog intrinsics).
//!
//! Mirrors the native backlog manager (`0x402010`, `0x4023C0`, `0x403680`, `0x40EA50`):
//! - Stores 16-bit code units (CP932 characters via `guest_char_width`, voice records framed
//!   with `0x0010, 0x0011, class..., 0x0011, path..., 0x0010`, and line breaks `0x000A` / `0x000D` / `0x0009`).
//! - Wraps lines at `word_in_row` (default 30, matching `system/system.ini`).
//! - Tracks `rows` (`BacklogRow`, native `+0x14`), `lines` (`BacklogLine`, native `+0x10`),
//!   and `enabled` (`EnableBacklog`, native `+0x08`).

use crate::config::SystemConfig;
use crate::vfs::guest_char_width;

/// Default characters per row from `system/system.ini` (`[バックログ] word_in_row=30`).
pub const DEFAULT_WORD_IN_ROW: usize = 30;
/// Maximum row width enforced by the native backlog initializer (`0x4022A3`).
pub const MAX_WORD_IN_ROW: usize = 32;
/// Native backlog buffer capacity: `0x800000` bytes = `4_194_304` 16-bit code units (`0x402010`, `0x403680`).
pub const MAX_BACKLOG_CODE_UNITS: usize = 4 * 1024 * 1024;
const CLEAR_RETAIN_CODE_UNITS_CAP: usize = 65_536;
const CLEAR_RETAIN_ENTRIES_CAP: usize = 4_096;

/// Decode a CP932 byte string into 16-bit native code units (matching `0x46D820` / `0x46D850`).
pub(crate) fn decode_cp932_units(bytes: &[u8]) -> Vec<u16> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let len = guest_char_width(bytes, offset);
        let unit = match bytes[offset..offset + len] {
            [hi, lo] => u16::from_be_bytes([hi, lo]),
            [single] => u16::from(single),
            _ => unreachable!(),
        };
        out.push(unit);
        offset += len;
    }
    out
}

/// Structured record appended by `SetBacklog` / dialogue commit for clean inspection and snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BacklogEntry {
    pub text: Vec<u8>,
    pub voice_path: Option<Vec<u8>>,
    pub voice_class: Option<Vec<u8>>,
}

/// Guest backlog buffer and display counters owned by [`crate::script::vm::Vm`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backlog {
    pub word_in_row: usize,
    pub code_units: Vec<u16>,
    pub current_col: usize,
    pub rows: i32,
    pub lines: i32,
    pub enabled: bool,
    pub dirty: bool,
    pub entries: Vec<BacklogEntry>,
    streaming_entry_open: bool,
    bad_start: Vec<u16>,
    bad_end: Vec<u16>,
    max_code_units: usize,
}

impl Default for Backlog {
    fn default() -> Self {
        Self::new()
    }
}

impl Backlog {
    pub fn new() -> Self {
        Self::with_word_in_row(DEFAULT_WORD_IN_ROW)
    }

    pub fn with_word_in_row(word_in_row: usize) -> Self {
        Self {
            word_in_row: clamp_word_in_row(word_in_row),
            code_units: Vec::new(),
            current_col: 0,
            rows: 0,
            lines: 0,
            enabled: false,
            dirty: false,
            entries: Vec::new(),
            streaming_entry_open: false,
            bad_start: Vec::new(),
            bad_end: Vec::new(),
            max_code_units: MAX_BACKLOG_CODE_UNITS,
        }
    }

    /// Construct a backlog configured with `word_in_row` and native `bad_start` / `bad_end`
    /// kinsoku prohibition lists from `SystemConfig` (`0x402010`, `0x46A670`, `0x403680`).
    pub fn with_config(config: &SystemConfig) -> Self {
        Self {
            bad_start: config.bad_start.clone(),
            bad_end: config.bad_end.clone(),
            ..Self::with_word_in_row(config.word_in_row)
        }
    }

    pub fn set_kinsoku_units(&mut self, bad_start: Vec<u16>, bad_end: Vec<u16>) {
        self.bad_start = bad_start;
        self.bad_end = bad_end;
    }

    pub fn set_kinsoku(&mut self, bad_start: &[u8], bad_end: &[u8]) {
        self.bad_start = decode_cp932_units(bad_start);
        self.bad_end = decode_cp932_units(bad_end);
    }

    /// Reset buffer, counters, and active display availability (`ClearBacklog`, native `0x4023C0`).
    pub fn clear(&mut self) {
        self.code_units.clear();
        self.code_units.shrink_to(CLEAR_RETAIN_CODE_UNITS_CAP);
        self.entries.clear();
        self.entries.shrink_to(CLEAR_RETAIN_ENTRIES_CAP);
        self.current_col = 0;
        self.rows = 0;
        self.lines = 0;
        self.enabled = false;
        self.dirty = false;
        self.streaming_entry_open = false;
    }

    fn push_voice_header(&mut self, voice_path: &[u8], voice_class: &[u8]) -> bool {
        let needed = 4usize
            .saturating_add(voice_class.len())
            .saturating_add(voice_path.len());
        if self.code_units.len().saturating_add(needed) > self.max_code_units {
            return false;
        }
        self.code_units.push(0x0010);
        self.code_units.push(0x0011);
        self.code_units
            .extend(voice_class.iter().map(|&byte| u16::from(byte)));
        self.code_units.push(0x0011);
        self.code_units
            .extend(voice_path.iter().map(|&byte| u16::from(byte)));
        self.code_units.push(0x0010);
        self.dirty = true;
        true
    }

    /// Append one `SetBacklog(text, voicePath, voiceClass)` entry (`0x40EA50` -> `0x403680`).
    pub fn push(&mut self, text: &[u8], voice_path: Option<&[u8]>, voice_class: Option<&[u8]>) {
        self.streaming_entry_open = false;
        let voice = voice_path.filter(|path| !path.is_empty() && !is_null_prefix(path));
        let mut wrote_voice = false;
        if let Some(path) = voice {
            let class = voice_class.unwrap_or_default();
            if self.push_voice_header(path, class) {
                wrote_voice = true;
            }
        }
        let mut written_text_end = 0usize;
        if !text.is_empty() {
            let mut offset = 0;
            while offset < text.len() {
                let len = guest_char_width(text, offset);
                let unit = match text[offset..offset + len] {
                    [hi, lo] => u16::from_be_bytes([hi, lo]),
                    [single] => u16::from(single),
                    _ => unreachable!(),
                };
                if !self.push_code_unit(unit) {
                    break;
                }
                offset += len;
                written_text_end = offset;
            }
            if written_text_end > 0 {
                let _ = self.push_code_unit(0x000A);
            }
        }
        if (wrote_voice || written_text_end > 0) && self.entries.len() < self.max_code_units {
            let recorded_voice = wrote_voice.then_some(voice).flatten();
            self.entries.push(BacklogEntry {
                text: text[..written_text_end].to_vec(),
                voice_path: recorded_voice.map(Vec::from),
                voice_class: recorded_voice.map(|_| voice_class.unwrap_or_default().to_vec()),
            });
        }
    }

    /// Append a voice header emitted by `<voice>` during dialogue reveal (`0x46BEB0` -> `0x403680`).
    pub fn push_voice(&mut self, voice_path: &[u8], voice_class: &[u8]) {
        if voice_path.is_empty() || is_null_prefix(voice_path) {
            return;
        }
        if !self.push_voice_header(voice_path, voice_class) {
            return;
        }
        if self.entries.len() < self.max_code_units {
            self.entries.push(BacklogEntry {
                text: Vec::new(),
                voice_path: Some(voice_path.to_vec()),
                voice_class: Some(voice_class.to_vec()),
            });
            self.streaming_entry_open = true;
        }
    }

    /// Append one revealed CP932 glyph code unit (`0x46F440` -> `0x403680`).
    pub fn push_char(&mut self, unit: u16) {
        if !self.push_code_unit(unit) {
            return;
        }
        if unit == 0 || matches!(unit, 0x000A | 0x000D | 0x0009) {
            self.streaming_entry_open = false;
            return;
        }
        if !self.streaming_entry_open {
            if self.entries.len() >= self.max_code_units {
                return;
            }
            self.entries.push(BacklogEntry {
                text: Vec::new(),
                voice_path: None,
                voice_class: None,
            });
            self.streaming_entry_open = true;
        }
        if let Some(entry) = self.entries.last_mut() {
            if unit > 0xFF {
                let [hi, lo] = unit.to_be_bytes();
                entry.text.push(hi);
                entry.text.push(lo);
            } else {
                entry.text.push(unit as u8);
            }
        }
    }

    /// Append a dialogue line break (`0x000A`) and close the active streaming entry.
    pub fn push_newline(&mut self) {
        let _ = self.push_code_unit(0x000A);
        self.streaming_entry_open = false;
    }

    pub(crate) fn streaming_entry_open(&self) -> bool {
        self.streaming_entry_open
    }

    /// Reconstruct a backlog from saved fields (snapshot restore).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_restored(
        word_in_row: usize,
        code_units: Vec<u16>,
        current_col: usize,
        rows: i32,
        lines: i32,
        enabled: bool,
        dirty: bool,
        entries: Vec<BacklogEntry>,
        streaming_entry_open: bool,
    ) -> Self {
        Self {
            word_in_row: clamp_word_in_row(word_in_row),
            code_units,
            current_col,
            rows,
            lines,
            enabled,
            dirty,
            entries,
            streaming_entry_open,
            bad_start: Vec::new(),
            bad_end: Vec::new(),
            max_code_units: MAX_BACKLOG_CODE_UNITS,
        }
    }

    /// Append one 16-bit code unit following native `0x403680` kinsoku wrapping and newline coalescing.
    fn push_code_unit(&mut self, unit: u16) -> bool {
        if unit == 0 {
            self.dirty = true;
            return true;
        }
        let bad_start_hang = matches!(self.code_units.last(), Some(0x000A | 0x000D))
            && self.bad_start.contains(&unit);
        let coalesce_newline = !bad_start_hang
            && unit == 0x000A
            && matches!(self.code_units.last(), Some(0x000D | 0x0009));
        let needed_delta = if bad_start_hang {
            1
        } else if coalesce_newline {
            0
        } else if matches!(unit, 0x000A | 0x000D | 0x0009) {
            1
        } else if self.current_col + 1 >= clamp_word_in_row(self.word_in_row) {
            2
        } else {
            1
        };
        if self.code_units.len().saturating_add(needed_delta) > self.max_code_units {
            return false;
        }
        let mut to_push = unit;
        // Native `0x403736..0x403774`: line-start prohibited char (`bad_start`, `0x46D820`)
        // following `0x000A` or `0x000D` replaces the break and hangs before a `0x0009` soft wrap.
        if bad_start_hang {
            self.rows = self.rows.saturating_sub(1);
            if let Some(last) = self.code_units.last_mut() {
                *last = unit;
            }
            to_push = 0x0009;
        } else if coalesce_newline {
            self.code_units.pop();
            self.rows = self.rows.saturating_sub(1);
        }

        self.code_units.push(to_push);
        if matches!(to_push, 0x000A | 0x000D | 0x0009) {
            self.rows += 1;
            self.current_col = 0;
        } else {
            self.current_col += 1;
            if self.current_col >= clamp_word_in_row(self.word_in_row) {
                // Native `0x4037C2..0x4037F0`: line-end prohibited char (`bad_end`, `0x46D850`)
                // inserts `0x0009` before the character rather than `0x000D` after it.
                if self.bad_end.contains(&to_push) {
                    self.code_units.pop();
                    self.code_units.push(0x0009);
                    self.code_units.push(to_push);
                } else {
                    self.code_units.push(0x000D);
                }
                self.rows += 1;
                self.current_col = 0;
            }
        }
        self.dirty = true;
        true
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn rows(&self) -> i32 {
        self.rows
    }

    pub fn lines(&self) -> i32 {
        self.lines
    }

    pub fn set_lines(&mut self, lines: i32) {
        self.lines = lines;
    }

    pub fn is_empty(&self) -> bool {
        self.code_units.is_empty()
    }
}

fn clamp_word_in_row(word_in_row: usize) -> usize {
    if word_in_row == 0 || word_in_row > MAX_WORD_IN_ROW {
        MAX_WORD_IN_ROW
    } else {
        word_in_row
    }
}

fn is_null_prefix(token: &[u8]) -> bool {
    token
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"NULL"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_wraps_at_word_in_row_and_coalesces_trailing_newline() {
        let mut log = Backlog::with_word_in_row(4);
        assert!(log.is_empty());
        assert!(!log.enabled());
        assert_eq!((log.rows(), log.lines()), (0, 0));

        // Exactly 4 characters wraps at col 4 (`0x000D`) and then coalesces trailing `0x000A`.
        log.push(b"abcd", None, None);
        assert_eq!(log.rows(), 1);
        assert_eq!(log.current_col, 0);
        assert_eq!(
            log.code_units,
            vec![b'a' as u16, b'b' as u16, b'c' as u16, b'd' as u16, 0x000A]
        );
        assert_eq!(log.entries.len(), 1);
        assert_eq!(log.entries[0].voice_path, None);

        // 5 characters wraps into 2 rows (4 + 1).
        log.push(b"12345", None, None);
        assert_eq!(log.rows(), 3);
        assert_eq!(
            &log.code_units[5..],
            &[
                b'1' as u16,
                b'2' as u16,
                b'3' as u16,
                b'4' as u16,
                0x000D,
                b'5' as u16,
                0x000A
            ]
        );
    }

    #[test]
    fn push_handles_cp932_characters_voice_framing_and_null_voice() {
        let mut log = Backlog::new();
        // NULL voice (any ASCII case, even with suffix per 0x40EAEC) skips voice framing.
        log.push(b"hi", Some(b"null"), Some(b"cls"));
        assert_eq!(log.code_units, vec![b'h' as u16, b'i' as u16, 0x000A]);
        assert_eq!(log.entries[0].voice_path, None);

        log.push(b"ok", Some(b"NULL_extra"), Some(b"cls"));
        assert_eq!(log.entries[1].voice_path, None);

        // Real voice path emits 0x10 0x11 class 0x11 path 0x10 followed by CP932 characters.
        // CP932 "あ" = 0x82 0xA0.
        log.push(&[0x82, 0xA0, b'!'], Some(b"v/01"), Some(b"tk"));
        assert_eq!(
            &log.code_units[6..],
            &[
                0x0010,
                0x0011,
                b't' as u16,
                b'k' as u16,
                0x0011,
                b'v' as u16,
                b'/' as u16,
                b'0' as u16,
                b'1' as u16,
                0x0010,
                0x82A0,
                b'!' as u16,
                0x000A,
            ]
        );
        assert_eq!(
            log.entries[2].voice_path.as_deref(),
            Some(b"v/01".as_slice())
        );
        assert_eq!(
            log.entries[2].voice_class.as_deref(),
            Some(b"tk".as_slice())
        );
        assert_eq!(log.rows(), 3);

        log.set_enabled(true);
        log.set_lines(2);
        assert!(log.enabled());
        assert_eq!(log.lines(), 2);

        log.clear();
        assert!(log.is_empty());
        assert!(!log.enabled());
        assert!(!log.dirty);
        assert_eq!((log.rows(), log.lines(), log.current_col), (0, 0, 0));
        assert!(log.entries.is_empty());
    }

    #[test]
    fn kinsoku_bad_start_and_bad_end_match_native_0x403680() {
        let mut log = Backlog::with_word_in_row(4);
        // bad_start: `、` (0x8141) and `!`; bad_end: `「` (0x8175) and `(`.
        log.set_kinsoku(&[0x81, 0x41, b'!'], &[0x81, 0x75, b'(']);

        // 4 chars wrap with 0x000D, then bad_start `、` replaces 0x000D and appends 0x0009.
        log.push(&[b'a', b'b', b'c', b'd', 0x81, 0x41], None, None);
        // Trailing \n after 0x0009 coalesces into 0x000A, keeping rows = 1!
        assert_eq!(log.rows(), 1);
        assert_eq!(
            log.code_units,
            vec![
                b'a' as u16,
                b'b' as u16,
                b'c' as u16,
                b'd' as u16,
                0x8141,
                0x000A
            ]
        );

        // bad_end `「` at column 4 pulls `「` after a 0x0009 soft wrap instead of trailing 0x000D.
        log.clear();
        log.push(&[b'x', b'y', b'z', 0x81, 0x75, b'w'], None, None);
        assert_eq!(log.rows(), 2);
        assert_eq!(
            log.code_units,
            vec![
                b'x' as u16,
                b'y' as u16,
                b'z' as u16,
                0x0009,
                0x8175,
                b'w' as u16,
                0x000A,
            ]
        );
    }

    #[test]
    fn enforces_code_unit_cap_and_shrinks_capacity_on_clear() {
        let mut log = Backlog::with_word_in_row(30);
        log.max_code_units = 32;

        // Fill with voice headers + lines well past the 32-code-unit cap.
        for _ in 0..20 {
            log.push(b"hello", Some(b"v/01"), Some(b"tk"));
        }
        assert!(log.code_units.len() <= 32);
        assert!(log.entries.len() <= 32);
        // Voice framing must never leave an unterminated `0x0010` delimiter.
        assert_eq!(
            log.code_units.iter().filter(|&&u| u == 0x0010).count() % 2,
            0
        );

        // Verify streaming push_voice + push_char also respects the cap.
        for _ in 0..20 {
            log.push_voice(b"v/02", b"tk");
            log.push_char(b'A' as u16);
        }
        assert!(log.code_units.len() <= 32);
        assert!(log.entries.len() <= 32);

        // Verify clear() shrinks oversized buffers back down.
        let mut big = Backlog::new();
        big.code_units.reserve(250_000);
        big.entries.reserve(20_000);
        assert!(big.code_units.capacity() >= 250_000);
        assert!(big.entries.capacity() >= 20_000);
        big.clear();
        assert!(big.code_units.capacity() <= CLEAR_RETAIN_CODE_UNITS_CAP);
        assert!(big.entries.capacity() <= CLEAR_RETAIN_ENTRIES_CAP);
    }

    #[test]
    fn boundary_cap_preserves_exact_fill_coalescing_and_entry_consistency() {
        // 1. Exact fill to `max_code_units` with `0x000D -> 0x000A` coalescing (net delta = 0).
        let mut exact = Backlog::with_word_in_row(4);
        exact.max_code_units = 5;
        exact.push(b"abcd", None, None);
        assert_eq!(
            exact.code_units,
            vec![b'a' as u16, b'b' as u16, b'c' as u16, b'd' as u16, 0x000A]
        );
        assert_eq!(exact.rows(), 1);
        assert_eq!(exact.entries.len(), 1);
        assert_eq!(exact.entries[0].text, b"abcd");

        // 2. Rejected voice header must NOT be recorded on `BacklogEntry`, and partial text must
        //    fill up to exact `max_code_units` and store only the actually-written prefix.
        let mut partial = Backlog::with_word_in_row(30);
        partial.max_code_units = 6;
        // Voice header needs 4 + 2 + 8 = 14 units -> rejected. Text has 10 chars -> 6 fit!
        partial.push(b"0123456789", Some(b"voice/01"), Some(b"tk"));
        assert_eq!(partial.code_units.len(), 6);
        assert_eq!(
            partial.code_units,
            vec![
                b'0' as u16,
                b'1' as u16,
                b'2' as u16,
                b'3' as u16,
                b'4' as u16,
                b'5' as u16
            ]
        );
        assert_eq!(partial.entries.len(), 1);
        assert_eq!(partial.entries[0].text, b"012345");
        assert_eq!(partial.entries[0].voice_path, None);
        assert_eq!(partial.entries[0].voice_class, None);
    }
}
