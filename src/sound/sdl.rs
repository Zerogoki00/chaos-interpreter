//! Live Linux audio output backed by an SDL3 playback `SDL_AudioStream` pulling from
//! [`SoftwareAudio`].

use super::mixer::{SoftwareAudio, MIXER_SAMPLE_RATE};
use super::{AudioBackend, Category, Playback, SoundId, SoundSource};
use anyhow::{Context, Result};
use sdl3::audio::AudioFormat;
use sdl3::sys::audio::{self, SDL_AudioSpec, SDL_AudioStream, SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK};
use std::ffi::{c_int, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

/// Maximum stereo frames mixed per chunk inside the SDL3 audio callback.
const CALLBACK_CHUNK_FRAMES: usize = 4_096;

struct CallbackState {
    mixer: Arc<Mutex<SoftwareAudio>>,
    scratch: Vec<f32>,
}

unsafe extern "C" fn audio_stream_callback(
    userdata: *mut c_void,
    stream: *mut SDL_AudioStream,
    additional_amount: c_int,
    _total_amount: c_int,
) {
    if userdata.is_null() || stream.is_null() || additional_amount <= 0 {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let state = &mut *(userdata as *mut CallbackState);
        let bytes_per_frame = 2 * std::mem::size_of::<f32>();
        let mut remaining_frames = (additional_amount as usize).div_ceil(bytes_per_frame);
        while remaining_frames > 0 {
            let chunk_frames = remaining_frames.min(CALLBACK_CHUNK_FRAMES);
            let sample_count = chunk_frames * 2;
            if state.scratch.len() < sample_count {
                state.scratch.resize(sample_count, 0.0);
            }
            let slice = &mut state.scratch[..sample_count];
            {
                let mut mixer = state
                    .mixer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                mixer.mix_into(slice);
            }
            let byte_len = (sample_count * std::mem::size_of::<f32>()) as c_int;
            if !audio::SDL_PutAudioStreamData(stream, slice.as_ptr().cast(), byte_len) {
                break;
            }
            remaining_frames -= chunk_frames;
        }
    }));
}

/// Real-time SDL3 audio output backend wrapping [`SoftwareAudio`].
///
/// Owns an `SDL_AudioStream` bound to the default SDL3 playback device and feeds it from the
/// software mixer on SDL3's audio thread. Drop order strictly destroys the stream before freeing
/// callback userdata or quitting the SDL audio subsystem.
pub struct SdlAudio {
    mixer: Arc<Mutex<SoftwareAudio>>,
    stream: NonNull<SDL_AudioStream>,
    userdata: *mut CallbackState,
    driver_name: String,
    _subsystem: sdl3::AudioSubsystem,
}

