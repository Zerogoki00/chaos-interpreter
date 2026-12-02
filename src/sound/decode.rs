//! Streaming audio decoders over [`AssetStream`] for Ogg Vorbis (pure-Rust `symphonia`),
//! PCM WAVE, and synthetic `SILENT` streams.

use crate::sound::{Category, SoundSource};
use crate::vfs::AssetStream;
use anyhow::{bail, ensure, Context, Result};
use std::io::{self, Read, Seek, SeekFrom};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_VORBIS};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::default::codecs::VorbisDecoder;
use symphonia::default::formats::OggReader;

/// Default sample rate for `SILENT` streams (matches native primary buffer default).
pub(crate) const SILENT_SAMPLE_RATE: u32 = 44_100;

/// Maximum Vorbis block size (`bs1 <= 8192`) used as initial pre-roll when seeking so the MDCT
/// overlap-add window is fully primed before the target sample frame.
const VORBIS_SEEK_PREROLL_FRAMES: u64 = 8_192;

/// Escalating seek pre-roll distances (in frames) used to recover if `OggReader::seek`
/// overshoots `target_ts` or hits premature EOF on a continuation/final page.
const VORBIS_SEEK_PREROLLS: [u64; 3] = [VORBIS_SEEK_PREROLL_FRAMES, 65_536, u64::MAX];

/// Tail window scanned to locate the penultimate and final Ogg audio page granule positions
/// (`4 * OGG_PAGE_MAX_SIZE`, guaranteeing at least the final two pages are seen).
const OGG_TAIL_SCAN_BYTES: u64 = 256 * 1024;

/// Direct (unreflected, zero-init, zero-xorout) CRC-32 lookup table with polynomial `0x04C11DB7`
/// used by RFC 3533 Ogg page headers.
const OGG_CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            if (r & 0x8000_0000) != 0 {
                r = (r << 1) ^ 0x04c1_1db7;
            } else {
                r <<= 1;
            }
            bit += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
};

/// Verify the RFC 3533 CRC-32 checksum embedded at bytes `22..26` of an Ogg page.
fn ogg_page_crc_valid(page: &[u8]) -> bool {
    if page.len() < 27 {
        return false;
    }
    let stored = u32::from_le_bytes([page[22], page[23], page[24], page[25]]);
    let mut crc = 0u32;
    for &b in &page[..22] {
        crc = (crc << 8) ^ OGG_CRC_TABLE[((crc >> 24) as u8 ^ b) as usize];
    }
    for _ in 0..4 {
        crc = (crc << 8) ^ OGG_CRC_TABLE[(crc >> 24) as usize];
    }
    for &b in &page[26..] {
        crc = (crc << 8) ^ OGG_CRC_TABLE[((crc >> 24) as u8 ^ b) as usize];
    }
    crc == stored
}

