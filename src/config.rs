//! Full `system/System.ini` configuration loader matching the native INI readers
//! (`0x42B3C0`, `0x42BBD0`, `0x42C0D0`, `0x42C270`, `0x42CE70`, `0x402010`, `0x46A040`).

use crate::backlog::{DEFAULT_WORD_IN_ROW, MAX_WORD_IN_ROW};
use crate::vfs::{guest_bytes, guest_char_width, Vfs};
use anyhow::Result;

/// Default CP932 font face (`ＭＳ ゴシック`) used by native `0x42B3C0`.
pub const DEFAULT_FONT_FACE: &[u8] = b"\x82\x6c\x82\x72 \x83\x53\x83\x56\x83\x62\x83\x4e";

/// Icon animation sequence specification (`path_pattern#frame_count`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IconSpec {
    pub pattern: Vec<u8>,
    pub count: usize,
}

impl IconSpec {
    /// Parse `path#count` (native `0x46A040`).
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let raw = trim_ini_value(raw);
        let hash = raw.iter().position(|&b| b == b'#')?;
        let pattern = raw[..hash].trim_ascii().to_vec();
        let count_bytes = raw[hash + 1..].trim_ascii();
        let count = std::str::from_utf8(count_bytes)
            .ok()?
            .parse::<usize>()
            .ok()?;
        if pattern.is_empty() || count == 0 {
            return None;
        }
        Some(Self { pattern, count })
    }

    /// Format frame index `i` using the native `printf`-style `%d` / `%0Nd` placeholder.
    pub fn format_frame(&self, index: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.pattern.len() + 8);
        let mut p = 0;
        let bytes = &self.pattern;
        while p < bytes.len() {
            if bytes[p] == b'%' {
                let mut q = p + 1;
                let zero_pad = if bytes.get(q) == Some(&b'0') {
                    q += 1;
                    true
                } else {
                    false
                };
                let width_start = q;
                while bytes.get(q).is_some_and(u8::is_ascii_digit) {
                    q += 1;
                }
                if bytes.get(q) == Some(&b'd') {
                    let width: usize = std::str::from_utf8(&bytes[width_start..q])
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let formatted = if zero_pad && width > 0 {
                        format!("{index:0width$}")
                    } else if width > 0 {
                        format!("{index:width$}")
                    } else {
                        format!("{index}")
                    };
                    out.extend_from_slice(formatted.as_bytes());
                    p = q + 1;
                    continue;
                }
            }
            out.push(bytes[p]);
            p += 1;
        }
        out
    }
}

/// Parsed runtime settings from `system/System.ini`.
#[derive(Clone, Debug, PartialEq)]
pub struct SystemConfig {
    /// True when a `system/System.ini` file was found and parsed from VFS.
    pub loaded_from_ini: bool,
    // [ウィンドウ]
    pub window_title: Vec<u8>,
    // [スクリプト]
    pub script_start: Vec<u8>,
    pub script_menu: Vec<u8>,
    pub script_save: Vec<u8>,
    pub script_load: Vec<u8>,
    pub script_config: Vec<u8>,
    pub script_back: Vec<u8>,
    pub script_close: Vec<u8>,
    pub script_reset: Vec<u8>,
    // [フォント]
    pub font_face: Vec<u8>,
    pub font_size: i32,
    pub font_weight: i32,
    pub font_inline_rgb: u32,
    pub font_outline_rgb: u32,
    pub font_direction: u32,
    // [テキスト]
    pub margin_line: i32,
    pub margin_row: i32,
    pub bad_start: Vec<u16>,
    pub bad_end: Vec<u16>,
    /// Ruby size ratio (`ruby_rate / 100.0`). `0.0` falls back to 10 px (`0x46B070`).
    pub ruby_rate: f32,
    // [アイコン]
    pub icon_line: Option<IconSpec>,
    pub icon_page: Option<IconSpec>,
    // [バックログ]
    pub backlog_script: Vec<u8>,
    pub icon_voice: Option<IconSpec>,
    pub word_in_row: usize,
    // [サウンド]
    pub bgm_volume: i32,
    pub se_volume: i32,
    pub voice_volume: i32,
    // [ボイス]
    pub voice_path: Vec<u8>,
    pub voice_all_name: Vec<u8>,
}

