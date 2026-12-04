//! Host platform abstraction for clocks, audio, persistence, display profile, and window requests.

use crate::sound::{AudioBackend, NullAudio, SoftwareAudio};
use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Broken-down calendar date and time for `DateTime(...)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallDateTime {
    pub year: i32,
    pub month: i32,
    pub day: i32,
    pub hour: i32,
    pub minute: i32,
    pub second: i32,
}

impl WallDateTime {
    /// Convert Unix epoch seconds (UTC, proleptic Gregorian) into broken-down date/time fields.
    pub fn from_unix_secs(secs: i64) -> Self {
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400) as i32;
        let hour = sod / 3_600;
        let minute = (sod % 3_600) / 60;
        let second = sod % 60;
        // Howard Hinnant's civil-from-days algorithm.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as i32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as i32;
        let year = (y + i64::from(month <= 2)) as i32;
        Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        }
    }

    /// Convert Unix epoch seconds into local wall-clock calendar fields (matching Win32 `GetLocalTime`).
    pub fn from_unix_secs_local(secs: i64) -> Self {
        #[cfg(all(unix, target_pointer_width = "64"))]
        {
            #[repr(C)]
            struct Tm {
                tm_sec: i32,
                tm_min: i32,
                tm_hour: i32,
                tm_mday: i32,
                tm_mon: i32,
                tm_year: i32,
                tm_wday: i32,
                tm_yday: i32,
                tm_isdst: i32,
                tm_gmtoff: i64,
                tm_zone: *const i8,
            }
            extern "C" {
                fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
            }
            let mut out = std::mem::MaybeUninit::<Tm>::zeroed();
            let ptr = unsafe { localtime_r(&secs, out.as_mut_ptr()) };
            if !ptr.is_null() {
                let tm = unsafe { out.assume_init() };
                return Self {
                    year: tm.tm_year + 1900,
                    month: tm.tm_mon + 1,
                    day: tm.tm_mday,
                    hour: tm.tm_hour,
                    minute: tm.tm_min,
                    second: tm.tm_sec.clamp(0, 59),
                };
            }
        }
        Self::from_unix_secs(secs)
    }

    /// Read the current host local date and time (`GetLocalTime` equivalent for `DateTime(...)`).
    pub fn now_local() -> Self {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Self::from_unix_secs_local(secs)
    }
}

/// Capabilities exposed to guest display-mode queries and hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayProfile {
    pub direct3d_hal: bool,
    /// Maximum texture edge size reported to `#SYSTEM_max_texture_size` (clamped to
    /// native `{256, 512, 1024, 2048}`, defaulting to `2048`).
    pub max_texture_size: u32,
}

impl DisplayProfile {
    /// Clamp `max_texture_size` into the native `{256, 512, 1024, 2048}` tiers (`0x452225`).
    pub fn clamped_max_texture_size(self) -> u32 {
        match self.max_texture_size {
            0..=256 => 256,
            257..=512 => 512,
            513..=1024 => 1024,
            _ => 2048,
        }
    }
}

impl Default for DisplayProfile {
    fn default() -> Self {
        Self {
            direct3d_hal: true,
            max_texture_size: 2048,
        }
    }
}

/// Side-effect requests emitted by guest commands and `SYSTEM_*` hooks to the host shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostRequest {
    SetFullscreen(bool),
    /// Native `$SYSTEM_show_cursor` (`0x468BEE` / `0x455E3C`): `true` pins the cursor visible
    /// (disabling 5-second idle auto-hide and immediately waking a hidden cursor); `false`
    /// releases the pin so idle auto-hide may activate during unlocked gameplay.
    SetCursorVisible(bool),
    SetVideoAspectMode(i32),
    OpenExternal(Vec<u8>),
    Reset,
    Exit,
}