#[derive(Clone, Copy, Debug, Default)]
struct OggPageBounds {
    /// True when the very first audio page of the Vorbis bitstream also carries the EOS flag.
    is_single_audio_page: bool,
    /// Granule position of the penultimate audio page (strictly before the EOS page), if any.
    last_page_prev_absgp: Option<u64>,
    /// Granule position of the EOS (final) audio page, if found.
    last_page_absgp: Option<u64>,
    /// True when a sequence-number discontinuity exists immediately before the final valid audio
    /// page (e.g. a corrupt-CRC page right before EOS was dropped).
    last_page_has_gap: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct OggWindowScan {
    prev_absgp: Option<u64>,
    last_absgp: Option<u64>,
    last_page_has_gap: bool,
    saw_target_page: bool,
}

fn parse_valid_ogg_page(buf: &[u8], off: usize) -> Option<(u8, i64, u32, u32, usize)> {
    if off.checked_add(27)? > buf.len() || &buf[off..off + 4] != b"OggS" || buf[off + 4] != 0 {
        return None;
    }
    let htype = buf[off + 5];
    let granule = i64::from_le_bytes(buf[off + 6..off + 14].try_into().ok()?);
    let page_serial = u32::from_le_bytes(buf[off + 14..off + 18].try_into().ok()?);
    let page_seq = u32::from_le_bytes(buf[off + 18..off + 22].try_into().ok()?);
    let nsegs = usize::from(buf[off + 26]);
    let segs_end = off.checked_add(27)?.checked_add(nsegs)?;
    if segs_end > buf.len() {
        return None;
    }
    let body_len: usize = buf[off + 27..segs_end]
        .iter()
        .map(|&b| usize::from(b))
        .sum();
    let next = segs_end.checked_add(body_len)?;
    if next > buf.len() || !ogg_page_crc_valid(&buf[off..next]) {
        return None;
    }
    Some((htype, granule, page_serial, page_seq, next))
}

fn scan_ogg_window(
    stream: &mut AssetStream,
    win_start: u64,
    win_end: u64,
    serial: u32,
) -> Option<OggWindowScan> {
    if win_end <= win_start {
        return None;
    }
    let len = (win_end - win_start) as usize;
    let mut buf = vec![0u8; len];
    stream.seek(SeekFrom::Start(win_start)).ok()?;
    stream.read_exact(&mut buf).ok()?;

    let mut off = 0usize;
    let mut scan = OggWindowScan::default();
    let mut last_valid_seq: Option<u32> = None;
    let mut pending_gap = false;
    while off + 27 <= buf.len() {
        if &buf[off..off + 4] == b"OggS" {
            if let Some((htype, granule, page_serial, page_seq, next)) =
                parse_valid_ogg_page(&buf, off)
            {
                let abs_pos = win_start + off as u64;
                if (htype & 0x02) != 0 && abs_pos > 0 {
                    // A new chained physical stream starts here (even if it reuses `serial`).
                    break;
                }
                if page_serial == serial {
                    scan.saw_target_page = true;
                    let seq_gap =
                        last_valid_seq.is_some_and(|prev| page_seq != prev.wrapping_add(1));
                    pending_gap |= seq_gap;
                    if granule > 0 {
                        scan.prev_absgp = scan.last_absgp;
                        scan.last_absgp = Some(granule as u64);
                        scan.last_page_has_gap = pending_gap;
                        pending_gap = false;
                    }
                    last_valid_seq = Some(page_seq);
                    if (htype & 0x04) != 0 {
                        if pending_gap {
                            scan.last_page_has_gap = true;
                        }
                        break;
                    }
                }
                off = next;
                continue;
            }
        }
        off += 1;
    }
    Some(scan)
}

/// Inspect Ogg page headers at the start and tail of `stream` without decoding audio packets.
///
/// This works around two `symphonia-format-ogg` 0.5 quirks:
/// 1. On single-audio-page Vorbis clips, `inspect_start_page` mistakes trailing EOS padding for
///    leading `start_delay`, which would chop samples from frame 0 after a seek when gapless
///    trimming is enabled.
/// 2. On multi-page Vorbis files whose final EOS page is also a continuation page (`htype & 5 == 5`),
///    `inspect_end_page` underestimates `end_delay` and shifts every packet timestamp on the final
///    page backwards by `-end_delay`.
fn probe_ogg_page_bounds(stream: &mut AssetStream) -> OggPageBounds {
    let mut bounds = OggPageBounds::default();
    let Ok(file_len) = stream.byte_len() else {
        return bounds;
    };
    if file_len < 27 || stream.seek(SeekFrom::Start(0)).is_err() {
        return bounds;
    }

    // 1. Walk CRC-verified pages from offset 0 until the first audio page of the BOS Vorbis stream.
    let mut target_serial: Option<u32> = None;
    let mut header_packets = 0usize;
    let mut first_audio_pos = 0u64;
    let mut page_pos = 0u64;
    let mut page_buf = Vec::new();

    for page_idx in 0..2_048 {
        if page_pos.saturating_add(27) > file_len || stream.seek(SeekFrom::Start(page_pos)).is_err()
        {
            break;
        }
        let mut header_buf = [0u8; 27];
        if stream.read_exact(&mut header_buf).is_err() || &header_buf[0..4] != b"OggS" {
            break;
        }
        if header_buf[4] != 0 {
            break;
        }
        let nsegs = usize::from(header_buf[26]);
        let mut segs_buf = [0u8; 255];
        if nsegs > 0 && stream.read_exact(&mut segs_buf[..nsegs]).is_err() {
            break;
        }
        let body_len: usize = segs_buf[..nsegs].iter().map(|&b| usize::from(b)).sum();
        let page_len = 27 + nsegs + body_len;
        let next_pos = page_pos.saturating_add(page_len as u64);
        if next_pos > file_len {
            break;
        }
        page_buf.resize(page_len, 0);
        page_buf[..27].copy_from_slice(&header_buf);
        page_buf[27..27 + nsegs].copy_from_slice(&segs_buf[..nsegs]);
        if body_len > 0 && stream.read_exact(&mut page_buf[27 + nsegs..]).is_err() {
            break;
        }
        if !ogg_page_crc_valid(&page_buf) {
            break;
        }

        let htype = header_buf[5];
        let granule = i64::from_le_bytes(header_buf[6..14].try_into().unwrap());
        let serial = u32::from_le_bytes(header_buf[14..18].try_into().unwrap());
        let body = &page_buf[27 + nsegs..];
        let completed_packets = segs_buf[..nsegs].iter().filter(|&&s| s < 255).count();

        if (htype & 0x02) != 0 {
            if target_serial.is_none() {
                // Check BOS payload starts with Vorbis identification packet `\x01vorbis`.
                if body.len() >= 7 && &body[..7] == b"\x01vorbis" {
                    target_serial = Some(serial);
                    header_packets = completed_packets;
                }
            } else if page_idx > 0 && header_packets >= 3 {
                break;
            }
        } else if Some(serial) == target_serial {
            let is_eos = (htype & 0x04) != 0;
            // Vorbis has 3 header packets (`\x01`, `\x03`, `\x05`) ending on a flushed page
            // (`granule == 0`); every subsequent page is an audio page even if `granule == -1`.
            let is_audio_page = header_packets >= 3 || granule > 0 || (is_eos && page_idx > 0);
            if is_audio_page {
                first_audio_pos = page_pos;
                if is_eos {
                    bounds.is_single_audio_page = true;
                    if granule >= 0 {
                        bounds.last_page_absgp = Some(granule as u64);
                    }
                    let _ = stream.seek(SeekFrom::Start(0));
                    return bounds;
                }
                break;
            }
            header_packets = header_packets.saturating_add(completed_packets);
        }
        page_pos = next_pos;
    }

    let Some(serial) = target_serial else {
        let _ = stream.seek(SeekFrom::Start(0));
        return bounds;
    };

    // 2. Multi-page stream: scan the trailing 256 KiB first. For chained physical streams where
    //    subsequent chained streams exceed 256 KiB, bisect to find the end of stream 1.
    let tail_start = file_len
        .saturating_sub(OGG_TAIL_SCAN_BYTES)
        .max(first_audio_pos);
    let mut scan = scan_ogg_window(stream, tail_start, file_len, serial).unwrap_or_default();

    if !scan.saw_target_page && tail_start > first_audio_pos {
        const PROBE_SPAN: u64 = 65_536;
        let mut lo = first_audio_pos;
        let mut hi = tail_start;
        while hi.saturating_sub(lo) > OGG_TAIL_SCAN_BYTES / 2 {
            let mid = lo + (hi - lo) / 2;
            let probe_end = mid.saturating_add(PROBE_SPAN).min(file_len);
            let probe = scan_ogg_window(stream, mid, probe_end, serial).unwrap_or_default();
            if probe.saw_target_page {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let win_start = lo
            .saturating_sub(OGG_TAIL_SCAN_BYTES / 2)
            .max(first_audio_pos);
        let win_end = hi.saturating_add(PROBE_SPAN).min(file_len);
        if let Some(bisected) = scan_ogg_window(stream, win_start, win_end, serial) {
            scan = bisected;
        }
    }

    bounds.last_page_prev_absgp = scan.prev_absgp;
    bounds.last_page_absgp = scan.last_absgp;
    bounds.last_page_has_gap = scan.last_page_has_gap;

    let _ = stream.seek(SeekFrom::Start(0));
    bounds
}

/// Native PCM bit depth preserved for the 4-sample amplitude estimator (`0x4626D0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SampleDepth {
    /// Unsigned 8-bit PCM shifted by `-128` into `-128..=127` (`scale = 1 / 128`).
    Pcm8,
    /// Signed 16-bit PCM in `-32768..=32767` (`scale = 1 / 32768`).
    Pcm16,
}

impl SampleDepth {
    #[inline]
    pub(crate) fn scale(self) -> f32 {
        match self {
            Self::Pcm8 => 1.0 / 128.0,
            Self::Pcm16 => 1.0 / 32768.0,
        }
    }
}

/// Static stream properties discovered when probing an audio source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StreamInfo {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    pub(crate) depth: SampleDepth,
    pub(crate) total_frames: u64,
}

impl StreamInfo {
    /// Truncated stream duration in milliseconds (`0x46171A`).
    pub(crate) fn duration_ms(self) -> u64 {
        if self.sample_rate == 0 {
            0
        } else {
            ((u128::from(self.total_frames) * 1000) / u128::from(self.sample_rate)) as u64
        }
    }
}

/// Streaming decoder backing one live sound object.
pub(crate) enum AudioDecoder {
    Vorbis(Box<VorbisStream>),
    Wav(WavStream),
    MovieAudio(Box<crate::movie::MovieAudioDecoder>),
    Silent,
}

impl AudioDecoder {
    /// Open a streaming decoder matching native `0x461630` probe order:
    /// `SILENT` -> Ogg Vorbis -> PCM WAVE fallback.
    pub(crate) fn open(src: &SoundSource) -> Result<Self> {
        if src.category == Category::Silent {
            return Ok(Self::Silent);
        }
        let asset = src
            .asset
            .as_ref()
            .context("non-silent sound source is missing its VFS asset")?;

        let stream = asset
            .open_stream()
            .with_context(|| format!("opening audio stream {asset}"))?;
        let vorbis_err = match VorbisStream::open(stream) {
            Ok(vorbis) => return Ok(Self::Vorbis(Box::new(vorbis))),
            Err(err) => err,
        };

        let stream = asset
            .open_stream()
            .with_context(|| format!("reopening audio stream {asset} for WAVE fallback"))?;
        match WavStream::open(stream) {
            Ok(wav) => Ok(Self::Wav(wav)),
            Err(wav_err) => bail!(
                "unrecognized audio stream {asset} (vorbis: {vorbis_err:#}; wav: {wav_err:#})"
            ),
        }
    }

