//! Host platform abstraction for clocks, audio, persistence, display profile, and window requests.

use crate::sound::{AudioBackend, NullAudio};
use anyhow::{bail, Result};
use std::collections::{BTreeMap, BTreeSet};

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
}

/// Capabilities exposed to guest display-mode queries and hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayProfile {
    pub direct3d_hal: bool,
}

impl Default for DisplayProfile {
    fn default() -> Self {
        Self { direct3d_hal: true }
    }
}

/// Side-effect requests emitted by guest commands and `SYSTEM_*` hooks to the host shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostRequest {
    SetFullscreen(bool),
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
    fn delete_save(&mut self, _slot: u32) -> Result<()> {
        Ok(())
    }
    fn read_user_file(&self, _path: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn write_user_file(&mut self, _path: &[u8], _bytes: &[u8]) -> Result<()> {
        bail!("host file writes are not configured")
    }
    fn display_profile(&self) -> DisplayProfile {
        DisplayProfile::default()
    }
    fn on_request(&mut self, _request: HostRequest) {}
}

/// Deterministic in-memory host used by headless execution and tests.
pub struct HeadlessHost {
    pub wall_datetime: WallDateTime,
    pub unix_time_secs: i64,
    guest_time_ms: u64,
    pub milli_time_override: Option<u64>,
    audio: Box<dyn AudioBackend>,
    pub saves: BTreeSet<u32>,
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
            files: BTreeMap::new(),
            display_profile: DisplayProfile::default(),
            requests: Vec::new(),
        }
    }

    pub fn with_audio(mut self, audio: Box<dyn AudioBackend>) -> Self {
        self.audio = audio;
        self
    }

    pub fn set_audio(&mut self, audio: Box<dyn AudioBackend>) {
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
        self.saves.contains(&slot)
    }

    fn delete_save(&mut self, slot: u32) -> Result<()> {
        self.saves.remove(&slot);
        Ok(())
    }

    fn read_user_file(&self, path: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.files.get(path).cloned())
    }

    fn write_user_file(&mut self, path: &[u8], bytes: &[u8]) -> Result<()> {
        self.files.insert(path.to_vec(), bytes.to_vec());
        Ok(())
    }

    fn display_profile(&self) -> DisplayProfile {
        self.display_profile
    }

    fn on_request(&mut self, request: HostRequest) {
        self.requests.push(request);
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
}