/// Non-scene host services injected into [`crate::script::vm::Vm`].
pub trait Host: 'static {
    fn wall_datetime(&self) -> WallDateTime;
    fn unix_time_secs(&self) -> i64;
    fn milli_time_ms(&self) -> u64;
    fn set_guest_time_ms(&mut self, _ms: u64) {}
    fn audio(&self) -> &dyn AudioBackend;
    fn audio_mut(&mut self) -> &mut dyn AudioBackend;
    fn save_exists(&self, _slot: u32) -> bool {
        false
    }
    fn write_save(&mut self, _slot: u32, _bytes: &[u8]) -> Result<()> {
        bail!("host save writes are not configured")
    }
    fn read_save(&self, _slot: u32) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn delete_save(&mut self, _slot: u32) -> Result<()> {
        Ok(())
    }
    fn write_common(&mut self, _bytes: &[u8]) -> Result<()> {
        Ok(())
    }
    fn read_common(&self) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn read_user_file(&self, _path: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn write_user_file(&mut self, _path: &[u8], _bytes: &[u8]) -> Result<()> {
        bail!("host file writes are not configured")
    }
    /// True when this host persists user-writable files (such as save thumbnails under
    /// `#SYSTEM_save_path`), so write failures should propagate instead of being skipped.
    fn supports_user_files(&self) -> bool {
        false
    }
    /// Guest-visible virtual prefix seeded into `#SYSTEM_save_path` (`0x4510E0`).
    fn save_path(&self) -> Vec<u8> {
        b"save".to_vec()
    }
    fn display_profile(&self) -> DisplayProfile {
        DisplayProfile::default()
    }
    fn on_request(&mut self, _request: HostRequest) {}
}

/// Normalize a guest-relative path on CP932 character boundaries (`\` -> `/`, strip leading
/// `file:`, `./`, and `/`) without corrupting CP932 trail byte `0x5C` (e.g. `ソ`, `表`).
pub fn normalize_user_path(path: &[u8]) -> Vec<u8> {
    let stripped = if path
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"file:"))
    {
        &path[5..]
    } else {
        path
    };
    let mut out = Vec::with_capacity(stripped.len());
    let mut i = 0;
    while i < stripped.len() {
        let w = crate::vfs::guest_char_width(stripped, i);
        if w == 1 && stripped[i] == b'\\' {
            out.push(b'/');
        } else {
            out.extend_from_slice(&stripped[i..i + w]);
        }
        i += w;
    }
    while out.starts_with(b"./") {
        out.drain(..2);
    }
    while out.starts_with(b"/") {
        out.remove(0);
    }
    out
}

/// True when `guest_path` lies under `save_path` (e.g. `"save/0001/thum.npf"`).
pub fn is_under_save_path(guest_path: &[u8], save_path: &[u8]) -> bool {
    let norm_path = normalize_user_path(guest_path);
    let mut norm_save = normalize_user_path(save_path);
    while norm_save.ends_with(b"/") {
        norm_save.pop();
    }
    if norm_save.is_empty() || norm_path.len() <= norm_save.len() {
        return false;
    }
    norm_path[..norm_save.len()].eq_ignore_ascii_case(&norm_save)
        && norm_path[norm_save.len()] == b'/'
}

/// Deterministic in-memory host used by headless execution and tests.
pub struct HeadlessHost {
    pub wall_datetime: WallDateTime,
    pub unix_time_secs: i64,
    guest_time_ms: u64,
    pub milli_time_override: Option<u64>,
    audio: Box<dyn AudioBackend>,
    pub saves: BTreeSet<u32>,
    pub save_data: BTreeMap<u32, Vec<u8>>,
    pub common_data: Option<Vec<u8>>,
    pub files: BTreeMap<Vec<u8>, Vec<u8>>,
    pub display_profile: DisplayProfile,
    pub requests: Vec<HostRequest>,
}

/// Default deterministic timestamp: 2000-01-01 00:00:00 UTC.
const DEFAULT_UNIX_SECS: i64 = 946_684_800;

impl Default for HeadlessHost {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessHost {
    pub fn new() -> Self {
        Self {
            wall_datetime: WallDateTime::from_unix_secs(DEFAULT_UNIX_SECS),
            unix_time_secs: DEFAULT_UNIX_SECS,
            guest_time_ms: 0,
            milli_time_override: None,
            audio: Box::new(NullAudio),
            saves: BTreeSet::new(),
            save_data: BTreeMap::new(),
            common_data: None,
            files: BTreeMap::new(),
            display_profile: DisplayProfile::default(),
            requests: Vec::new(),
        }
    }