    /// Open the embedded audio stream of a loose movie file (MPEG-PS MP2 / AVI PCM).
    pub(crate) fn open_movie_audio(path: &std::path::Path) -> Result<Option<Self>> {
        Ok(crate::movie::MovieAudioDecoder::open(path)?
            .map(|decoder| Self::MovieAudio(Box::new(decoder))))
    }

    pub(crate) fn info(&self) -> StreamInfo {
        match self {
            Self::Vorbis(v) => v.info,
            Self::Wav(w) => w.info,
            Self::MovieAudio(m) => StreamInfo {
                sample_rate: m.sample_rate(),
                channels: m.channels(),
                depth: SampleDepth::Pcm16,
                total_frames: m.total_frames(),
            },
            Self::Silent => StreamInfo {
                sample_rate: SILENT_SAMPLE_RATE,
                channels: 2,
                depth: SampleDepth::Pcm16,
                total_frames: 0,
            },
        }
    }

    pub(crate) fn is_silent(&self) -> bool {
        matches!(self, Self::Silent)
    }

    pub(crate) fn seek_frame(&mut self, frame: u64) -> Result<()> {
        match self {
            Self::Vorbis(v) => v.seek_frame(frame),
            Self::Wav(w) => w.seek_frame(frame),
            Self::MovieAudio(m) => m.seek_frame(frame),
            Self::Silent => Ok(()),
        }
    }

