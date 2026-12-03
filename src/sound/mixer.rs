//! Pure-Rust software audio mixer with native DirectSound gain/pan curves, resampling,
//! sample-accurate loop points, native 4-sample PCM amplitude estimation, and deterministic
//! headless clock advancement.

use super::decode::{AudioDecoder, StreamInfo};
use super::{AudioBackend, Category, Playback, SoundId, SoundSource};
use anyhow::Result;
use std::collections::BTreeMap;

/// Output sample rate of the software stereo `f32` mixer (matches 99.9%+ of installed assets).
pub const MIXER_SAMPLE_RATE: u32 = 44_100;

/// Maximum source frames decoded per lookahead refill chunk.
const DECODE_CHUNK_FRAMES: usize = 2_048;

/// Native DirectSound volume in hundredths of a decibel (`0x461842`):
/// `max(-10000, trunc(3322 * log10(volume * category_gain / 1000)))` for positive product,
/// or `-10000` at zero.
pub fn native_volume_centibels(volume: i32, category_enabled: bool, category_volume: i32) -> i32 {
    if !category_enabled || volume <= 0 || category_volume <= 0 {
        return -10_000;
    }
    let category_gain = f64::from(category_volume.clamp(0, 1000)) / 1000.0;
    let scaled = f64::from(volume) * category_gain / 1000.0;
    if scaled <= 0.0 {
        return -10_000;
    }
    let db100 = (3322.0 * scaled.log10()).clamp(-10_000.0, 0.0) as i32;
    db100.clamp(-10_000, 0)
}

/// Convert DirectSound hundredths of a decibel (`-10000..=0`) to linear amplitude (`0.0..=1.0`).
pub fn centibels_to_linear(cb: i32) -> f32 {
    if cb <= -10_000 {
        0.0
    } else if cb >= 0 {
        1.0
    } else {
        10.0_f64.powf(f64::from(cb) / 2000.0) as f32
    }
}

/// DirectSound linear gain for `(volume, category_enabled, category_volume)`.
pub fn native_gain_linear(volume: i32, category_enabled: bool, category_volume: i32) -> f32 {
    centibels_to_linear(native_volume_centibels(
        volume,
        category_enabled,
        category_volume,
    ))
}

/// Native DirectSound pan law (`0x460CC6`): guest `-1000..=1000` scales by `10` to
/// `-10000..=10000` centibels, attenuating the opposite channel while holding the panned side
/// at unity gain.
pub fn native_pan_gains(pan: i32) -> (f32, f32) {
    let ds_pan = pan.clamp(-1000, 1000) * 10;
    if ds_pan < 0 {
        (1.0, centibels_to_linear(ds_pan))
    } else if ds_pan > 0 {
        (centibels_to_linear(-ds_pan), 1.0)
    } else {
        (1.0, 1.0)
    }
}

/// Native 4-sample PCM amplitude estimator (`0x4626D0`) over signed 16-bit (or centered 8-bit)
/// frames.
///
/// Samples positions `0`, `n / 4`, `(n / 2) + (n / 4)`, and `n - 1`:
/// - Mono (`channels <= 1`): average of 4 magnitudes (`>> 2`).
/// - Stereo (`channels >= 2`): average of 8 magnitudes across both channels (`>> 3`).
pub fn native_pcm_amplitude_16(frames: &[[i16; 2]], channels: u16) -> u32 {
    let n = frames.len();
    if n == 0 {
        return 0;
    }
    let indices = [0, n >> 2, (n >> 1) + (n >> 2), n - 1];
    if channels <= 1 {
        let sum: u32 = indices
            .into_iter()
            .map(|i| u32::from(frames[i][0].unsigned_abs()))
            .sum();
        sum >> 2
    } else {
        let sum: u32 = indices
            .into_iter()
            .map(|i| {
                u32::from(frames[i][0].unsigned_abs()) + u32::from(frames[i][1].unsigned_abs())
            })
            .sum();
        sum >> 3
    }
}

/// Native 4-sample PCM amplitude estimator (`0x4626D0`) for raw unsigned 8-bit PCM centered on 128.
pub fn native_pcm_amplitude_8(frames: &[[u8; 2]], channels: u16) -> u32 {
    let n = frames.len();
    if n == 0 {
        return 0;
    }
    let indices = [0, n >> 2, (n >> 1) + (n >> 2), n - 1];
    let mag = |b: u8| (i32::from(b) - 128).unsigned_abs();
    if channels <= 1 {
        let sum: u32 = indices.into_iter().map(|i| mag(frames[i][0])).sum();
        sum >> 2
    } else {
        let sum: u32 = indices
            .into_iter()
            .map(|i| mag(frames[i][0]) + mag(frames[i][1]))
            .sum();
        sum >> 3
    }
}