    pub fn with_audio(mut self, mut audio: Box<dyn AudioBackend>) -> Self {
        audio.sync_clock_ms(self.guest_time_ms);
        self.audio = audio;
        self
    }

    /// Construct a deterministic headless host backed by [`SoftwareAudio`] for live stream timing,
    /// Vorbis/WAVE decoding, mixing, and `SoundAmplitude`.
    pub fn with_software_audio() -> Self {
        Self::new().with_audio(Box::new(SoftwareAudio::new()))
    }

    pub fn set_audio(&mut self, mut audio: Box<dyn AudioBackend>) {
        audio.sync_clock_ms(self.guest_time_ms);
        self.audio = audio;
    }

    pub fn with_unix_time_secs(mut self, secs: i64) -> Self {
        self.unix_time_secs = secs;
        self.wall_datetime = WallDateTime::from_unix_secs(secs);
        self
    }

    pub fn with_wall_datetime(mut self, datetime: WallDateTime) -> Self {
        self.wall_datetime = datetime;
        self
    }

    pub fn with_milli_time_override(mut self, ms: Option<u64>) -> Self {
        self.milli_time_override = ms;
        self
    }

    pub fn with_display_profile(mut self, profile: DisplayProfile) -> Self {
        self.display_profile = profile;
        self
    }

    pub fn guest_time_ms(&self) -> u64 {
        self.guest_time_ms
    }

    pub fn requests(&self) -> &[HostRequest] {
        &self.requests
    }

    pub fn take_requests(&mut self) -> Vec<HostRequest> {
        std::mem::take(&mut self.requests)
    }
}

impl Host for HeadlessHost {
    fn wall_datetime(&self) -> WallDateTime {
        self.wall_datetime
    }

    fn unix_time_secs(&self) -> i64 {
        self.unix_time_secs
    }

    fn milli_time_ms(&self) -> u64 {
        self.milli_time_override.unwrap_or(self.guest_time_ms)
    }

    fn set_guest_time_ms(&mut self, ms: u64) {
        self.guest_time_ms = ms;
    }

    fn audio(&self) -> &dyn AudioBackend {
        self.audio.as_ref()
    }

    fn audio_mut(&mut self) -> &mut dyn AudioBackend {
        self.audio.as_mut()
    }

    fn save_exists(&self, slot: u32) -> bool {
        self.saves.contains(&slot) || self.save_data.contains_key(&slot)
    }

    fn write_save(&mut self, slot: u32, bytes: &[u8]) -> Result<()> {
        self.saves.insert(slot);
        self.save_data.insert(slot, bytes.to_vec());
        Ok(())
    }

    fn read_save(&self, slot: u32) -> Result<Option<Vec<u8>>> {
        Ok(self.save_data.get(&slot).cloned())
    }

    fn delete_save(&mut self, slot: u32) -> Result<()> {
        self.saves.remove(&slot);
        self.save_data.remove(&slot);
        let mut base = normalize_user_path(&self.save_path());
        while base.ends_with(b"/") {
            base.pop();
        }
        let mut save_dir_prefix = Vec::with_capacity(base.len() + 6);
        if !base.is_empty() {
            save_dir_prefix.extend_from_slice(&base);
            save_dir_prefix.push(b'/');
        }
        save_dir_prefix.extend_from_slice(format!("{slot:04}/").as_bytes());
        let bare_dir_prefix = format!("{slot:04}/");
        self.files.retain(|k, _| {
            !k.starts_with(save_dir_prefix.as_slice()) && !k.starts_with(bare_dir_prefix.as_bytes())
        });
        Ok(())
    }

    fn write_common(&mut self, bytes: &[u8]) -> Result<()> {
        self.common_data = Some(bytes.to_vec());
        Ok(())
    }