    /// Decode up to `out.len()` stereo-expanded frames into `out` starting at the current decoder
    /// cursor. Returns `0` at end of stream.
    ///
    /// For mono sources, both entries of `[i16; 2]` carry the mono sample so stereo mixing is
    /// uniform while mono amplitude estimation reads channel 0.
    pub(crate) fn read_frames(&mut self, out: &mut [[i16; 2]]) -> Result<usize> {
        match self {
            Self::Vorbis(v) => v.read_frames(out),
            Self::Wav(w) => w.read_frames(out),
            Self::MovieAudio(m) => m.read_frames(out),
            Self::Silent => {
                out.fill([0, 0]);
                Ok(out.len())
            }
        }
    }
}

struct AssetMediaSource {
    stream: AssetStream,
    len: Option<u64>,
}

impl AssetMediaSource {
    fn new(stream: AssetStream) -> Self {
        let len = stream.byte_len().ok();
        Self { stream, len }
    }
}

impl Read for AssetMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Seek for AssetMediaSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.stream.seek(pos)
    }
}

impl MediaSource for AssetMediaSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

pub(crate) struct VorbisStream {
    reader: OggReader,
    decoder: VorbisDecoder,
    track_id: u32,
    start_ts: u64,
    start_delay: u64,
    is_single_audio_page: bool,
    last_page_prev_absgp: Option<u64>,
    last_page_has_gap: bool,
    info: StreamInfo,
    sample_buf: Option<SampleBuffer<i16>>,
    pending: Vec<[i16; 2]>,
    pending_pos: usize,
    leading_silence: u64,
    /// Next frame index that `read_frames` will return (relative to `start_ts + start_delay`).
    current_frame: u64,
    eof: bool,
}

impl VorbisStream {
    fn open(mut stream: AssetStream) -> Result<Self> {
        let bounds = probe_ogg_page_bounds(&mut stream);
        let mss =
            MediaSourceStream::new(Box::new(AssetMediaSource::new(stream)), Default::default());
        // Disable `enable_gapless` so `symphonia-format-ogg` does not apply its buggy single-page
        // `start_delay` trim or shifted final-page `end_delay` timestamps; `VorbisStream` trims
        // leading delay (multi-page only) and trailing EOS padding directly.
        let mut reader = OggReader::try_new(
            mss,
            &FormatOptions {
                enable_gapless: false,
                ..Default::default()
            },
        )
        .context("opening Ogg container")?;

        let track = reader
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec == CODEC_TYPE_VORBIS)
            .context("Ogg stream contains no Vorbis audio track")?;
        let track_id = track.id;
        let params = track.codec_params.clone();
        let sample_rate = params
            .sample_rate
            .filter(|&r| r > 0)
            .context("Vorbis track missing valid sample rate")?;
        let channel_count = params
            .channels
            .map(|c| c.count())
            .filter(|&c| c > 0)
            .context("Vorbis track missing channel layout")?;
        let channels = channel_count.min(2) as u16;
        let start_ts = params.start_ts;
        let start_delay = if bounds.is_single_audio_page {
            0
        } else {
            u64::from(params.delay.unwrap_or(0))
        };
        let mut decoder = VorbisDecoder::try_new(&params, &DecoderOptions::default())
            .context("creating Vorbis decoder")?;