impl Default for SystemConfig {
    fn default() -> Self {
        Self {
            loaded_from_ini: false,
            window_title: Vec::new(),
            script_start: b"nss/boot.nss".to_vec(),
            script_menu: Vec::new(),
            script_save: Vec::new(),
            script_load: Vec::new(),
            script_config: Vec::new(),
            script_back: Vec::new(),
            script_close: Vec::new(),
            script_reset: Vec::new(),
            font_face: DEFAULT_FONT_FACE.to_vec(),
            font_size: 16,
            font_weight: 400,
            font_inline_rgb: 0x00FF_FFFF,
            font_outline_rgb: 0x0000_0000,
            font_direction: 0,
            margin_line: 0,
            margin_row: 16,
            bad_start: Vec::new(),
            bad_end: Vec::new(),
            ruby_rate: 0.0,
            icon_line: None,
            icon_page: None,
            backlog_script: Vec::new(),
            icon_voice: None,
            word_in_row: DEFAULT_WORD_IN_ROW,
            bgm_volume: 1000,
            se_volume: 1000,
            voice_volume: 1000,
            voice_path: b"voice/".to_vec(),
            voice_all_name: Vec::new(),
        }
    }
}

impl SystemConfig {
    /// Load `system/system.ini` from `vfs` if present, otherwise return native defaults.
    pub fn load(vfs: &Vfs) -> Result<Self> {
        let Some(asset) = vfs.find(b"system/system.ini")? else {
            return Ok(Self::default());
        };
        let bytes = asset.read_all()?;
        Ok(Self::parse(&bytes))
    }