#[inline]
fn ms_to_frame(ms: u64, sample_rate: u32) -> u64 {
    ((u128::from(ms) * u128::from(sample_rate)) / 1000) as u64
}

#[inline]
fn frame_to_ms(frame: u64, sample_rate: u32) -> u64 {
    if sample_rate == 0 {
        0
    } else {
        ((u128::from(frame) * 1000) / u128::from(sample_rate)) as u64
    }
}

#[derive(Clone, Copy, Debug)]
struct CategoryGain {
    enabled: bool,
    volume: i32,
}

impl Default for CategoryGain {
    fn default() -> Self {
        Self {
            enabled: true,
            volume: 1000,
        }
    }
}

/// Fixed-capacity ring buffer storing the trailing native refill segment for O(1) 4-sample
/// amplitude updates (`0x4626D0`). Allocated lazily when playback begins so idle BGM tracks
/// created by `InitBGM()` consume no sample memory.
struct AmpRing {
    data: Vec<[i16; 2]>,
    write_pos: usize,
    len: usize,
    cap: usize,
}

impl AmpRing {
    fn new(cap: usize) -> Self {
        Self {
            data: Vec::new(),
            write_pos: 0,
            len: 0,
            cap: cap.max(1),
        }
    }

    fn clear(&mut self) {
        self.write_pos = 0;
        self.len = 0;
    }

    #[inline]
    fn push(&mut self, frame: [i16; 2]) {
        if self.data.is_empty() {
            self.data.resize(self.cap, [0, 0]);
        }
        self.data[self.write_pos] = frame;
        self.write_pos += 1;
        if self.write_pos == self.cap {
            self.write_pos = 0;
        }
        if self.len < self.cap {
            self.len += 1;
        }
    }

    fn push_slice(&mut self, frames: &[[i16; 2]]) {
        if frames.is_empty() {
            return;
        }
        if frames.len() >= self.cap {
            let tail = &frames[frames.len() - self.cap..];
            if self.data.is_empty() {
                self.data.resize(self.cap, [0, 0]);
            }
            self.data.copy_from_slice(tail);
            self.write_pos = 0;
            self.len = self.cap;
            return;
        }
        for &frame in frames {
            self.push(frame);
        }
    }

    fn amplitude(&self, channels: u16) -> u32 {
        let n = self.len;
        if n == 0 || self.data.is_empty() {
            return 0;
        }
        let start = (self.write_pos + self.cap - n) % self.cap;
        let at = |offset: usize| self.data[(start + offset) % self.cap];
        let indices = [0, n >> 2, (n >> 1) + (n >> 2), n - 1];
        if channels <= 1 {
            let sum: u32 = indices
                .into_iter()
                .map(|i| u32::from(at(i)[0].unsigned_abs()))
                .sum();
            sum >> 2
        } else {
            let sum: u32 = indices
                .into_iter()
                .map(|i| {
                    let f = at(i);
                    u32::from(f[0].unsigned_abs()) + u32::from(f[1].unsigned_abs())
                })
                .sum();
            sum >> 3
        }
    }
}

/// Decoded stream ready to be inserted into [`SoftwareAudio`] without holding the mixer lock
/// during VFS/Ogg/WAV probing.
pub(crate) struct PreparedTrack {
    track: Track,
}

pub(crate) struct Track {
    category: Category,
    decoder: AudioDecoder,
    info: StreamInfo,
    playback: Playback,
    volume: i32,
    pan: i32,
    frequency: i32,
    looping: bool,
    /// Validated custom loop range `(start_frame, end_frame)` with `start < end <= total_frames`.
    loop_points: Option<(u64, u64)>,
    /// Cached first sample at `loop_start` for click-free resampling across loop wrap.
    loop_start_sample: Option<[i16; 2]>,
    frame_pos: u64,
    frac_pos: f64,
    amplitude: u32,
    /// Contiguous decoded lookahead frames starting at `buf_start`.
    buf: Vec<[i16; 2]>,
    buf_start: u64,
    /// Current decoder stream cursor in source frames.
    decoder_pos: u64,
    amp_ring: AmpRing,
}

impl Track {
    fn open(src: &SoundSource) -> Result<Self> {
        let decoder = AudioDecoder::open(src)?;
        Ok(Self::from_decoder(src.category, decoder))
    }

    fn open_movie_audio(path: &std::path::Path) -> Result<Option<Self>> {
        let Some(decoder) = AudioDecoder::open_movie_audio(path)? else {
            return Ok(None);
        };
        Ok(Some(Self::from_decoder(Category::Movie, decoder)))
    }