        let total_frames = if let Some(end_absgp) = bounds.last_page_absgp {
            end_absgp.saturating_sub(start_ts)
        } else if let Some(n) = params.n_frames {
            n.saturating_sub(start_delay)
                .saturating_sub(u64::from(params.padding.unwrap_or(0)))
        } else {
            // Rare fallback when the Ogg container lacks a trailing granulepos: scan once.
            let mut counted = 0u64;
            loop {
                match reader.next_packet() {
                    Ok(packet) => {
                        if packet.track_id() != track_id {
                            continue;
                        }
                        if let Ok(decoded) = decoder.decode(&packet) {
                            counted = counted.saturating_add(decoded.frames() as u64);
                        }
                    }
                    Err(SymphoniaError::IoError(err))
                        if err.kind() == io::ErrorKind::UnexpectedEof =>
                    {
                        break;
                    }
                    Err(SymphoniaError::ResetRequired) => {
                        // `OggReader` only emits `ResetRequired` on a new chained physical stream
                        // (`is_first_page`); always stop at stream 1 even if stream 2 reuses the serial.
                        break;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            let _ = reader.seek(
                SeekMode::Accurate,
                SeekTo::TimeStamp {
                    ts: start_ts,
                    track_id,
                },
            );
            decoder.reset();
            counted.saturating_sub(start_delay)
        };

        let mut vorbis = Self {
            reader,
            decoder,
            track_id,
            start_ts,
            start_delay,
            is_single_audio_page: bounds.is_single_audio_page,
            last_page_prev_absgp: bounds.last_page_prev_absgp,
            last_page_has_gap: bounds.last_page_has_gap,
            info: StreamInfo {
                sample_rate,
                channels,
                depth: SampleDepth::Pcm16,
                total_frames,
            },
            sample_buf: None,
            pending: Vec::new(),
            pending_pos: 0,
            leading_silence: 0,
            current_frame: 0,
            eof: total_frames == 0,
        };
        if start_delay > 0 && total_frames > 0 {
            vorbis.seek_frame(0)?;
        }
        Ok(vorbis)
    }

    fn seek_frame(&mut self, frame: u64) -> Result<()> {
        let target = frame.min(self.info.total_frames);
        self.pending.clear();
        self.pending_pos = 0;
        self.leading_silence = 0;
        self.current_frame = target;
        if target >= self.info.total_frames {
            self.eof = true;
            return Ok(());
        }
        self.eof = false;

        let target_ts = self
            .start_ts
            .saturating_add(self.start_delay)
            .saturating_add(target);

        if self.is_single_audio_page || (target == 0 && self.start_delay == 0) {
            self.reader
                .seek(
                    SeekMode::Accurate,
                    SeekTo::TimeStamp {
                        ts: self.start_ts,
                        track_id: self.track_id,
                    },
                )
                .with_context(|| format!("seeking Vorbis stream to frame {target}"))?;
            self.decoder.reset();
            if target_ts == self.start_ts {
                return Ok(());
            }
            return self.advance_to_ts_from_start(target_ts);
        }

        // Anchor strictly before the final EOS page when seeking near EOF so we prime and anchor
        // timestamps on a non-final page whose granulepos is exact (avoiding `symphonia-format-ogg`
        // final-page continuation timestamp skew).
        let anchor_ts = match self.last_page_prev_absgp {
            Some(prev) => target_ts.min(prev.saturating_add(self.start_delay)),
            None => target_ts,
        };

        let mut tried_start = false;
        for &preroll in &VORBIS_SEEK_PREROLLS {
            let prime_ts = if preroll == u64::MAX {
                self.start_ts
            } else {
                anchor_ts.saturating_sub(preroll).max(self.start_ts)
            };
            if prime_ts == self.start_ts {
                if tried_start {
                    break;
                }
                tried_start = true;
            }
            self.pending.clear();
            self.pending_pos = 0;
            self.leading_silence = 0;
            match self.reader.seek(
                SeekMode::Accurate,
                SeekTo::TimeStamp {
                    ts: prime_ts,
                    track_id: self.track_id,
                },
            ) {
                Ok(_) => {}
                Err(_) if prime_ts > self.start_ts => continue,
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("seeking Vorbis stream to frame {target}"));
                }
            }
            self.decoder.reset();

            if prime_ts == self.start_ts {
                return self.advance_to_ts_from_start(target_ts);
            }
            if self.advance_to_ts_from_midstream(target_ts)? {
                return Ok(());
            }
        }
        self.eof = true;
        Ok(())
    }