impl SdlAudio {
    /// Open the default SDL3 playback device at `44_100 Hz` stereo `f32` and start output.
    pub fn open() -> Result<Self> {
        let sdl = sdl3::init().context("initializing SDL3")?;
        let subsystem = sdl.audio().context("initializing SDL3 audio subsystem")?;
        let driver_name = unsafe {
            let ptr = audio::SDL_GetCurrentAudioDriver();
            if ptr.is_null() {
                "unknown".to_string()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        };

        let mixer = Arc::new(Mutex::new(SoftwareAudio::new()));
        let spec = SDL_AudioSpec {
            format: AudioFormat::f32_sys().into(),
            channels: 2,
            freq: MIXER_SAMPLE_RATE as c_int,
        };

        let userdata = Box::into_raw(Box::new(CallbackState {
            mixer: Arc::clone(&mixer),
            scratch: vec![0.0; CALLBACK_CHUNK_FRAMES * 2],
        }));

        let raw_stream = unsafe {
            audio::SDL_OpenAudioDeviceStream(
                SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK,
                &spec,
                Some(audio_stream_callback),
                userdata.cast(),
            )
        };
        let Some(stream) = NonNull::new(raw_stream) else {
            unsafe {
                drop(Box::from_raw(userdata));
            }
            return Err(sdl3::get_error()).context("opening SDL3 audio playback stream");
        };

        let resumed = unsafe { audio::SDL_ResumeAudioStreamDevice(stream.as_ptr()) };
        if !resumed {
            let err = sdl3::get_error();
            unsafe {
                audio::SDL_DestroyAudioStream(stream.as_ptr());
                drop(Box::from_raw(userdata));
            }
            return Err(err).context("resuming SDL3 audio playback device");
        }

        Ok(Self {
            mixer,
            stream,
            userdata,
            driver_name,
            _subsystem: subsystem,
        })
    }

    pub fn driver_name(&self) -> &str {
        &self.driver_name
    }

    fn lock_mixer(&self) -> std::sync::MutexGuard<'_, SoftwareAudio> {
        self.mixer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for SdlAudio {
    fn drop(&mut self) {
        unsafe {
            // Destroy the stream FIRST so SDL3 synchronously stops the audio callback thread
            // and closes the logical device before freeing `userdata` or quitting the subsystem.
            audio::SDL_DestroyAudioStream(self.stream.as_ptr());
            if !self.userdata.is_null() {
                drop(Box::from_raw(self.userdata));
                self.userdata = std::ptr::null_mut();
            }
        }
    }
}

impl AudioBackend for SdlAudio {
    fn create(&mut self, id: SoundId, src: &SoundSource) -> Result<()> {
        // Probe and open the VFS stream outside the mixer lock so the audio callback never stalls.
        let prepared = SoftwareAudio::prepare_track(src)?;
        self.lock_mixer().insert_prepared(id, prepared);
        Ok(())
    }

    fn create_movie_audio(&mut self, id: SoundId, path: &std::path::Path) -> Result<bool> {
        // Probe and open FFmpeg outside the mixer lock so the SDL3 audio callback never stalls.
        let Some(prepared) = SoftwareAudio::prepare_movie_audio(path)? else {
            return Ok(false);
        };
        self.lock_mixer().insert_prepared(id, prepared);
        Ok(true)
    }

    fn remove(&mut self, id: SoundId) {
        // Drop the removed track (and its open file handle) after releasing the lock.
        let removed = self.lock_mixer().remove_track(id);
        drop(removed);
    }

    fn set_playback(&mut self, id: SoundId, p: Playback) {
        self.lock_mixer().set_playback(id, p);
    }

    fn set_volume(&mut self, id: SoundId, vol: i32) {
        self.lock_mixer().set_volume(id, vol);
    }

    fn set_loop(&mut self, id: SoundId, looping: bool) {
        self.lock_mixer().set_loop(id, looping);
    }

    fn set_loop_point(&mut self, id: SoundId, start_ms: i32, end_ms: i32) {
        self.lock_mixer().set_loop_point(id, start_ms, end_ms);
    }

    fn seek_ms(&mut self, id: SoundId, ms: u64) {
        self.lock_mixer().seek_ms(id, ms);
    }

    fn set_pan(&mut self, id: SoundId, pan: i32) {
        self.lock_mixer().set_pan(id, pan);
    }

    fn set_frequency(&mut self, id: SoundId, factor: i32) {
        self.lock_mixer().set_frequency(id, factor);
    }

    fn set_category_gain(&mut self, cat: Category, enabled: bool, vol: i32) {
        self.lock_mixer().set_category_gain(cat, enabled, vol);
    }

    fn advance_to(&mut self, _now_ms: u64) {
        // Real-time playback is continuously driven by SDL3's audio thread; advancing here would
        // double-advance active streams.
    }

    fn sync_clock_ms(&mut self, now_ms: u64) {
        self.lock_mixer().sync_clock_ms(now_ms);
    }

    fn duration_ms(&self, id: SoundId) -> u64 {
        self.lock_mixer().duration_ms(id)
    }

    fn position_ms(&self, id: SoundId) -> u64 {
        self.lock_mixer().position_ms(id)
    }

    fn remain_ms(&self, id: SoundId) -> u64 {
        self.lock_mixer().remain_ms(id)
    }

    fn time_until_eof_ms(&self, id: SoundId) -> Option<u64> {
        self.lock_mixer().time_until_eof_ms(id)
    }

    fn amplitude(&self, id: SoundId) -> u32 {
        self.lock_mixer().amplitude(id)
    }

    fn is_playing(&self, id: SoundId) -> bool {
        self.lock_mixer().is_playing(id)
    }

    fn pause_if_playing(&mut self, id: SoundId) -> bool {
        self.lock_mixer().pause_if_playing(id)
    }

    fn playback_state(&self, id: SoundId) -> (bool, u64) {
        self.lock_mixer().playback_state(id)
    }

    fn tracks_playback(&self) -> bool {
        true
    }

    fn track_count(&self) -> usize {
        self.lock_mixer().track_count()
    }
}