    fn from_decoder(category: Category, decoder: AudioDecoder) -> Self {
        let info = decoder.info();
        let seg_ms: u64 = match category {
            Category::Bgm => 500,
            Category::Se | Category::Movie => 100,
            Category::Voice => 50,
            Category::Silent => 0,
        };
        let seg_frames = ((u64::from(info.sample_rate) * seg_ms) / 1000).max(1) as usize;
        Self {
            category,
            decoder,
            info,
            playback: Playback::Stopped,
            volume: 1000,
            pan: 0,
            frequency: 1000,
            looping: false,
            loop_points: None,
            loop_start_sample: None,
            frame_pos: 0,
            frac_pos: 0.0,
            amplitude: 0,
            buf: Vec::new(),
            buf_start: 0,
            decoder_pos: 0,
            amp_ring: AmpRing::new(seg_frames),
        }
    }

    #[inline]
    fn effective_rate(&self) -> f64 {
        (f64::from(self.info.sample_rate) * f64::from(self.frequency.max(1)) / 1000.0).max(1.0)
    }

    /// Active `(loop_start, loop_end)` when `looping` is enabled.
    #[inline]
    fn active_loop_range(&self) -> (u64, u64) {
        if let Some((start, end)) = self.loop_points {
            if start < end && end <= self.info.total_frames {
                return (start, end);
            }
        }
        (0, self.info.total_frames)
    }

    /// Current playback end boundary in source frames (`loop_end` when looping with custom points,
    /// otherwise `total_frames`).
    #[inline]
    fn end_limit(&self) -> u64 {
        if self.looping {
            self.active_loop_range().1
        } else {
            self.info.total_frames
        }
    }

    fn set_loop_point(&mut self, start_ms: i32, end_ms: i32) {
        if self.decoder.is_silent() || self.info.total_frames == 0 {
            self.loop_points = None;
            self.loop_start_sample = None;
            return;
        }
        let start =
            ms_to_frame(start_ms.max(0) as u64, self.info.sample_rate).min(self.info.total_frames);
        let mut end =
            ms_to_frame(end_ms.max(0) as u64, self.info.sample_rate).min(self.info.total_frames);
        // Native `0x44100F` snaps `loop_end` within 1 ms of stream end to total stream length.
        let one_ms_frames = u64::from(self.info.sample_rate / 1000);
        if end > 0 && self.info.total_frames.saturating_sub(end) < one_ms_frames {
            end = self.info.total_frames;
        }
        if start < end {
            self.loop_points = Some((start, end));
            self.loop_start_sample = None;
        } else {
            self.loop_points = None;
            self.loop_start_sample = None;
        }
    }

    fn duration_ms(&self) -> u64 {
        if self.decoder.is_silent() {
            0
        } else {
            self.info.duration_ms()
        }
    }

    fn position_ms(&self) -> u64 {
        if self.decoder.is_silent() {
            0
        } else {
            frame_to_ms(self.frame_pos, self.info.sample_rate)
        }
    }

    fn remain_ms(&self) -> u64 {
        // Native `0x461235` returns 0 when Stopped or SILENT.
        if self.playback == Playback::Stopped || self.decoder.is_silent() {
            0
        } else {
            self.duration_ms().saturating_sub(self.position_ms())
        }
    }

    fn time_until_eof_ms(&self) -> Option<u64> {
        if self.playback != Playback::Playing || self.looping || self.decoder.is_silent() {
            return None;
        }
        let remaining = (self.info.total_frames as f64) - (self.frame_pos as f64 + self.frac_pos);
        if remaining <= 0.0 {
            return Some(1);
        }
        let ms = (remaining * 1000.0 / self.effective_rate()).ceil() as u64;
        Some(ms.max(1))
    }

    fn stop_at_eof(&mut self) {
        self.playback = Playback::Stopped;
        self.frame_pos = 0;
        self.frac_pos = 0.0;
        self.amplitude = 0;
        self.amp_ring.clear();
        self.buf.clear();
        self.buf_start = 0;
    }

    fn seek_to_frame(&mut self, frame: u64) {
        if self.decoder.is_silent() {
            return;
        }
        let mut target = frame.min(self.info.total_frames);
        if self.playback == Playback::Playing && self.looping {
            let (loop_start, limit) = self.active_loop_range();
            if limit == 0 || loop_start >= limit {
                self.stop_at_eof();
                return;
            }
            if target >= limit {
                target = loop_start;
            }
        }
        self.frame_pos = target;
        self.frac_pos = 0.0;
        self.amp_ring.clear();
        self.buf.clear();
        self.buf_start = target;
        if self.decoder.seek_frame(target).is_ok() {
            self.decoder_pos = target;
        } else {
            self.decoder_pos = u64::MAX;
        }
        if self.playback == Playback::Playing {
            if !self.looping && target >= self.info.total_frames {
                self.stop_at_eof();
            } else {
                self.prime_amplitude();
            }
        } else if self.playback == Playback::Paused {
            self.prime_amplitude();
        } else {
            self.amplitude = 0;
        }
    }