    /// Parse raw CP932 `System.ini` bytes using Win32 `GetPrivateProfile*` conventions.
    pub fn parse(bytes: &[u8]) -> Self {
        let mut cfg = Self {
            loaded_from_ini: true,
            ..Self::default()
        };

        let sec_window = guest_bytes("ウィンドウ").unwrap().into_owned();
        let sec_script = guest_bytes("スクリプト").unwrap().into_owned();
        let sec_font = guest_bytes("フォント").unwrap().into_owned();
        let sec_text = guest_bytes("テキスト").unwrap().into_owned();
        let sec_icon = guest_bytes("アイコン").unwrap().into_owned();
        let sec_backlog = guest_bytes("バックログ").unwrap().into_owned();
        let sec_sound = guest_bytes("サウンド").unwrap().into_owned();
        let sec_voice = guest_bytes("ボイス").unwrap().into_owned();

        let mut section: Vec<u8> = Vec::new();
        for raw_line in bytes.split(|&b| b == b'\n') {
            let line = raw_line
                .strip_suffix(b"\r")
                .unwrap_or(raw_line)
                .trim_ascii();
            if line.is_empty() || line[0] == b';' {
                continue;
            }
            if line[0] == b'[' {
                if let Some(close) = line.iter().position(|&b| b == b']') {
                    section = line[1..close].trim_ascii().to_vec();
                }
                continue;
            }
            let Some(eq) = line.iter().position(|&b| b == b'=') else {
                continue;
            };
            let key = line[..eq].trim_ascii();
            let val = trim_ini_value(&line[eq + 1..]);

            if section == sec_window {
                if key.eq_ignore_ascii_case(b"title") {
                    cfg.window_title = val.to_vec();
                }
            } else if section == sec_script {
                if key.eq_ignore_ascii_case(b"start") && !val.is_empty() {
                    cfg.script_start = val.to_vec();
                } else if key.eq_ignore_ascii_case(b"menu") {
                    cfg.script_menu = val.to_vec();
                } else if key.eq_ignore_ascii_case(b"save") {
                    cfg.script_save = val.to_vec();
                } else if key.eq_ignore_ascii_case(b"load") {
                    cfg.script_load = val.to_vec();
                } else if key.eq_ignore_ascii_case(b"config") {
                    cfg.script_config = val.to_vec();
                } else if key.eq_ignore_ascii_case(b"back") {
                    cfg.script_back = val.to_vec();
                } else if key.eq_ignore_ascii_case(b"close") {
                    cfg.script_close = val.to_vec();
                } else if key.eq_ignore_ascii_case(b"reset") {
                    cfg.script_reset = val.to_vec();
                }
            } else if section == sec_font {
                if key.eq_ignore_ascii_case(b"face") && !val.is_empty() {
                    cfg.font_face = val.to_vec();
                } else if key.eq_ignore_ascii_case(b"size") {
                    if let Some(n) = parse_ini_int(val) {
                        cfg.font_size = n;
                    }
                } else if key.eq_ignore_ascii_case(b"weight") {
                    if let Some(n) = parse_ini_int(val) {
                        cfg.font_weight = n;
                    }
                } else if key.eq_ignore_ascii_case(b"inline") {
                    if let Some(rgb) = parse_ini_rgb(val) {
                        cfg.font_inline_rgb = rgb;
                    }
                } else if key.eq_ignore_ascii_case(b"outline") {
                    if let Some(rgb) = parse_ini_rgb(val) {
                        cfg.font_outline_rgb = rgb;
                    }
                } else if key.eq_ignore_ascii_case(b"margin_line") {
                    if let Some(n) = parse_ini_int(val) {
                        cfg.margin_line = n;
                    }
                } else if key.eq_ignore_ascii_case(b"margin_row") {
                    if let Some(n) = parse_ini_int(val) {
                        cfg.margin_row = n;
                    }
                }
            } else if section == sec_text {
                if key.eq_ignore_ascii_case(b"margin_line") {
                    if let Some(n) = parse_ini_int(val) {
                        cfg.margin_line = n;
                    }
                } else if key.eq_ignore_ascii_case(b"margin_row") {
                    if let Some(n) = parse_ini_int(val) {
                        cfg.margin_row = n;
                    }
                } else if key.eq_ignore_ascii_case(b"bad_start") {
                    cfg.bad_start = split_cp932_codes(val);
                } else if key.eq_ignore_ascii_case(b"bad_end") {
                    cfg.bad_end = split_cp932_codes(val);
                } else if key.eq_ignore_ascii_case(b"ruby_rate") {
                    if let Some(pct) = parse_ini_int(val) {
                        cfg.ruby_rate = (pct as f32) / 100.0;
                    }
                }
            } else if section == sec_icon {
                if key.eq_ignore_ascii_case(b"icon_line") {
                    cfg.icon_line = IconSpec::parse(val);
                } else if key.eq_ignore_ascii_case(b"icon_page") {
                    cfg.icon_page = IconSpec::parse(val);
                }
            } else if section == sec_backlog {
                if key.eq_ignore_ascii_case(b"script") {
                    cfg.backlog_script = val.to_vec();
                } else if key.eq_ignore_ascii_case(b"icon_voice") {
                    cfg.icon_voice = IconSpec::parse(val);
                } else if key.eq_ignore_ascii_case(b"word_in_row") {
                    if let Some(n) = parse_ini_int(val) {
                        if n > 0 {
                            cfg.word_in_row = (n as usize).min(MAX_WORD_IN_ROW);
                        }
                    }
                }
            } else if section == sec_sound {
                if key.eq_ignore_ascii_case(b"bgm_volume") {
                    if let Some(n) = parse_ini_int(val) {
                        cfg.bgm_volume = n.clamp(0, 1000);
                    }
                } else if key.eq_ignore_ascii_case(b"se_volume") {
                    if let Some(n) = parse_ini_int(val) {
                        cfg.se_volume = n.clamp(0, 1000);
                    }
                } else if key.eq_ignore_ascii_case(b"voice_volume") {
                    if let Some(n) = parse_ini_int(val) {
                        cfg.voice_volume = n.clamp(0, 1000);
                    }
                }
            } else if section == sec_voice {
                if key.eq_ignore_ascii_case(b"path") && !val.is_empty() {
                    cfg.voice_path = val.to_vec();
                } else if key.eq_ignore_ascii_case(b"all_name") {
                    cfg.voice_all_name = val.to_vec();
                }
            }
        }

        cfg
    }

    /// Native voice enable check (`0x42B750`, using CP932-boundary-aware `_mbsstr`):
    /// - If `speaker` appears as a substring of `[ボイス] all_name`, returns whether `speaker`
    ///   appears in `voice_enable_list`.
    /// - Otherwise returns `voice_enable_another != 0`.
    pub fn is_voice_enabled(
        &self,
        speaker: &[u8],
        voice_enable_list: &[u8],
        voice_enable_another: i32,
    ) -> bool {
        if speaker.is_empty() {
            return voice_enable_another != 0;
        }
        if contains_cp932_subslice(&self.voice_all_name, speaker) {
            contains_cp932_subslice(voice_enable_list, speaker)
        } else {
            voice_enable_another != 0
        }
    }
}

/// Shift-JIS / CP932 character-boundary-aware substring check matching Win32 `_mbsstr`.
pub(crate) fn contains_cp932_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let mut p = 0;
    while p + needle.len() <= haystack.len() {
        if &haystack[p..p + needle.len()] == needle {
            return true;
        }
        p += guest_char_width(haystack, p);
    }
    false
}