    fn read_common(&self) -> Result<Option<Vec<u8>>> {
        Ok(self.common_data.clone())
    }

    fn read_user_file(&self, path: &[u8]) -> Result<Option<Vec<u8>>> {
        let norm = normalize_user_path(path);
        Ok(self
            .files
            .get(&norm)
            .or_else(|| self.files.get(path))
            .cloned())
    }

    fn write_user_file(&mut self, path: &[u8], bytes: &[u8]) -> Result<()> {
        self.files.insert(normalize_user_path(path), bytes.to_vec());
        Ok(())
    }

    fn supports_user_files(&self) -> bool {
        true
    }

    fn display_profile(&self) -> DisplayProfile {
        self.display_profile
    }

    fn on_request(&mut self, request: HostRequest) {
        self.requests.push(request);
    }
}

/// Atomic filesystem-backed save slot and common-variable store used by `PlayerHost`.
#[derive(Clone, Debug)]
pub struct DiskSaveStore {
    root: PathBuf,
}

impl DiskSaveStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Compute the default user-writable save directory for a mounted game directory:
    /// `$XDG_DATA_HOME/chaos-interpreter/<game-dir-hash>/saves` or `$HOME/.local/share/...`.
    /// Per the XDG Base Directory Specification, empty or relative `XDG_DATA_HOME` values
    /// are ignored and fall back to `$HOME/.local/share`.
    pub fn default_for_game_dir(game_dir: &Path) -> PathBuf {
        let xdg = std::env::var_os("XDG_DATA_HOME");
        let home = std::env::var_os("HOME");
        Self::default_for_game_dir_with(game_dir, xdg.as_deref(), home.as_deref())
    }

    fn default_for_game_dir_with(
        game_dir: &Path,
        xdg_data_home: Option<&std::ffi::OsStr>,
        home: Option<&std::ffi::OsStr>,
    ) -> PathBuf {
        let canonical = fs::canonicalize(game_dir).unwrap_or_else(|_| game_dir.to_path_buf());
        let hash = hex::encode(Sha256::digest(canonical.as_os_str().as_encoded_bytes()));
        let base = xdg_data_home
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                home.filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|home| home.join(".local").join("share"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("chaos-interpreter")
            .join(&hash[..16])
            .join("saves")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn slot_path(&self, slot: u32) -> PathBuf {
        self.root.join(format!("slot_{slot:04}.json"))
    }

    pub fn common_path(&self) -> PathBuf {
        self.root.join("common.json")
    }

    pub fn save_exists(&self, slot: u32) -> bool {
        self.slot_path(slot).is_file()
    }

    pub fn write_save(&self, slot: u32, bytes: &[u8]) -> Result<()> {
        write_atomic(&self.slot_path(slot), bytes)
    }

    pub fn read_save(&self, slot: u32) -> Result<Option<Vec<u8>>> {
        read_optional(&self.slot_path(slot))
    }

    pub fn delete_save(&self, slot: u32) -> Result<()> {
        remove_optional(&self.slot_path(slot))?;
        let slot_dir = self.root.join(format!("{slot:04}"));
        match fs::remove_dir_all(&slot_dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err)
                .with_context(|| format!("deleting save slot directory {}", slot_dir.display())),
        }
    }

    pub fn write_common(&self, bytes: &[u8]) -> Result<()> {
        write_atomic(&self.common_path(), bytes)
    }

    pub fn read_common(&self) -> Result<Option<Vec<u8>>> {
        read_optional(&self.common_path())
    }

    /// Resolve a guest-relative user file path (e.g. `save/0001/thum.npf` or `0001/cmt.npf`)
    /// safely inside `self.root`, rejecting path traversal attempts.
    pub fn user_file_path(&self, guest_path: &[u8], save_prefix: &[u8]) -> Result<PathBuf> {
        ensure!(!guest_path.contains(&0), "user file path contains NUL byte");
        let norm = normalize_user_path(guest_path);
        let mut prefix = normalize_user_path(save_prefix);
        while prefix.ends_with(b"/") {
            prefix.pop();
        }
        let rel_bytes = if !prefix.is_empty()
            && norm.len() > prefix.len()
            && norm[..prefix.len()].eq_ignore_ascii_case(&prefix)
            && norm[prefix.len()] == b'/'
        {
            &norm[prefix.len() + 1..]
        } else {
            norm.as_slice()
        };
        ensure!(!rel_bytes.is_empty(), "empty user file path");
        let (decoded, _, _) = encoding_rs::SHIFT_JIS.decode(rel_bytes);
        let mut full = self.root.clone();
        let mut components = 0usize;
        for seg in decoded.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            ensure!(
                seg != ".." && !seg.contains(':') && !seg.contains('\\'),
                "unsafe user file path segment {:?}",
                seg
            );
            full.push(seg);
            components += 1;
        }
        ensure!(components > 0, "empty user file path after normalization");
        Ok(full)
    }