    fn allow_gap_pad(&self, ts: u64) -> bool {
        !self.is_single_audio_page
            && (self.last_page_has_gap
                || self
                    .last_page_prev_absgp
                    .is_none_or(|prev| ts < prev.saturating_add(self.start_delay)))
    }

    fn advance_to_ts_from_start(&mut self, target_ts: u64) -> Result<()> {
        let mut stream_ts = self.start_ts;
        loop {
            let Some((pkt_ts, frames_decoded)) = self.decode_next_packet()? else {
                if self.last_page_has_gap && self.current_frame < self.info.total_frames {
                    self.leading_silence = self.info.total_frames - self.current_frame;
                } else {
                    self.eof = true;
                }
                return Ok(());
            };
            if frames_decoded == 0 {
                continue;
            }
            let cur_ts = if pkt_ts > stream_ts && self.allow_gap_pad(stream_ts) {
                pkt_ts
            } else {
                stream_ts
            };
            let cur_end = cur_ts.saturating_add(frames_decoded as u64);
            stream_ts = cur_end;
            if cur_end <= target_ts {
                self.pending.clear();
                self.pending_pos = 0;
                continue;
            }
            if cur_ts > target_ts {
                self.leading_silence = cur_ts - target_ts;
                self.pending_pos = 0;
            } else {
                let skip = (target_ts - cur_ts) as usize;
                self.pending_pos = skip.min(self.pending.len());
            }
            return Ok(());
        }
    }

    fn advance_to_ts_from_midstream(&mut self, target_ts: u64) -> Result<bool> {
        let mut stream_ts: Option<u64> = None;
        loop {
            let Some((pkt_ts, frames_decoded)) = self.decode_next_packet()? else {
                return Ok(false);
            };
            if frames_decoded == 0 {
                continue;
            }
            let cur_ts = match stream_ts {
                None => {
                    if pkt_ts > target_ts {
                        // OggReader overshot `target_ts`; retry with a wider pre-roll.
                        return Ok(false);
                    }
                    pkt_ts
                }
                Some(expected) => {
                    if pkt_ts > expected && self.allow_gap_pad(expected) {
                        pkt_ts
                    } else {
                        expected
                    }
                }
            };
            let cur_end = cur_ts.saturating_add(frames_decoded as u64);
            stream_ts = Some(cur_end);
            if cur_end <= target_ts {
                self.pending.clear();
                self.pending_pos = 0;
                continue;
            }
            if cur_ts > target_ts {
                self.leading_silence = cur_ts - target_ts;
                self.pending_pos = 0;
            } else {
                let skip = (target_ts - cur_ts) as usize;
                self.pending_pos = skip.min(self.pending.len());
            }
            return Ok(true);
        }
    }

