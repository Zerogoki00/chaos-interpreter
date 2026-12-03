use crate::image::ImageSurface;
use anyhow::{ensure, Context, Result};
use ffmpeg::format::{context::StreamIo, Pixel, Sample};
use ffmpeg::software::scaling::{context::Context as Scaler, flag::Flags};
use ffmpeg::{decoder, format, frame::Audio, frame::Video, media, Packet, Rational, Rescale};
use ffmpeg_next as ffmpeg;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub(crate) fn init_ffmpeg() -> Result<()> {
    static INIT: OnceLock<Result<(), ffmpeg::Error>> = OnceLock::new();
    (*INIT.get_or_init(ffmpeg::init))?;
    Ok(())
}

fn open_container(path: &Path) -> Result<format::context::Input> {
    let io = StreamIo::from_read_seek(File::open(path)?)?;
    // The game supplies a single loose file. Probe the two installed container
    // families and the lossless NUT replay format. All bytes come from our AVIO
    // handle, so a demuxer has no URL protocol for opening additional inputs.
    let mut options = ffmpeg::Dictionary::new();
    options.set("format_whitelist", "mpeg,avi,nut");
    options.set("protocol_whitelist", "");
    format::input_from_stream(io, None, Some(options)).map_err(|error| {
        if error
            == (ffmpeg::Error::Other {
                errno: ffmpeg::error::EINVAL,
            })
        {
            // avformat_open_input uses EINVAL for a format outside its whitelist.
            ffmpeg::Error::InvalidData.into()
        } else {
            error.into()
        }
    })
}

/// The displayed movie surface and one decoded picture of lookahead. Times passed by
/// the scene are measured from playback start, independent of host time or presentation.
pub struct MovieDecoder {
    path: PathBuf,
    reader: VideoReader,
    scaler: Scaler,
    bgr: Video,
    surface: ImageSurface,
    next: Option<Picture>,
    current_pts: u64,
    end: Option<u64>,
    finished: bool,
}

impl MovieDecoder {
    /// An unrecognized or empty movie cannot create a native scene object.
    pub fn open(path: &Path, packed_alpha: bool) -> Result<Option<Self>> {
        init_ffmpeg()?;
        match Self::open_video(path, packed_alpha) {
            Err(error)
                if matches!(
                    error.downcast_ref::<ffmpeg::Error>(),
                    Some(
                        ffmpeg::Error::InvalidData
                            | ffmpeg::Error::Eof
                            | ffmpeg::Error::StreamNotFound
                            | ffmpeg::Error::DecoderNotFound
                            | ffmpeg::Error::DemuxerNotFound
                    )
                ) =>
            {
                Ok(None)
            }
            result => result
                .map(Some)
                .with_context(|| format!("opening movie {}", path.display())),
        }
    }