    pub fn read_user_file(&self, guest_path: &[u8], save_prefix: &[u8]) -> Result<Option<Vec<u8>>> {
        let path = self.user_file_path(guest_path, save_prefix)?;
        read_optional(&path)
    }

    pub fn write_user_file(
        &self,
        guest_path: &[u8],
        save_prefix: &[u8],
        bytes: &[u8],
    ) -> Result<()> {
        let path = self.user_file_path(guest_path, save_prefix)?;
        write_atomic(&path, bytes)
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().context("save path has no parent directory")?;
    if !dir.as_os_str().is_empty() {
        fs::create_dir_all(dir)
            .with_context(|| format!("creating save directory {}", dir.display()))?;
    }
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid save filename")?;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    let write_result = (|| -> Result<()> {
        let mut file = File::create(&tmp)
            .with_context(|| format!("creating temp save file {}", tmp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("writing temp save file {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing temp save file {}", tmp.display()))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("renaming save file to {}", path.display()));
    }
    Ok(())
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading save file {}", path.display())),
    }
}

fn remove_optional(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("deleting save file {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_datetime_converts_unix_timestamps_accurately() {
        assert_eq!(
            WallDateTime::from_unix_secs(0),
            WallDateTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            }
        );
        // 2000-02-29 23:59:59 UTC (century leap year).
        assert_eq!(
            WallDateTime::from_unix_secs(951_868_799),
            WallDateTime {
                year: 2000,
                month: 2,
                day: 29,
                hour: 23,
                minute: 59,
                second: 59,
            }
        );
        // 2008-04-25 12:34:56 UTC.
        assert_eq!(
            WallDateTime::from_unix_secs(1_209_126_896),
            WallDateTime {
                year: 2008,
                month: 4,
                day: 25,
                hour: 12,
                minute: 34,
                second: 56,
            }
        );
        // Pre-epoch negative timestamp: 1969-12-31 23:59:59 UTC.
        assert_eq!(
            WallDateTime::from_unix_secs(-1),
            WallDateTime {
                year: 1969,
                month: 12,
                day: 31,
                hour: 23,
                minute: 59,
                second: 59,
            }
        );
    }

    #[test]
    fn headless_host_is_deterministic_and_tracks_state() -> Result<()> {
        let mut host = HeadlessHost::new();
        assert_eq!(host.unix_time_secs(), DEFAULT_UNIX_SECS);
        assert_eq!(host.wall_datetime().year, 2000);
        assert_eq!(host.milli_time_ms(), 0);
        assert!(host.display_profile().direct3d_hal);

        host.set_guest_time_ms(1_250);
        assert_eq!(host.milli_time_ms(), 1_250);
        host.milli_time_override = Some(9_999);
        assert_eq!(host.milli_time_ms(), 9_999);

        assert!(!host.save_exists(42));
        host.saves.insert(42);
        assert!(host.save_exists(42));
        host.delete_save(42)?;
        assert!(!host.save_exists(42));

        host.write_save(9999, b"{\"schema_version\":1}")?;
        assert!(host.save_exists(9999));
        assert_eq!(
            host.read_save(9999)?,
            Some(b"{\"schema_version\":1}".to_vec())
        );
        host.delete_save(9999)?;
        assert!(!host.save_exists(9999));
        assert_eq!(host.read_save(9999)?, None);

        assert_eq!(host.read_common()?, None);
        host.write_common(b"{\"common\":[]}")?;
        assert_eq!(host.read_common()?, Some(b"{\"common\":[]}".to_vec()));

        assert_eq!(host.read_user_file(b"note.txt")?, None);
        host.write_user_file(b"note.txt", b"hello")?;
        assert_eq!(host.read_user_file(b"note.txt")?, Some(b"hello".to_vec()));

        host.on_request(HostRequest::SetFullscreen(true));
        host.on_request(HostRequest::Exit);
        assert_eq!(
            host.take_requests(),
            vec![HostRequest::SetFullscreen(true), HostRequest::Exit]
        );
        assert!(host.requests().is_empty());
        Ok(())
    }

    #[test]
    fn disk_save_store_writes_atomically_and_leaves_no_temp_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = DiskSaveStore::new(dir.path().join("nested").join("saves"));
        assert!(!store.save_exists(9999));
        assert_eq!(store.read_save(9999)?, None);

        store.write_save(9999, b"first-version")?;
        assert!(store.save_exists(9999));
        assert_eq!(store.read_save(9999)?, Some(b"first-version".to_vec()));

        store.write_save(9999, b"second-version")?;
        assert_eq!(store.read_save(9999)?, Some(b"second-version".to_vec()));

        store.write_common(b"common-vars")?;
        assert_eq!(store.read_common()?, Some(b"common-vars".to_vec()));

        let entries: Vec<_> = fs::read_dir(store.root())?
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!entries.iter().any(|name| name.contains(".tmp.")));
        assert!(entries.contains(&"slot_9999.json".to_string()));
        assert!(entries.contains(&"common.json".to_string()));

        store.delete_save(9999)?;
        assert!(!store.save_exists(9999));
        assert_eq!(store.read_save(9999)?, None);
        // Deleting an absent slot is a no-op.
        store.delete_save(9999)?;
        Ok(())
    }

    #[test]
    fn headless_host_set_audio_syncs_clock_to_current_guest_time() -> Result<()> {
        use crate::sound::{Category, Playback, SoundId, SoundSource};
        use crate::vfs::Vfs;

        let dir = tempfile::tempdir()?;
        // Build a 1000 ms stereo 16-bit WAV at 44.1 kHz.
        let pcm = vec![0u8; 44_100 * 4];
        let mut wav = Vec::with_capacity(44 + pcm.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&((36 + pcm.len()) as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);
        fs::write(dir.path().join("tone.wav"), &wav)?;
        let vfs = Vfs::mount(dir.path())?;

        let mut host = HeadlessHost::new();
        host.set_guest_time_ms(5_000);
        // Swapping in SoftwareAudio after guest_time_ms > 0 must sync its clock to 5_000 ms so
        // advancing to 5_025 ms moves playback by 25 ms, not 5_025 ms!
        host.set_audio(Box::new(SoftwareAudio::new()));
        let id = SoundId(1);
        host.audio_mut().create(
            id,
            &SoundSource {
                category: Category::Bgm,
                asset: Some(vfs.resolve(b"tone.wav")?),
            },
        )?;
        host.audio_mut().set_playback(id, Playback::Playing);
        host.audio_mut().advance_to(5_050);
        assert!(host.audio().is_playing(id));
        assert_eq!(host.audio().position_ms(id), 50);
        assert_eq!(host.audio().remain_ms(id), 950);
        Ok(())
    }

    #[test]
    fn disk_save_store_user_files_strip_save_prefix_and_reject_traversal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = DiskSaveStore::new(dir.path().join("saves"));
        assert!(is_under_save_path(b"save/0001/thum.npf", b"save"));
        assert!(is_under_save_path(b"SAVE\\0001\\thum.npf", b"save"));
        assert!(!is_under_save_path(b"cg/bg/a.jpg", b"save"));

        store.write_user_file(b"save/0001/thum.npf", b"save", b"NPSI_DATA")?;
        assert_eq!(
            store.read_user_file(b"save/0001/thum.npf", b"save")?,
            Some(b"NPSI_DATA".to_vec())
        );
        assert_eq!(
            store.read_user_file(b"0001/thum.npf", b"save")?,
            Some(b"NPSI_DATA".to_vec())
        );
        // Deleting slot 1 removes its thumbnail too.
        store.delete_save(1)?;
        assert_eq!(store.read_user_file(b"save/0001/thum.npf", b"save")?, None);

        // Traversal and NUL bytes must be rejected.
        assert!(store.read_user_file(b"save/../secret", b"save").is_err());
        assert!(store.write_user_file(b"../escape", b"save", b"x").is_err());
        assert!(store.read_user_file(b"save/a\0b", b"save").is_err());

        // Local wall time helper produces valid calendar fields.
        let now = WallDateTime::now_local();
        assert!((1970..=3000).contains(&now.year));
        assert!((1..=12).contains(&now.month));
        assert!((1..=31).contains(&now.day));
        Ok(())
    }

    #[test]
    fn normalize_user_path_preserves_cp932_0x5c_trail_bytes_and_strips_file_prefix() -> Result<()> {
        // CP932 `ソ` = 0x83 0x5C, `表` = 0x95 0x5C: trail byte 0x5C must NOT become `/`.
        let cp932_path = b"file:save\\\x83\x5c\x95\x5c\\thum.npf";
        assert_eq!(
            normalize_user_path(cp932_path),
            b"save/\x83\x5c\x95\x5c/thum.npf"
        );
        assert!(is_under_save_path(cp932_path, b"save"));

        let dir = tempfile::tempdir()?;
        let store = DiskSaveStore::new(dir.path().join("saves"));
        let resolved = store.user_file_path(cp932_path, b"save")?;
        assert_eq!(
            resolved,
            dir.path().join("saves").join("ソ表").join("thum.npf")
        );
        store.write_user_file(cp932_path, b"save", b"CP932_OK")?;
        assert_eq!(
            store.read_user_file(b"save/\x83\x5c\x95\x5c/thum.npf", b"save")?,
            Some(b"CP932_OK".to_vec())
        );
        Ok(())
    }

    #[test]
    fn disk_save_store_default_dir_follows_xdg_spec() -> Result<()> {
        use std::ffi::OsStr;

        let dir = tempfile::tempdir()?;
        let game = dir.path().join("ChäoS; HEAd");
        fs::create_dir_all(&game)?;

        let abs_xdg = PathBuf::from("/tmp/日本語 データ/xdg");
        let abs_home = PathBuf::from("/home/tester");

        // Absolute XDG_DATA_HOME is used directly.
        let p_xdg = DiskSaveStore::default_for_game_dir_with(
            &game,
            Some(abs_xdg.as_os_str()),
            Some(abs_home.as_os_str()),
        );
        assert!(p_xdg.starts_with(abs_xdg.join("chaos-interpreter")));
        assert_eq!(p_xdg.file_name(), Some(OsStr::new("saves")));

        // Empty XDG_DATA_HOME falls back to $HOME/.local/share.
        let p_empty = DiskSaveStore::default_for_game_dir_with(
            &game,
            Some(OsStr::new("")),
            Some(abs_home.as_os_str()),
        );
        assert!(p_empty.starts_with(abs_home.join(".local/share/chaos-interpreter")));

        // Relative XDG_DATA_HOME is invalid per XDG Base Dir Spec and falls back to $HOME/.local/share.
        let p_rel = DiskSaveStore::default_for_game_dir_with(
            &game,
            Some(OsStr::new("relative/xdg")),
            Some(abs_home.as_os_str()),
        );
        assert_eq!(p_rel, p_empty);

        // Relative HOME and unset XDG fall back to ".".
        let p_dot =
            DiskSaveStore::default_for_game_dir_with(&game, None, Some(OsStr::new("relhome")));
        assert!(p_dot.starts_with(Path::new(".").join("chaos-interpreter")));
        Ok(())
    }
}