    fn set_playback(&mut self, playback: Playback) {
        match playback {
            Playback::Playing => {
                if self.playback == Playback::Playing {
                    return;
                }
                if self.decoder.is_silent() {
                    self.playback = Playback::Playing;
                    self.amplitude = 0;
                    return;
                }
                if self.info.total_frames == 0 {
                    self.stop_at_eof();
                    return;
                }
                if self.looping {
                    let (loop_start, limit) = self.active_loop_range();
                    if limit == 0 || loop_start >= limit {
                        self.stop_at_eof();
                        return;
                    }
                    if self.frame_pos >= limit {
                        self.frame_pos = loop_start;
                        self.frac_pos = 0.0;
                    }
                } else if self.frame_pos >= self.info.total_frames {
                    self.stop_at_eof();
                    return;
                }
                self.playback = Playback::Playing;
                self.prime_amplitude();
            }
            Playback::Paused => {
                let was_stopped = self.playback == Playback::Stopped;
                self.playback = Playback::Paused;
                if was_stopped {
                    self.prime_amplitude();
                }
            }
            Playback::Stopped => {
                self.stop_at_eof();
                if !self.decoder.is_silent() && self.decoder_pos != 0 {
                    if self.decoder.seek_frame(0).is_ok() {
                        self.decoder_pos = 0;
                    } else {
                        self.decoder_pos = u64::MAX;
                    }
                }
            }
        }
    }

    /// Decode up to one native segment window at `frame_pos` into `self.buf` and compute the
    /// initial 4-sample PCM amplitude (matching native `0x4621A0` buffer priming).
    fn prime_amplitude(&mut self) {
        if self.decoder.is_silent() || self.info.total_frames == 0 {
            self.amplitude = 0;
            return;
        }
        let end = self.end_limit();
        let limit = if self.frame_pos < end {
            end
        } else {
            self.info.total_frames
        };
        let avail = limit.saturating_sub(self.frame_pos) as usize;
        if avail == 0 {
            self.amplitude = 0;
            return;
        }
        let want = avail.min(self.amp_ring.cap).min(DECODE_CHUNK_FRAMES * 2);
        if self.ensure_buffered(self.frame_pos, want) {
            let off = (self.frame_pos - self.buf_start) as usize;
            let len = (self.buf.len().saturating_sub(off)).min(want);
            if len > 0 {
                self.amplitude =
                    native_pcm_amplitude_16(&self.buf[off..off + len], self.info.channels);
                return;
            }
        }
        self.amplitude = 0;
    }

    /// Ensure `self.buf` contains at least `min_frames` starting at `pos` (clamped by EOF).
    /// Returns `true` if at least one frame at `pos` is available.
    fn ensure_buffered(&mut self, pos: u64, min_frames: usize) -> bool {
        if pos >= self.info.total_frames {
            return false;
        }
        let buf_end = self.buf_start + self.buf.len() as u64;
        if pos >= self.buf_start && pos < buf_end {
            let off = (pos - self.buf_start) as usize;
            let have = self.buf.len() - off;
            if have >= min_frames || buf_end >= self.info.total_frames {
                return true;
            }
            // Drop already-consumed prefix before extending so the buffer stays compact.
            if off >= DECODE_CHUNK_FRAMES {
                self.buf.drain(..off);
                self.buf_start = pos;
            }
        } else {
            self.buf.clear();
            self.buf_start = pos;
        }

        let need_from = self.buf_start + self.buf.len() as u64;
        if self.decoder_pos != need_from {
            if self.decoder.seek_frame(need_from).is_err() {
                self.decoder_pos = u64::MAX;
                return false;
            }
            self.decoder_pos = need_from;
        }

        let off = (pos - self.buf_start) as usize;
        let target_len = off + min_frames.max(DECODE_CHUNK_FRAMES);
        while self.buf.len() < target_len && self.decoder_pos < self.info.total_frames {
            let chunk_want = (target_len - self.buf.len()).min(DECODE_CHUNK_FRAMES);
            let old_len = self.buf.len();
            self.buf.resize(old_len + chunk_want, [0, 0]);
            match self.decoder.read_frames(&mut self.buf[old_len..]) {
                Ok(0) => {
                    self.buf.truncate(old_len);
                    break;
                }
                Ok(n) => {
                    self.buf.truncate(old_len + n);
                    self.decoder_pos += n as u64;
                }
                Err(_) => {
                    self.buf.truncate(old_len);
                    self.decoder_pos = u64::MAX;
                    break;
                }
            }
        }
        pos >= self.buf_start && pos < self.buf_start + self.buf.len() as u64
    }

    /// Fetch sample at `pos` if within `[0..total_frames)`.
    #[inline]
    fn sample_at(&mut self, pos: u64) -> Option<[i16; 2]> {
        if self.ensure_buffered(pos, 1) {
            let idx = (pos - self.buf_start) as usize;
            self.buf.get(idx).copied()
        } else {
            None
        }
    }