    fn decode_next_packet(&mut self) -> Result<Option<(u64, usize)>> {
        self.pending.clear();
        self.pending_pos = 0;
        loop {
            let packet = match self.reader.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(None);
                }
                Err(SymphoniaError::ResetRequired) => {
                    // `OggReader` only emits `ResetRequired` on a new chained physical stream
                    // (`is_first_page`); treat the original logical bitstream as finished even if
                    // the chained stream reuses the same serial number.
                    return Ok(None);
                }
                Err(err) => return Err(err).context("reading Ogg Vorbis packet"),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let pkt_ts = packet.ts();
            let decoded = match self.decoder.decode(&packet) {
                Ok(decoded) => decoded,
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => return Err(err).context("decoding Vorbis packet"),
            };
            let frames = decoded.frames();
            if frames == 0 {
                return Ok(Some((pkt_ts, 0)));
            }
            let spec = *decoded.spec();
            let src_channels = spec.channels.count().max(1);
            let need_realloc = self
                .sample_buf
                .as_ref()
                .is_none_or(|buf| buf.capacity() < decoded.capacity() * src_channels);
            if need_realloc {
                self.sample_buf = Some(SampleBuffer::<i16>::new(decoded.capacity() as u64, spec));
            }
            let sample_buf = self.sample_buf.as_mut().unwrap();
            sample_buf.copy_interleaved_ref(decoded);
            let samples = sample_buf.samples();
            self.pending.reserve(frames);
            if src_channels == 1 {
                for &s in samples.iter().take(frames) {
                    self.pending.push([s, s]);
                }
            } else {
                for chunk in samples.chunks_exact(src_channels).take(frames) {
                    self.pending.push([chunk[0], chunk[1]]);
                }
            }
            return Ok(Some((pkt_ts, frames)));
        }
    }

    fn read_frames(&mut self, out: &mut [[i16; 2]]) -> Result<usize> {
        let mut written = 0;
        while written < out.len() {
            let remaining_stream = self.info.total_frames.saturating_sub(self.current_frame);
            if remaining_stream == 0 || self.eof {
                self.eof = true;
                break;
            }
            if self.leading_silence > 0 {
                let want = (out.len() - written)
                    .min(self.leading_silence as usize)
                    .min(remaining_stream as usize);
                out[written..written + want].fill([0, 0]);
                self.leading_silence -= want as u64;
                self.current_frame += want as u64;
                written += want;
                continue;
            }
            if self.pending_pos < self.pending.len() {
                let avail = self.pending.len() - self.pending_pos;
                let want = (out.len() - written)
                    .min(avail)
                    .min(remaining_stream as usize);
                out[written..written + want]
                    .copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + want]);
                self.pending_pos += want;
                self.current_frame += want as u64;
                written += want;
                continue;
            }
            let expected_ts = self
                .start_ts
                .saturating_add(self.start_delay)
                .saturating_add(self.current_frame);
            match self.decode_next_packet()? {
                Some((_, 0)) => continue,
                Some((pkt_ts, _)) => {
                    // If `OggReader` dropped a corrupt-CRC page midstream (such as shipped
                    // `sound/bgm/ch08.ogg` page `seq=52`), pad the missing frames with silence so
                    // linear playback stays timestamp-aligned with `seek_frame` and `total_frames`.
                    if pkt_ts > expected_ts && self.allow_gap_pad(expected_ts) {
                        self.leading_silence = pkt_ts - expected_ts;
                    }
                    continue;
                }
                None => {
                    if self.last_page_has_gap && self.current_frame < self.info.total_frames {
                        self.leading_silence = self.info.total_frames - self.current_frame;
                        continue;
                    }
                    self.eof = true;
                    break;
                }
            }
        }
        Ok(written)
    }
}

/// PCM subformat GUID for `WAVE_FORMAT_EXTENSIBLE`: `00000001-0000-0010-8000-00aa00389b71`.
const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

pub(crate) struct WavStream {
    stream: AssetStream,
    info: StreamInfo,
    raw_bits_per_sample: u16,
    block_align: u16,
    data_offset: u64,
    current_frame: u64,
    scratch: Vec<u8>,
}