fn trim_ini_value(raw: &[u8]) -> &[u8] {
    let trimmed = raw.trim_ascii();
    if trimmed.len() >= 2 && trimmed[0] == b'"' && trimmed[trimmed.len() - 1] == b'"' {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

fn parse_ini_int(raw: &[u8]) -> Option<i32> {
    let s = std::str::from_utf8(raw.trim_ascii()).ok()?;
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        i32::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<i32>().ok()
    }
}

fn parse_ini_rgb(raw: &[u8]) -> Option<u32> {
    let s = std::str::from_utf8(raw.trim_ascii()).ok()?;
    let hex = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .or_else(|| s.strip_prefix('#'))
        .unwrap_or(s);
    u32::from_str_radix(hex, 16).ok().map(|v| v & 0x00FF_FFFF)
}

pub(crate) fn split_cp932_codes(bytes: &[u8]) -> Vec<u16> {
    let mut codes = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let len = guest_char_width(bytes, offset);
        let code = match bytes[offset..offset + len] {
            [hi, lo] => u16::from_be_bytes([hi, lo]),
            [single] => u16::from(single),
            _ => unreachable!(),
        };
        codes.push(code);
        offset += len;
    }
    codes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_sections_and_icon_specs() -> Result<()> {
        let ini = guest_bytes(
            "; comment\r\n\
             [ウィンドウ]\r\n\
             title = Chaos;HEad Test\r\n\
             [スクリプト]\r\n\
             start = nss/boot.nss\r\n\
             menu = nss/sys_menu.nss\r\n\
             [フォント]\r\n\
             face = ＭＳ ゴシック\r\n\
             size = 20\r\n\
             weight = 500\r\n\
             inline = 0xFFFFFF\r\n\
             outline = 0x112233\r\n\
             [テキスト]\r\n\
             bad_start = 。、)]\r\n\
             bad_end = 「([\r\n\
             ruby_rate = 50\r\n\
             [サウンド]\r\n\
             bgm_volume = 600\r\n\
             se_volume = 950\r\n\
             voice_volume = 750\r\n\
             [アイコン]\r\n\
             icon_line = cg/sys/icon/line/%03d.png#14\r\n\
             icon_page = cg/sys/icon/page/%03d.png#10\r\n\
             [バックログ]\r\n\
             word_in_row = 30\r\n\
             [ボイス]\r\n\
             path = voice/\r\n\
             all_name = 拓巳梨深\r\n",
        )?;
        let cfg = SystemConfig::parse(&ini);
        assert!(cfg.loaded_from_ini);
        assert_eq!(cfg.window_title, b"Chaos;HEad Test");
        assert_eq!(cfg.script_start, b"nss/boot.nss");
        assert_eq!(cfg.script_menu, b"nss/sys_menu.nss");
        assert_eq!(cfg.font_face, DEFAULT_FONT_FACE);
        assert_eq!(cfg.font_size, 20);
        assert_eq!(cfg.font_weight, 500);
        assert_eq!(cfg.font_inline_rgb, 0x00FF_FFFF);
        assert_eq!(cfg.font_outline_rgb, 0x0011_2233);
        assert_eq!(cfg.margin_line, 0);
        assert_eq!(cfg.margin_row, 16);
        assert_eq!(cfg.bad_start.len(), 4);
        assert_eq!(cfg.bad_end.len(), 3);
        assert_eq!(cfg.ruby_rate, 0.5);
        assert_eq!(
            (cfg.bgm_volume, cfg.se_volume, cfg.voice_volume),
            (600, 950, 750)
        );
        assert_eq!(cfg.word_in_row, 30);
        assert_eq!(cfg.voice_path, b"voice/");
        let line_icon = cfg.icon_line.as_ref().unwrap();
        assert_eq!(line_icon.count, 14);
        assert_eq!(line_icon.format_frame(1), b"cg/sys/icon/line/001.png");
        assert_eq!(line_icon.format_frame(14), b"cg/sys/icon/line/014.png");

        let takumi = guest_bytes("拓巳")?;
        let rina = guest_bytes("梨深")?;
        let other = guest_bytes("その他")?;
        assert!(cfg.is_voice_enabled(&takumi, &takumi, 0));
        assert!(!cfg.is_voice_enabled(&rina, &takumi, 1));
        assert!(cfg.is_voice_enabled(&other, &takumi, 1));
        assert!(!cfg.is_voice_enabled(&other, &takumi, 0));
        Ok(())
    }
}