    fn loop_wrap_sample(&mut self, loop_start: u64) -> [i16; 2] {
        if let Some(cached) = self.loop_start_sample {
            return cached;
        }
        // Only query the decoder once when actually crossing the boundary.
        let saved_buf = std::mem::take(&mut self.buf);
        let saved_start = self.buf_start;
        let sample = self.sample_at(loop_start).unwrap_or([0, 0]);
        self.buf = saved_buf;
        self.buf_start = saved_start;
        self.loop_start_sample = Some(sample);
        sample
    }

    /// Mix `out_frames` stereo `f32` frames into `out` (length `out_frames * 2`), advancing this
    /// track's playback cursor, wrapping loop points sample-accurately, updating `amplitude`, and
    /// transitioning to `Stopped` at EOF when `!looping`.
    fn mix_into(&mut self, out: &mut [f32], cat_gain: CategoryGain) {
        if self.playback != Playback::Playing || self.decoder.is_silent() {
            return;
        }
        if self.info.total_frames == 0 {
            self.stop_at_eof();
            return;
        }
        let out_frames = out.len() / 2;
        if out_frames == 0 {
            return;
        }

        let gain = native_gain_linear(self.volume, cat_gain.enabled, cat_gain.volume);
        let (pan_l, pan_r) = native_pan_gains(self.pan);
        let sample_scale = self.info.depth.scale();
        let gain_l = gain * pan_l * sample_scale;
        let gain_r = gain * pan_r * sample_scale;

        let step = self.effective_rate() / f64::from(MIXER_SAMPLE_RATE);
        let unity_step = self.info.sample_rate == MIXER_SAMPLE_RATE
            && self.frequency == 1000
            && self.frac_pos == 0.0;

        let mut produced = 0usize;
        let mut pushed_amp = false;

        if unity_step {
            while produced < out_frames {
                let (loop_start, limit) = if self.looping {
                    self.active_loop_range()
                } else {
                    (0, self.info.total_frames)
                };
                if limit == 0 || (self.looping && loop_start >= limit) {
                    self.stop_at_eof();
                    return;
                }
                if self.frame_pos >= limit {
                    if self.looping {
                        self.frame_pos = loop_start;
                        continue;
                    } else {
                        self.stop_at_eof();
                        return;
                    }
                }
                let avail_limit = (limit - self.frame_pos) as usize;
                let want = (out_frames - produced).min(avail_limit);
                if !self.ensure_buffered(self.frame_pos, want.min(DECODE_CHUNK_FRAMES)) {
                    if self.looping {
                        self.frame_pos = loop_start;
                        if !self.ensure_buffered(self.frame_pos, 1) {
                            self.stop_at_eof();
                            return;
                        }
                        continue;
                    }
                    self.stop_at_eof();
                    return;
                }
                let off = (self.frame_pos - self.buf_start) as usize;
                let count = want.min(self.buf.len() - off);
                if count == 0 {
                    self.stop_at_eof();
                    return;
                }
                let slice = &self.buf[off..off + count];
                self.amp_ring.push_slice(slice);
                pushed_amp = true;
                if gain > 0.0 {
                    for (i, &[l, r]) in slice.iter().enumerate() {
                        let dst = (produced + i) * 2;
                        out[dst] += f32::from(l) * gain_l;
                        out[dst + 1] += f32::from(r) * gain_r;
                    }
                }
                self.frame_pos += count as u64;
                produced += count;

                if self.frame_pos >= limit {
                    if self.looping {
                        self.frame_pos = loop_start;
                    } else {
                        self.stop_at_eof();
                        return;
                    }
                }
            }
        } else {
            while produced < out_frames {
                let (loop_start, limit) = if self.looping {
                    self.active_loop_range()
                } else {
                    (0, self.info.total_frames)
                };
                if limit == 0 || (self.looping && loop_start >= limit) {
                    self.stop_at_eof();
                    return;
                }
                if self.frame_pos >= limit {
                    if self.looping {
                        self.frame_pos = loop_start;
                        continue;
                    } else {
                        self.stop_at_eof();
                        return;
                    }
                }
                let Some(s0) = self.sample_at(self.frame_pos) else {
                    if self.looping && self.frame_pos > loop_start {
                        self.frame_pos = loop_start;
                        continue;
                    }
                    self.stop_at_eof();
                    return;
                };
                let next_idx = self.frame_pos + 1;
                let s1 = if next_idx < limit {
                    self.sample_at(next_idx).unwrap_or(s0)
                } else if self.looping {
                    self.loop_wrap_sample(loop_start)
                } else {
                    s0
                };

                if gain > 0.0 {
                    let t = self.frac_pos as f32;
                    let l = f32::from(s0[0]) + (f32::from(s1[0]) - f32::from(s0[0])) * t;
                    let r = f32::from(s0[1]) + (f32::from(s1[1]) - f32::from(s0[1])) * t;
                    let dst = produced * 2;
                    out[dst] += l * gain_l;
                    out[dst + 1] += r * gain_r;
                }

                self.amp_ring.push(s0);
                pushed_amp = true;
                produced += 1;

                let next_pos = self.frac_pos + step;
                let advance = next_pos.floor() as u64;
                self.frac_pos = (next_pos - (advance as f64)).clamp(0.0, 1.0 - f64::EPSILON);
                if advance > 0 {
                    self.advance_cursor_frames(advance, loop_start, limit);
                    if self.playback != Playback::Playing {
                        return;
                    }
                }
            }
        }

        if pushed_amp {
            self.amplitude = self.amp_ring.amplitude(self.info.channels);
        }
    }