    fn open_video(path: &Path, packed_alpha: bool) -> Result<Self> {
        let mut reader = VideoReader::open(path)?;
        let first = reader.next_picture()?.ok_or(ffmpeg::Error::Eof)?;
        let video = &first.frame;
        let width = i32::try_from(video.width())?;
        let height = i32::try_from(video.height())?;
        let height = if packed_alpha { height / 2 } else { height };
        ensure!(width > 0 && height > 0, "invalid movie dimensions");
        let surface = ImageSurface::allocate(width, height, i64::from(width), packed_alpha)?;
        let scaler = Scaler::get(
            video.format(),
            video.width(),
            video.height(),
            Pixel::BGR24,
            video.width(),
            video.height(),
            Flags::BILINEAR,
        )?;
        let bgr = Video::new(Pixel::BGR24, video.width(), video.height());
        // The binding's frame allocation does not report allocation errors.
        ensure!(
            !unsafe { bgr.is_empty() },
            "allocating movie conversion buffer"
        );
        let mut movie = Self {
            path: path.to_owned(),
            reader,
            scaler,
            bgr,
            surface,
            next: Some(first),
            current_pts: 0,
            end: None,
            finished: false,
        };
        movie.sample(0, false)?;
        Ok(movie)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn surface(&self) -> &ImageSurface {
        &self.surface
    }

    /// Presentation timestamp of the displayed picture, relative to the first picture.
    pub fn frame_pts_us(&self) -> u64 {
        let Rational(num, den) = self.reader.time_base;
        let us = u128::from(self.current_pts) * num as u128 * 1_000_000 / den as u128;
        u64::try_from(us).unwrap_or(u64::MAX)
    }

    pub fn finished(&self) -> bool {
        self.finished
    }

    /// Known end-of-stream time in milliseconds once EOF has been observed on a pass.
    pub fn known_end_ms(&self) -> Option<u64> {
        let end = self.end?;
        let Rational(num, den) = self.reader.time_base;
        let ms = u128::from(end) * num as u128 * 1000 / den as u128;
        Some(u64::try_from(ms).unwrap_or(u64::MAX))
    }

    /// Stream duration in milliseconds: exact decoded EOF once observed, otherwise the video
    /// stream's probed header duration if positive.
    pub fn duration_ms(&self) -> Option<u64> {
        self.known_end_ms().or(self.reader.probed_duration_ms)
    }

    /// For a looping stream whose exact EOF `end` has been observed, return `(loop_index, wrapped_ms)`
    /// computed directly in the video stream's rational `time_base` so audio wrap re-syncs never
    /// accumulate rounding drift relative to video loops.
    pub(crate) fn loop_position(&self, elapsed_ms: u64) -> Option<(u64, u64)> {
        let end = self.end.filter(|&e| e > 0)?;
        let Rational(num, den) = self.reader.time_base;
        let elapsed = u128::from(elapsed_ms) * den as u128 / (num as u128 * 1000);
        let loop_idx = u64::try_from(elapsed / u128::from(end)).unwrap_or(u64::MAX);
        let target_tb = elapsed % u128::from(end);
        let wrapped_ms = u64::try_from(target_tb * num as u128 * 1000 / den as u128).unwrap_or(0);
        Some((loop_idx, wrapped_ms))
    }

    /// Seek to `ms` only when strictly within the stream's duration, returning `Ok(true)` if the
    /// seek took effect or `Ok(false)` if `ms >= duration_ms` (leaving the displayed picture
    /// pixel-identical, even on containers without header duration).
    pub fn seek_within_duration(&mut self, ms: u64, looping: bool) -> Result<bool> {
        if self.duration_ms().is_some_and(|dur| ms >= dur) {
            return Ok(false);
        }
        let prev_pts = self.current_pts;
        let prev_finished = self.finished;
        self.sample(ms, looping)?;
        if self.known_end_ms().is_some_and(|dur| ms >= dur) {
            // Rewind and restore the exact previously displayed presentation timestamp in
            // time_base units so an ignored seek never advances a paused or mid-interval frame.
            self.restore_pts(prev_pts, prev_finished)?;
            return Ok(false);
        }
        Ok(true)
    }

    fn restore_pts(&mut self, target_pts: u64, finished: bool) -> Result<()> {
        self.reader.rewind()?;
        self.next = Some(self.reader.next_picture()?.ok_or(ffmpeg::Error::Eof)?);
        self.current_pts = 0;
        while self.next.as_ref().is_some_and(|p| p.pts <= target_pts) {
            let picture = self.next.as_ref().unwrap();
            self.scaler.run(&picture.frame, &mut self.bgr)?;
            copy_pixels(&self.bgr, &mut self.surface);
            self.current_pts = picture.pts;
            self.next = self.reader.next_picture()?;
        }
        self.finished = finished;
        Ok(())
    }

    /// Advance a non-looping foreground `MoviePlay` stream. When a deterministic headless jump
    /// steps directly to or past the container's declared duration, finishes immediately without
    /// decoding discarded intermediate frames.
    pub fn sample_foreground(&mut self, elapsed_ms: u64) -> Result<()> {
        if self
            .duration_ms()
            .is_some_and(|dur| dur > 0 && elapsed_ms >= dur)
        {
            self.finished = true;
            return Ok(());
        }
        self.sample(elapsed_ms, false)
    }

    pub fn sample(&mut self, elapsed_ms: u64, looping: bool) -> Result<()> {
        let Rational(num, den) = self.reader.time_base;
        let elapsed = u128::from(elapsed_ms) * den as u128 / (num as u128 * 1000);
        loop {
            let target = match self.end {
                Some(end) if looping => (elapsed % u128::from(end)) as u64,
                _ => u64::try_from(elapsed).unwrap_or(u64::MAX),
            };
            if target < self.current_pts {
                self.reader.rewind()?;
                self.next = Some(self.reader.next_picture()?.ok_or(ffmpeg::Error::Eof)?);
            }
            while self.next.as_ref().is_some_and(|p| p.pts <= target) {
                let picture = self.next.as_ref().unwrap();
                self.scaler.run(&picture.frame, &mut self.bgr)?;
                copy_pixels(&self.bgr, &mut self.surface);
                self.current_pts = picture.pts;
                let picture_end = picture.pts.saturating_add(picture.duration);
                self.next = self.reader.next_picture()?;
                if self.next.is_none() {
                    self.end = Some(picture_end);
                }
            }
            // On the first pass, the last picture reveals the actual end of the video.
            // Apply any loops in one operation, even after a large guest-clock jump.
            if looping && self.end.is_some_and(|end| target >= end) {
                continue;
            }
            self.finished = !looping && self.end.is_some_and(|end| elapsed >= u128::from(end));
            return Ok(());
        }
    }
}

struct Picture {
    frame: Video,
    pts: u64,
    duration: u64,
}

struct VideoReader {
    input: format::context::Input,
    video: decoder::Video,
    stream: usize,
    time_base: Rational,
    // The first packet timestamp can be nonzero. Missing timestamps advance by
    // picture duration until a real decoder timestamp establishes the origin.
    origin: Option<(i64, u64)>,
    estimated_pts: u64,
    nominal_duration: u64,
    probed_duration_ms: Option<u64>,
    draining: bool,
}

impl VideoReader {
    fn open(path: &Path) -> Result<Self> {
        let input = open_container(path)?;
        let stream = input
            .streams()
            .best(media::Type::Video)
            .ok_or(ffmpeg::Error::StreamNotFound)?;
        let time_base = stream.time_base();
        ensure!(
            time_base.0 > 0 && time_base.1 > 0,
            "invalid movie time base"
        );
        let rate = stream.avg_frame_rate();
        let rate = if rate.0 > 0 && rate.1 > 0 {
            rate
        } else {
            stream.rate()
        };
        let nominal_duration = if rate.0 > 0 && rate.1 > 0 {
            (i64::from(rate.1) * i64::from(time_base.1))
                .div_euclid(i64::from(rate.0) * i64::from(time_base.0))
                .max(1) as u64
        } else {
            1
        };
        let probed_duration_ms = {
            let dur = stream.duration();
            if dur > 0 {
                let ms = u128::from(dur as u64) * time_base.0 as u128 * 1000 / time_base.1 as u128;
                Some(u64::try_from(ms).unwrap_or(u64::MAX))
            } else if input.duration() > 0 {
                let ms = u128::from(input.duration() as u64) * 1000
                    / u128::from(ffmpeg::ffi::AV_TIME_BASE as u64);
                Some(u64::try_from(ms).unwrap_or(u64::MAX))
            } else {
                None
            }
        };
        let mut codec =
            ffmpeg::codec::context::Context::from_parameters(stream.parameters())?.decoder();
        codec.set_packet_time_base(time_base);
        let video = codec.video()?;
        Ok(Self {
            stream: stream.index(),
            input,
            video,
            time_base,
            nominal_duration,
            probed_duration_ms,
            origin: None,
            estimated_pts: 0,
            draining: false,
        })
    }