impl WavStream {
    fn open(mut stream: AssetStream) -> Result<Self> {
        let file_len = stream.byte_len().context("querying WAVE stream length")?;
        stream.seek(SeekFrom::Start(0))?;
        let mut riff = [0u8; 12];
        stream
            .read_exact(&mut riff)
            .context("reading RIFF/WAVE header")?;
        ensure!(
            &riff[0..4] == b"RIFF" && &riff[8..12] == b"WAVE",
            "not a RIFF/WAVE stream"
        );

        let mut fmt: Option<(u32, u16, u16, u16)> = None;
        let mut data: Option<(u64, u64)> = None;

        let mut pos = 12u64;
        while pos.saturating_add(8) <= file_len {
            stream.seek(SeekFrom::Start(pos))?;
            let mut header = [0u8; 8];
            if stream.read_exact(&mut header).is_err() {
                break;
            }
            let chunk_id = &header[0..4];
            let chunk_size = u64::from(u32::from_le_bytes(header[4..8].try_into().unwrap()));
            let payload_start = pos + 8;

            if chunk_id == b"fmt " {
                ensure!(
                    chunk_size >= 16,
                    "WAVE fmt chunk too short ({chunk_size} bytes)"
                );
                let read_len = chunk_size.min(64) as usize;
                let mut buf = vec![0u8; read_len];
                stream
                    .read_exact(&mut buf)
                    .context("reading WAVE fmt chunk")?;
                let format_tag = u16::from_le_bytes([buf[0], buf[1]]);
                let channels = u16::from_le_bytes([buf[2], buf[3]]);
                let sample_rate = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let block_align = u16::from_le_bytes([buf[12], buf[13]]);
                let bits_per_sample = u16::from_le_bytes([buf[14], buf[15]]);

                let is_pcm = match format_tag {
                    1 => true,
                    0xFFFE if read_len >= 40 => buf[24..40] == KSDATAFORMAT_SUBTYPE_PCM,
                    _ => false,
                };
                ensure!(is_pcm, "unsupported WAVE format tag 0x{format_tag:04x}");
                ensure!(
                    matches!(channels, 1 | 2),
                    "unsupported WAVE channel count {channels}"
                );
                ensure!(sample_rate > 0, "WAVE sample rate must be nonzero");
                ensure!(
                    matches!(bits_per_sample, 8 | 16 | 24 | 32),
                    "unsupported WAVE bit depth {bits_per_sample}"
                );
                let min_align = channels * (bits_per_sample / 8);
                ensure!(
                    block_align >= min_align,
                    "invalid WAVE block_align {block_align} (expected >= {min_align})"
                );
                fmt = Some((sample_rate, channels, bits_per_sample, block_align));
            } else if chunk_id == b"data" {
                let available = file_len.saturating_sub(payload_start);
                data = Some((payload_start, chunk_size.min(available)));
                if fmt.is_some() {
                    break;
                }
            }

            // RIFF chunks are padded to an even byte boundary.
            let padded = chunk_size.saturating_add(chunk_size & 1);
            pos = match payload_start.checked_add(padded) {
                Some(next) => next,
                None => break,
            };
        }

        let (sample_rate, channels, raw_bits_per_sample, block_align) =
            fmt.context("WAVE stream missing fmt chunk")?;
        let (data_offset, data_bytes) = data.context("WAVE stream missing data chunk")?;
        let total_frames = data_bytes / u64::from(block_align);
        let depth = if raw_bits_per_sample == 8 {
            SampleDepth::Pcm8
        } else {
            SampleDepth::Pcm16
        };

        stream.seek(SeekFrom::Start(data_offset))?;

        Ok(Self {
            stream,
            info: StreamInfo {
                sample_rate,
                channels,
                depth,
                total_frames,
            },
            raw_bits_per_sample,
            block_align,
            data_offset,
            current_frame: 0,
            scratch: Vec::new(),
        })
    }

    fn seek_frame(&mut self, frame: u64) -> Result<()> {
        let target = frame.min(self.info.total_frames);
        let byte_offset = self
            .data_offset
            .saturating_add(target.saturating_mul(u64::from(self.block_align)));
        self.stream
            .seek(SeekFrom::Start(byte_offset))
            .with_context(|| format!("seeking WAVE stream to frame {target}"))?;
        self.current_frame = target;
        Ok(())
    }

    fn read_frames(&mut self, out: &mut [[i16; 2]]) -> Result<usize> {
        let remaining = self.info.total_frames.saturating_sub(self.current_frame);
        let to_read = (out.len() as u64).min(remaining) as usize;
        if to_read == 0 {
            return Ok(0);
        }
        let align = usize::from(self.block_align);
        let byte_len = to_read * align;
        if self.scratch.len() < byte_len {
            self.scratch.resize(byte_len, 0);
        }
        let mut filled = 0;
        while filled < byte_len {
            let n = self
                .stream
                .read(&mut self.scratch[filled..byte_len])
                .context("reading WAVE PCM data")?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        let frames_read = filled / align;
        let channels = self.info.channels;
        for (dst, raw) in out[..frames_read]
            .iter_mut()
            .zip(self.scratch[..frames_read * align].chunks_exact(align))
        {
            *dst = decode_wav_frame(raw, channels, self.raw_bits_per_sample);
        }
        self.current_frame += frames_read as u64;
        Ok(frames_read)
    }
}

#[inline]
fn decode_wav_frame(raw: &[u8], channels: u16, bits_per_sample: u16) -> [i16; 2] {
    match (bits_per_sample, channels) {
        (8, 1) => {
            let s = i16::from(raw[0]) - 128;
            [s, s]
        }
        (8, _) => [i16::from(raw[0]) - 128, i16::from(raw[1]) - 128],
        (16, 1) => {
            let s = i16::from_le_bytes([raw[0], raw[1]]);
            [s, s]
        }
        (16, _) => [
            i16::from_le_bytes([raw[0], raw[1]]),
            i16::from_le_bytes([raw[2], raw[3]]),
        ],
        (24, 1) => {
            let s = i16::from_le_bytes([raw[1], raw[2]]);
            [s, s]
        }
        (24, _) => [
            i16::from_le_bytes([raw[1], raw[2]]),
            i16::from_le_bytes([raw[4], raw[5]]),
        ],
        (32, 1) => {
            let s = i16::from_le_bytes([raw[2], raw[3]]);
            [s, s]
        }
        (32, _) => [
            i16::from_le_bytes([raw[2], raw[3]]),
            i16::from_le_bytes([raw[6], raw[7]]),
        ],
        _ => [0, 0],
    }
}