    /// Advance cursor by `advance` integer source frames (wrapping or hitting EOF).
    fn advance_cursor_frames(&mut self, advance: u64, loop_start: u64, limit: u64) {
        if !self.looping {
            let next = self.frame_pos.saturating_add(advance);
            if next >= limit {
                self.stop_at_eof();
            } else {
                self.frame_pos = next;
            }
            return;
        }
        let loop_len = limit.saturating_sub(loop_start);
        if loop_len == 0 {
            self.stop_at_eof();
            return;
        }
        if self.frame_pos < limit {
            let dist = limit - self.frame_pos;
            if advance < dist {
                self.frame_pos += advance;
            } else {
                let rem = advance - dist;
                self.frame_pos = loop_start + (rem % loop_len);
            }
        } else {
            self.frame_pos = loop_start + (advance % loop_len);
        }
    }

    /// Deterministic headless advance by `delta_output_frames` at `MIXER_SAMPLE_RATE`.
    ///
    /// Small advances step frame-by-frame into `amp_ring`; large jumps compute the exact final
    /// cursor in O(1) and decode only the trailing native amplitude window so multi-second
    /// headless skips complete in microseconds with exact loop/EOF/amplitude fidelity.
    fn advance_headless(&mut self, delta_output_frames: u64) {
        if self.playback != Playback::Playing
            || self.decoder.is_silent()
            || delta_output_frames == 0
        {
            return;
        }
        if self.info.total_frames == 0 {
            self.stop_at_eof();
            return;
        }

        let (advance_frames, new_frac) = if self.info.sample_rate == MIXER_SAMPLE_RATE
            && self.frequency == 1000
            && self.frac_pos == 0.0
        {
            (delta_output_frames, 0.0)
        } else {
            let step = self.effective_rate() / f64::from(MIXER_SAMPLE_RATE);
            let total = self.frac_pos + (delta_output_frames as f64) * step;
            let whole = total.floor() as u64;
            let frac = (total - (whole as f64)).clamp(0.0, 1.0 - f64::EPSILON);
            (whole, frac)
        };

        if advance_frames == 0 {
            self.frac_pos = new_frac;
            return;
        }

        let win_cap = self.amp_ring.cap as u64;
        if self.category != Category::Movie && advance_frames <= win_cap.saturating_mul(2) {
            self.consume_source_frames_for_amp(advance_frames);
            if self.playback == Playback::Playing {
                self.frac_pos = new_frac;
            }
            return;
        }

        // Fast-forward path for large headless jumps (and O(1) cursor advance for movie audio
        // streams, which are never queried by `SoundAmplitude`).
        let (loop_start, limit) = if self.looping {
            self.active_loop_range()
        } else {
            (0, self.info.total_frames)
        };
        if limit == 0 || (self.looping && loop_start >= limit) {
            self.stop_at_eof();
            return;
        }
        let start_frame = self.frame_pos;
        let wrapped =
            self.looping && (start_frame >= limit || advance_frames >= limit - start_frame);
        self.advance_cursor_frames(advance_frames, loop_start, limit);
        if self.playback != Playback::Playing {
            return;
        }
        let target_frame = self.frame_pos;
        if self.category == Category::Movie {
            self.frac_pos = new_frac;
            return;
        }
        if !self.looping && !self.ensure_buffered(target_frame, 1) {
            self.stop_at_eof();
            return;
        }
        self.frac_pos = new_frac;
        self.fill_trailing_amp_window(target_frame, wrapped, loop_start, limit);
    }