    fn rewind(&mut self) -> Result<()> {
        // Keep the original file handle and discard reference pictures from the old
        // GOP. FFmpeg seeks in absolute microseconds, before the first displayed PTS.
        let start = self.origin.map_or(0, |(pts, _)| {
            pts.min(0)
                .rescale(self.time_base, ffmpeg::rescale::TIME_BASE)
        });
        self.input.seek(start, ..)?;
        self.video.flush();
        self.origin = None;
        self.estimated_pts = 0;
        self.draining = false;
        Ok(())
    }

    fn next_picture(&mut self) -> Result<Option<Picture>> {
        let mut frame = Video::empty();
        loop {
            match self.video.receive_frame(&mut frame) {
                Ok(()) => break,
                Err(ffmpeg::Error::Eof) => return Ok(None),
                Err(ffmpeg::Error::Other {
                    errno: ffmpeg::error::EAGAIN,
                }) => {}
                Err(e) => return Err(e).context("decoding movie picture"),
            }
            ensure!(!self.draining, "movie decoder requested a packet after EOF");
            let mut packet = Packet::empty();
            match packet.read(&mut self.input) {
                Ok(()) if packet.stream() == self.stream => self.video.send_packet(&packet)?,
                Ok(()) => {}
                Err(ffmpeg::Error::Eof) => {
                    self.video.send_eof()?;
                    self.draining = true;
                }
                Err(e) => return Err(e).context("reading movie packet"),
            }
        }
        let pts = if let Some(timestamp) = frame.timestamp().or(frame.pts()) {
            let (start, offset) = *self.origin.get_or_insert((timestamp, self.estimated_pts));
            offset.saturating_add_signed(timestamp.saturating_sub(start))
        } else {
            self.estimated_pts
        };
        let duration = frame.packet().duration;
        let duration = if duration > 0 {
            duration as u64
        } else {
            self.nominal_duration
        };
        self.estimated_pts = pts.saturating_add(duration);
        Ok(Some(Picture {
            frame,
            pts,
            duration,
        }))
    }
}

fn copy_pixels(video: &Video, surface: &mut ImageSurface) {
    let data = video.data(0);
    let pitch = video.stride(0);
    let height = surface.height as usize;
    let width = surface.width as usize;
    let start = if surface.has_alpha {
        video.height() as usize - 2 * height
    } else {
        0
    };
    for (y, dst) in surface.pixels.chunks_exact_mut(surface.stride).enumerate() {
        let start = (start + y) * pitch;
        let colors = &data[start..start + width * 3];
        if surface.has_alpha {
            let mask = &data[start + height * pitch..start + height * pitch + width * 3];
            copy_packed_row(colors, mask, dst);
        } else {
            for (pixel, bgr) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(colors.as_chunks::<3>().0)
            {
                *pixel = [bgr[0], bgr[1], bgr[2], 255];
            }
        }
    }
    surface.mark_dirty();
}

fn copy_packed_row(colors: &[u8], mask: &[u8], dst: &mut [u8]) {
    // The x86 converter at 0x457352 processes blocks of 16 pixels as eight pairs.
    // A zero low mask dword clears both pixels. The two MMX alpha lanes select
    // green and red respectively; the final single-pixel loop always selects green.
    let pairs = (dst.len() / 64) * 8;
    for i in 0..pairs {
        let c = &colors[i * 6..i * 6 + 6];
        let m = &mask[i * 6..i * 6 + 6];
        let pair = &mut dst[i * 8..i * 8 + 8];
        if m[..4] == [0; 4] {
            pair.fill(0);
        } else {
            pair.copy_from_slice(&[c[0], c[1], c[2], m[1], c[3], c[4], c[5], m[5]]);
        }
    }
    for ((pixel, color), alpha) in dst[pairs * 8..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(colors[pairs * 6..].as_chunks::<3>().0)
        .zip(mask[pairs * 6..].as_chunks::<3>().0)
    {
        *pixel = [color[0], color[1], color[2], alpha[1]];
    }
}

/// Streaming audio decoder for the audio track embedded inside a movie container (MPEG-PS MP2
/// or AVI PCM), converting decoded FFmpeg audio frames directly to stereo `i16` for [`crate::sound::SoftwareAudio`].
pub struct MovieAudioDecoder {
    input: format::context::Input,
    audio: decoder::Audio,
    stream: usize,
    time_base: Rational,
    start_time_us: i64,
    origin_pts: Option<i64>,
    last_frame_pts: Option<i64>,
    sample_rate: u32,
    channels: u16,
    total_frames: u64,
    pending: Vec<[i16; 2]>,
    pending_pos: usize,
    draining: bool,
    eof: bool,
}

impl MovieAudioDecoder {
    /// Open the primary audio stream of a movie file, returning `Ok(None)` if the file is
    /// unrecognized or contains no audio stream.
    pub fn open(path: &Path) -> Result<Option<Self>> {
        init_ffmpeg()?;
        match Self::open_audio(path) {
            Err(error)
                if matches!(
                    error.downcast_ref::<ffmpeg::Error>(),
                    Some(
                        ffmpeg::Error::InvalidData
                            | ffmpeg::Error::Eof
                            | ffmpeg::Error::StreamNotFound
                            | ffmpeg::Error::DecoderNotFound
                            | ffmpeg::Error::DemuxerNotFound
                    )
                ) =>
            {
                Ok(None)
            }
            result => result
                .map(Some)
                .with_context(|| format!("opening movie audio {}", path.display())),
        }
    }

    fn open_audio(path: &Path) -> Result<Self> {
        let input = open_container(path)?;
        let stream = input
            .streams()
            .best(media::Type::Audio)
            .ok_or(ffmpeg::Error::StreamNotFound)?;
        let stream_index = stream.index();
        let time_base = stream.time_base();
        let stream_start = stream.start_time();
        let stream_dur = stream.duration();
        let container_dur = input.duration();
        let container_start_us = unsafe { (*input.as_ptr()).start_time };
        let origin_pts = (stream_start != ffmpeg::ffi::AV_NOPTS_VALUE).then_some(stream_start);
        let start_time_us = if let Some(st) = origin_pts {
            if time_base.0 > 0 && time_base.1 > 0 {
                st.rescale(time_base, ffmpeg::rescale::TIME_BASE)
            } else {
                0
            }
        } else if container_start_us != ffmpeg::ffi::AV_NOPTS_VALUE {
            container_start_us
        } else {
            0
        };
        let mut codec =
            ffmpeg::codec::context::Context::from_parameters(stream.parameters())?.decoder();
        if time_base.0 > 0 && time_base.1 > 0 {
            codec.set_packet_time_base(time_base);
        }
        let audio = codec.audio()?;
        let sample_rate = audio.rate();
        ensure!(sample_rate > 0, "invalid movie audio sample rate");
        let channels = audio.channels().clamp(1, 2);

        let total_frames = if stream_dur > 0 && time_base.0 > 0 && time_base.1 > 0 {
            let frames = u128::from(stream_dur as u64)
                * u128::from(time_base.0 as u64)
                * u128::from(sample_rate)
                / u128::from(time_base.1 as u64);
            u64::try_from(frames).unwrap_or(u64::MAX / 2).max(1)
        } else if container_dur > 0 {
            let frames = u128::from(container_dur as u64) * u128::from(sample_rate)
                / u128::from(ffmpeg::ffi::AV_TIME_BASE as u64);
            u64::try_from(frames).unwrap_or(u64::MAX / 2).max(1)
        } else {
            u64::MAX / 2
        };

        Ok(Self {
            input,
            audio,
            stream: stream_index,
            time_base,
            start_time_us,
            origin_pts,
            last_frame_pts: None,
            sample_rate,
            channels,
            total_frames,
            pending: Vec::new(),
            pending_pos: 0,
            draining: false,
            eof: false,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }

    pub fn seek_frame(&mut self, frame: u64) -> Result<()> {
        // Ensure `origin_pts` is established before any non-zero seek so relative PTS math is exact
        // even for containers without a header `stream.start_time`.
        if frame > 0 && self.origin_pts.is_none() {
            let _ = self.decode_next_frame()?;
            if let Some(pts) = self.origin_pts {
                if self.time_base.0 > 0 && self.time_base.1 > 0 {
                    self.start_time_us = pts.rescale(self.time_base, ffmpeg::rescale::TIME_BASE);
                }
            }
        }

        let rel_us = if self.sample_rate > 0 {
            ((u128::from(frame) * u128::from(ffmpeg::ffi::AV_TIME_BASE as u64))
                / u128::from(self.sample_rate)) as i64
        } else {
            0
        };
        let seek_us = self.start_time_us.saturating_add(rel_us);
        // Back off by 250 ms before the target so compressed MPEG-PS MP2 frames re-sync cleanly
        // and warm up their synthesis filterbank before reaching `frame`.
        let backoff_us = if frame == 0 {
            self.start_time_us.min(0)
        } else {
            seek_us
                .saturating_sub(250_000)
                .max(self.start_time_us.min(0))
        };

        let reset_and_seek = |this: &mut Self, ts: i64, full_rewind: bool| {
            if full_rewind {
                let _ = this.input.seek(this.start_time_us.min(0), ..);
            } else if this.input.seek(ts, ..ts).is_err() {
                let _ = this.input.seek(ts, ..);
            }
            this.audio.flush();
            this.pending.clear();
            this.pending_pos = 0;
            this.draining = false;
            this.eof = false;
            this.last_frame_pts = None;
        };

        reset_and_seek(self, backoff_us, frame == 0);

        // Pre-roll from the landed packet to the exact target sample (critical for MPEG-PS
        // streams with non-zero start_time and coarse packet granularity).
        if frame > 0 && self.time_base.0 > 0 && self.time_base.1 > 0 {
            let tb_num = i128::from(self.time_base.0);
            let tb_den = i128::from(self.time_base.1);
            let sr = i128::from(self.sample_rate);
            let mut retried_from_start = false;
            loop {
                if !self.decode_next_frame()? {
                    self.eof = true;
                    break;
                }
                let Some(pts) = self.last_frame_pts else {
                    break;
                };
                let origin = *self.origin_pts.get_or_insert(pts);
                let delta_pts = i128::from(pts.saturating_sub(origin));
                let scaled = delta_pts * tb_num * sr;
                let frame_start = if scaled <= 0 {
                    0
                } else {
                    ((scaled + tb_den / 2) / tb_den) as u64
                };
                if frame_start > frame && !retried_from_start {
                    // Demuxer overshot `frame` (e.g. unindexed MPEG-PS); rewind to start and
                    // decode cleanly up to `frame`.
                    retried_from_start = true;
                    reset_and_seek(self, self.start_time_us.min(0), true);
                    continue;
                }
                let decoded_len = self.pending.len() as u64;
                if frame_start.saturating_add(decoded_len) <= frame {
                    self.pending.clear();
                    self.pending_pos = 0;
                    continue;
                }
                if frame_start < frame {
                    self.pending_pos = (frame - frame_start) as usize;
                }
                break;
            }
        }
        Ok(())
    }

    pub fn read_frames(&mut self, out: &mut [[i16; 2]]) -> Result<usize> {
        let mut written = 0;
        while written < out.len() {
            if self.pending_pos < self.pending.len() {
                let avail = self.pending.len() - self.pending_pos;
                let copy = avail.min(out.len() - written);
                out[written..written + copy]
                    .copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + copy]);
                self.pending_pos += copy;
                written += copy;
                continue;
            }
            if self.eof {
                break;
            }
            if !self.decode_next_frame()? {
                self.eof = true;
                break;
            }
        }
        Ok(written)
    }

    fn decode_next_frame(&mut self) -> Result<bool> {
        let mut frame = Audio::empty();
        loop {
            match self.audio.receive_frame(&mut frame) {
                Ok(()) => {
                    self.pending.clear();
                    self.pending_pos = 0;
                    self.last_frame_pts = frame.timestamp().or(frame.pts());
                    if let Some(pts) = self.last_frame_pts {
                        self.origin_pts.get_or_insert(pts);
                    }
                    convert_audio_frame_to_i16(&frame, &mut self.pending);
                    if !self.pending.is_empty() {
                        return Ok(true);
                    }
                }
                Err(ffmpeg::Error::Eof) => return Ok(false),
                Err(ffmpeg::Error::Other {
                    errno: ffmpeg::error::EAGAIN,
                }) => {
                    if self.draining {
                        return Ok(false);
                    }
                    let mut packet = Packet::empty();
                    match packet.read(&mut self.input) {
                        Ok(()) if packet.stream() == self.stream => {
                            let _ = self.audio.send_packet(&packet);
                        }
                        Ok(()) => {}
                        Err(ffmpeg::Error::Eof) => {
                            let _ = self.audio.send_eof();
                            self.draining = true;
                        }
                        Err(e) => return Err(e).context("reading movie audio packet"),
                    }
                }
                Err(e) => return Err(e).context("decoding movie audio frame"),
            }
        }
    }
}

fn convert_audio_frame_to_i16(frame: &Audio, out: &mut Vec<[i16; 2]>) {
    let samples = frame.samples();
    let channels = usize::from(frame.channels().max(1));
    if samples == 0 {
        return;
    }
    out.reserve(samples);

    let float_to_i16 = |v: f32| -> i16 { (v.clamp(-1.0, 1.0) * 32767.0).round() as i16 };
    let double_to_i16 = |v: f64| -> i16 { (v.clamp(-1.0, 1.0) * 32767.0).round() as i16 };
    let u8_to_i16 = |v: u8| -> i16 { (i16::from(v) - 128) << 8 };
    let i32_to_i16 = |v: i32| -> i16 { (v >> 16) as i16 };

    match frame.format() {
        Sample::I16(format::sample::Type::Packed) => {
            let bytes = frame.data(0);
            let stride = channels * 2;
            for i in 0..samples {
                let off = i * stride;
                if off + 2 > bytes.len() {
                    break;
                }
                let l = i16::from_ne_bytes([bytes[off], bytes[off + 1]]);
                let r = if channels >= 2 && off + 4 <= bytes.len() {
                    i16::from_ne_bytes([bytes[off + 2], bytes[off + 3]])
                } else {
                    l
                };
                out.push([l, r]);
            }
        }
        Sample::I16(format::sample::Type::Planar) => {
            let p0 = frame.data(0);
            let p1 = if channels >= 2 { frame.data(1) } else { p0 };
            for i in 0..samples {
                let off = i * 2;
                if off + 2 > p0.len() || off + 2 > p1.len() {
                    break;
                }
                let l = i16::from_ne_bytes([p0[off], p0[off + 1]]);
                let r = i16::from_ne_bytes([p1[off], p1[off + 1]]);
                out.push([l, r]);
            }
        }
        Sample::F32(format::sample::Type::Packed) => {
            let bytes = frame.data(0);
            let stride = channels * 4;
            for i in 0..samples {
                let off = i * stride;
                if off + 4 > bytes.len() {
                    break;
                }
                let l = float_to_i16(f32::from_ne_bytes(bytes[off..off + 4].try_into().unwrap()));
                let r = if channels >= 2 && off + 8 <= bytes.len() {
                    float_to_i16(f32::from_ne_bytes(
                        bytes[off + 4..off + 8].try_into().unwrap(),
                    ))
                } else {
                    l
                };
                out.push([l, r]);
            }
        }
        Sample::F32(format::sample::Type::Planar) => {
            let p0 = frame.data(0);
            let p1 = if channels >= 2 { frame.data(1) } else { p0 };
            for i in 0..samples {
                let off = i * 4;
                if off + 4 > p0.len() || off + 4 > p1.len() {
                    break;
                }
                let l = float_to_i16(f32::from_ne_bytes(p0[off..off + 4].try_into().unwrap()));
                let r = float_to_i16(f32::from_ne_bytes(p1[off..off + 4].try_into().unwrap()));
                out.push([l, r]);
            }
        }
        Sample::I32(format::sample::Type::Packed) => {
            let bytes = frame.data(0);
            let stride = channels * 4;
            for i in 0..samples {
                let off = i * stride;
                if off + 4 > bytes.len() {
                    break;
                }
                let l = i32_to_i16(i32::from_ne_bytes(bytes[off..off + 4].try_into().unwrap()));
                let r = if channels >= 2 && off + 8 <= bytes.len() {
                    i32_to_i16(i32::from_ne_bytes(
                        bytes[off + 4..off + 8].try_into().unwrap(),
                    ))
                } else {
                    l
                };
                out.push([l, r]);
            }
        }
        Sample::I32(format::sample::Type::Planar) => {
            let p0 = frame.data(0);
            let p1 = if channels >= 2 { frame.data(1) } else { p0 };
            for i in 0..samples {
                let off = i * 4;
                if off + 4 > p0.len() || off + 4 > p1.len() {
                    break;
                }
                let l = i32_to_i16(i32::from_ne_bytes(p0[off..off + 4].try_into().unwrap()));
                let r = i32_to_i16(i32::from_ne_bytes(p1[off..off + 4].try_into().unwrap()));
                out.push([l, r]);
            }
        }
        Sample::U8(format::sample::Type::Packed) => {
            let bytes = frame.data(0);
            for i in 0..samples {
                let off = i * channels;
                if off >= bytes.len() {
                    break;
                }
                let l = u8_to_i16(bytes[off]);
                let r = if channels >= 2 && off + 1 < bytes.len() {
                    u8_to_i16(bytes[off + 1])
                } else {
                    l
                };
                out.push([l, r]);
            }
        }
        Sample::U8(format::sample::Type::Planar) => {
            let p0 = frame.data(0);
            let p1 = if channels >= 2 { frame.data(1) } else { p0 };
            for i in 0..samples {
                if i >= p0.len() || i >= p1.len() {
                    break;
                }
                out.push([u8_to_i16(p0[i]), u8_to_i16(p1[i])]);
            }
        }
        Sample::F64(format::sample::Type::Packed) => {
            let bytes = frame.data(0);
            let stride = channels * 8;
            for i in 0..samples {
                let off = i * stride;
                if off + 8 > bytes.len() {
                    break;
                }
                let l = double_to_i16(f64::from_ne_bytes(bytes[off..off + 8].try_into().unwrap()));
                let r = if channels >= 2 && off + 16 <= bytes.len() {
                    double_to_i16(f64::from_ne_bytes(
                        bytes[off + 8..off + 16].try_into().unwrap(),
                    ))
                } else {
                    l
                };
                out.push([l, r]);
            }
        }
        Sample::F64(format::sample::Type::Planar) => {
            let p0 = frame.data(0);
            let p1 = if channels >= 2 { frame.data(1) } else { p0 };
            for i in 0..samples {
                let off = i * 8;
                if off + 8 > p0.len() || off + 8 > p1.len() {
                    break;
                }
                let l = double_to_i16(f64::from_ne_bytes(p0[off..off + 8].try_into().unwrap()));
                let r = double_to_i16(f64::from_ne_bytes(p1[off..off + 8].try_into().unwrap()));
                out.push([l, r]);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_relative_presentation_times_and_restarts_at_the_loop_boundary() -> Result<()> {
        // Lossless 4 × 2 BGR swatches in NUT. Encoded PTS are 280, 320, 440 ms
        // and the final picture lasts 40 ms. Each pixel's second and third frame
        // XOR the first frame's color channels with 0x55 and 0x88 respectively.
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/movie_timestamps.nut");
        let mut movie = MovieDecoder::open(&path, false)?.unwrap();
        let first = [
            16, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 0, 0, 0, 0, 17, 0, 0, 203, 0,
            255, 255, 255,
        ];
        assert_eq!(
            (
                movie.surface().width,
                movie.surface().height,
                movie.surface().stride
            ),
            (4, 2, 16)
        );
        assert!(!movie.surface().has_alpha);
        for (time, looping, pts, mask, finished) in [
            (0, false, 0, 0, false),
            (39, false, 0, 0, false),
            (40, false, 40_000, 0x55, false),
            (159, false, 40_000, 0x55, false),
            (160, false, 160_000, 0x88, false),
            (199, false, 160_000, 0x88, false),
            (200, false, 160_000, 0x88, true),
            (200, true, 0, 0, false),
            (600_047, true, 40_000, 0x55, false),
            (u64::MAX, true, 0, 0, false),
            (0, false, 0, 0, false),
        ] {
            movie.sample(time, looping)?;
            assert_eq!((movie.frame_pts_us(), movie.finished()), (pts, finished));
            for (pixel, &[b, g, r]) in movie
                .surface()
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .zip(first.as_chunks::<3>().0)
            {
                assert_eq!(*pixel, [b ^ mask, g ^ mask, r ^ mask, 255]);
            }
        }
        let packed = MovieDecoder::open(&path, true)?.unwrap();
        assert_eq!((packed.surface().width, packed.surface().height), (4, 1));
        assert!(packed.surface().has_alpha);
        assert_eq!(
            packed.surface().pixels,
            [16, 32, 48, 0, 64, 80, 96, 17, 112, 128, 144, 203, 160, 176, 192, 255]
        );
        Ok(())
    }

    #[test]
    fn packed_alpha_pairs_tail_and_color_rows_match_x86() -> Result<()> {
        // Top-down BGR input with asymmetric lower-half mask channels. These
        // two rows were read after the original IMediaSample converter 0x4570A0.
        let mut video = Video::new(Pixel::BGR24, 18, 4);
        let pitch = video.stride(0);
        for (y, row) in video.data_mut(0).chunks_exact_mut(pitch).enumerate() {
            for (x, pixel) in row[..54].as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let b = (2 + y * 37 + x * 11) as u8;
                *pixel = [b, b.wrapping_add(3), b.wrapping_add(103)];
            }
            if y >= 2 {
                row[..4].fill(0);
            }
        }
        let mut surface = ImageSurface::allocate(18, 2, 18, true)?;
        copy_pixels(&video, &mut surface);
        assert_eq!(
            hex::encode(&surface.pixels),
            concat!(
                "0000000000000000181b7f6523268ad42e31957b393ca0ea4447ab914f52b6005a5dc1a76568cc16",
                "7073d7bd7b7ee22c8689edd39194f8429c9f03e9a7aa0e58b2b519ffbdc0240a",
                "00000000000000003d40a48a484baff95356baa05e61c50f696cd0b67477db257f82e6cc8a8df13b",
                "9598fce2a0a30751abae12f8b6b91d67c1c4280ecccf337dd7da3e24e2e5492f"
            )
        );
        Ok(())
    }

    #[test]
    fn unrecognized_movie_does_not_create_a_decoder() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("invalid.ngs");
        std::fs::write(&path, b"no video stream")?;
        assert!(MovieDecoder::open(&path, false)?.is_none());
        Ok(())
    }

    #[test]
    fn movie_input_cannot_follow_a_reference_to_another_clip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("playlist.ngs");
        std::fs::write(
            &path,
            b"ffconcat version 1.0\nfile 'fixtures/movie_timestamps.nut'\n",
        )?;
        assert!(MovieDecoder::open(&path, false)?.is_none());
        Ok(())
    }

    #[test]
    fn loop_and_rewind_use_the_open_movie_after_its_path_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("clip.ngs");
        std::fs::write(&path, include_bytes!("../fixtures/movie_timestamps.nut"))?;
        let mut movie = MovieDecoder::open(&path, false)?.unwrap();
        let first = movie.surface().pixels.clone();
        movie.sample(160, false)?;
        let last = movie.surface().pixels.clone();
        assert_ne!(first, last);
        std::fs::rename(&path, dir.path().join("original.ngs"))?;
        std::fs::write(&path, b"a different file")?;
        movie.sample(200, true)?;
        assert_eq!(movie.surface().pixels, first);
        std::fs::remove_file(dir.path().join("original.ngs"))?;
        movie.sample(160, false)?;
        assert_eq!(movie.surface().pixels, last);
        movie.sample(0, false)?;
        assert_eq!(movie.surface().pixels, first);
        Ok(())
    }
}