    fn consume_source_frames_for_amp(&mut self, mut remaining: u64) {
        let mut pushed = false;
        while remaining > 0 {
            let (loop_start, limit) = if self.looping {
                self.active_loop_range()
            } else {
                (0, self.info.total_frames)
            };
            if limit == 0 || (self.looping && loop_start >= limit) {
                self.stop_at_eof();
                return;
            }
            if self.frame_pos >= limit {
                if self.looping {
                    self.frame_pos = loop_start;
                    continue;
                } else {
                    self.stop_at_eof();
                    return;
                }
            }
            let avail_limit = limit - self.frame_pos;
            let want = remaining.min(avail_limit).min(DECODE_CHUNK_FRAMES as u64) as usize;
            if !self.ensure_buffered(self.frame_pos, want) {
                if self.looping {
                    self.frame_pos = loop_start;
                    if !self.ensure_buffered(self.frame_pos, 1) {
                        self.stop_at_eof();
                        return;
                    }
                    continue;
                }
                self.stop_at_eof();
                return;
            }
            let off = (self.frame_pos - self.buf_start) as usize;
            let count = want.min(self.buf.len() - off);
            if count == 0 {
                self.stop_at_eof();
                return;
            }
            self.amp_ring.push_slice(&self.buf[off..off + count]);
            pushed = true;
            self.frame_pos += count as u64;
            remaining -= count as u64;
            if self.frame_pos >= limit {
                if self.looping {
                    self.frame_pos = loop_start;
                } else {
                    self.stop_at_eof();
                    return;
                }
            }
        }
        if pushed {
            self.amplitude = self.amp_ring.amplitude(self.info.channels);
        }
    }

    /// Populate `amp_ring` with the trailing `win_cap` source frames ending at `target_frame`
    /// after an O(1) headless fast-forward jump.
    fn fill_trailing_amp_window(
        &mut self,
        target_frame: u64,
        wrapped: bool,
        loop_start: u64,
        limit: u64,
    ) {
        self.amp_ring.clear();
        let win_cap = self.amp_ring.cap as u64;
        if wrapped && target_frame < loop_start.saturating_add(win_cap) {
            let after_wrap = target_frame.saturating_sub(loop_start);
            let before_wrap = win_cap
                .saturating_sub(after_wrap)
                .min(limit.saturating_sub(loop_start));
            let pre_start = limit.saturating_sub(before_wrap);
            self.decode_range_into_amp(pre_start, before_wrap);
            self.decode_range_into_amp(loop_start, after_wrap);
        } else {
            let win_start = target_frame.saturating_sub(win_cap);
            self.decode_range_into_amp(win_start, target_frame - win_start);
        }
        self.amplitude = self.amp_ring.amplitude(self.info.channels);
    }

    fn decode_range_into_amp(&mut self, mut pos: u64, mut count: u64) {
        while count > 0 {
            let want = count.min(DECODE_CHUNK_FRAMES as u64) as usize;
            if !self.ensure_buffered(pos, want) {
                break;
            }
            let off = (pos - self.buf_start) as usize;
            let got = want.min(self.buf.len() - off);
            if got == 0 {
                break;
            }
            self.amp_ring.push_slice(&self.buf[off..off + got]);
            pos += got as u64;
            count -= got as u64;
        }
    }
}

/// Pure-Rust software mixer implementing [`AudioBackend`] for deterministic headless execution
/// and feeding live SDL3 output.
pub struct SoftwareAudio {
    tracks: BTreeMap<SoundId, Track>,
    bgm: CategoryGain,
    se: CategoryGain,
    voice: CategoryGain,
    rendered_output_frames: u64,
}

impl Default for SoftwareAudio {
    fn default() -> Self {
        Self::new()
    }
}

impl SoftwareAudio {
    pub fn new() -> Self {
        Self {
            tracks: BTreeMap::new(),
            bgm: CategoryGain::default(),
            se: CategoryGain::default(),
            voice: CategoryGain::default(),
            rendered_output_frames: 0,
        }
    }

    pub(crate) fn prepare_track(src: &SoundSource) -> Result<PreparedTrack> {
        Ok(PreparedTrack {
            track: Track::open(src)?,
        })
    }

    pub(crate) fn prepare_movie_audio(path: &std::path::Path) -> Result<Option<PreparedTrack>> {
        Ok(Track::open_movie_audio(path)?.map(|track| PreparedTrack { track }))
    }

    pub(crate) fn insert_prepared(&mut self, id: SoundId, prepared: PreparedTrack) {
        self.tracks.insert(id, prepared.track);
    }

    pub(crate) fn remove_track(&mut self, id: SoundId) -> Option<Track> {
        self.tracks.remove(&id)
    }

    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    /// Mix all active streams into interleaved stereo `f32` samples (`[L0, R0, L1, R1, ...]`) at
    /// [`MIXER_SAMPLE_RATE`], clamping final output to `-1.0..=1.0`.
    pub fn mix_into(&mut self, out_interleaved_f32: &mut [f32]) {
        let len = out_interleaved_f32.len() & !1;
        let out = &mut out_interleaved_f32[..len];
        out.fill(0.0);
        if len == 0 {
            return;
        }
        let bgm = self.bgm;
        let se = self.se;
        let voice = self.voice;
        for track in self.tracks.values_mut() {
            let gain = match track.category {
                Category::Bgm => bgm,
                Category::Se => se,
                Category::Voice => voice,
                Category::Movie => CategoryGain::default(),
                Category::Silent => continue,
            };
            track.mix_into(out, gain);
        }
        for sample in out.iter_mut() {
            *sample = sample.clamp(-1.0, 1.0);
        }
    }
}

impl AudioBackend for SoftwareAudio {
    fn create(&mut self, id: SoundId, src: &SoundSource) -> Result<()> {
        let prepared = Self::prepare_track(src)?;
        self.insert_prepared(id, prepared);
        Ok(())
    }

    fn create_movie_audio(&mut self, id: SoundId, path: &std::path::Path) -> Result<bool> {
        let Some(prepared) = Self::prepare_movie_audio(path)? else {
            return Ok(false);
        };
        self.insert_prepared(id, prepared);
        Ok(true)
    }

    fn remove(&mut self, id: SoundId) {
        self.tracks.remove(&id);
    }

    fn set_playback(&mut self, id: SoundId, playback: Playback) {
        if let Some(track) = self.tracks.get_mut(&id) {
            track.set_playback(playback);
        }
    }

    fn set_volume(&mut self, id: SoundId, vol: i32) {
        if let Some(track) = self.tracks.get_mut(&id) {
            track.volume = vol;
        }
    }

    fn set_loop(&mut self, id: SoundId, looping: bool) {
        if let Some(track) = self.tracks.get_mut(&id) {
            track.looping = looping;
        }
    }

    fn set_loop_point(&mut self, id: SoundId, start_ms: i32, end_ms: i32) {
        if let Some(track) = self.tracks.get_mut(&id) {
            track.set_loop_point(start_ms, end_ms);
        }
    }

    fn seek_ms(&mut self, id: SoundId, ms: u64) {
        if let Some(track) = self.tracks.get_mut(&id) {
            let frame = ms_to_frame(ms, track.info.sample_rate);
            track.seek_to_frame(frame);
        }
    }

    fn set_pan(&mut self, id: SoundId, pan: i32) {
        if let Some(track) = self.tracks.get_mut(&id) {
            track.pan = pan.clamp(-1000, 1000);
        }
    }

    fn set_frequency(&mut self, id: SoundId, factor: i32) {
        if let Some(track) = self.tracks.get_mut(&id) {
            track.frequency = factor.max(1);
        }
    }

    fn set_category_gain(&mut self, cat: Category, enabled: bool, vol: i32) {
        let gain = CategoryGain {
            enabled,
            volume: vol.clamp(0, 1000),
        };
        match cat {
            Category::Bgm => self.bgm = gain,
            Category::Se => self.se = gain,
            Category::Voice => self.voice = gain,
            Category::Silent | Category::Movie => {}
        }
    }

    fn advance_to(&mut self, now_ms: u64) {
        let target_frames = ((u128::from(now_ms) * u128::from(MIXER_SAMPLE_RATE)) / 1000) as u64;
        if target_frames <= self.rendered_output_frames {
            return;
        }
        let delta_frames = target_frames - self.rendered_output_frames;
        self.rendered_output_frames = target_frames;
        for track in self.tracks.values_mut() {
            track.advance_headless(delta_frames);
        }
    }

    fn sync_clock_ms(&mut self, now_ms: u64) {
        self.rendered_output_frames =
            ((u128::from(now_ms) * u128::from(MIXER_SAMPLE_RATE)) / 1000) as u64;
    }

    fn duration_ms(&self, id: SoundId) -> u64 {
        self.tracks.get(&id).map_or(0, Track::duration_ms)
    }

    fn position_ms(&self, id: SoundId) -> u64 {
        self.tracks.get(&id).map_or(0, Track::position_ms)
    }

    fn remain_ms(&self, id: SoundId) -> u64 {
        self.tracks.get(&id).map_or(0, Track::remain_ms)
    }

    fn time_until_eof_ms(&self, id: SoundId) -> Option<u64> {
        self.tracks.get(&id).and_then(Track::time_until_eof_ms)
    }

    fn amplitude(&self, id: SoundId) -> u32 {
        self.tracks.get(&id).map_or(0, |t| t.amplitude)
    }

    fn is_playing(&self, id: SoundId) -> bool {
        self.tracks
            .get(&id)
            .is_some_and(|t| t.playback == Playback::Playing)
    }

    fn pause_if_playing(&mut self, id: SoundId) -> bool {
        if let Some(track) = self.tracks.get_mut(&id) {
            if track.playback == Playback::Playing {
                track.playback = Playback::Paused;
                return true;
            }
        }
        false
    }

    fn playback_state(&self, id: SoundId) -> (bool, u64) {
        self.tracks.get(&id).map_or((false, 0), |t| {
            (t.playback == Playback::Playing, t.position_ms())
        })
    }

    fn tracks_playback(&self) -> bool {
        true
    }

    fn track_count(&self) -> usize {
        self.tracks.len()
    }
}
