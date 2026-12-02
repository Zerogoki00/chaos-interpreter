use super::*;
use crate::vfs::Vfs;
use anyhow::Result;
use std::fs;
use tempfile::tempdir;

/// Build a valid little-endian PCM WAVE file with optional extra chunks before `data`.
fn make_wav(
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    extra_chunks: &[(&[u8; 4], &[u8])],
    pcm_data: &[u8],
) -> Vec<u8> {
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);

    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");

    // `fmt ` chunk (16 bytes)
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes()); // WAVE_FORMAT_PCM
    body.extend_from_slice(&channels.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&byte_rate.to_le_bytes());
    body.extend_from_slice(&block_align.to_le_bytes());
    body.extend_from_slice(&bits_per_sample.to_le_bytes());

    for &(tag, payload) in extra_chunks {
        body.extend_from_slice(tag);
        body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        body.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            body.push(0); // RIFF word alignment pad byte
        }
    }

    body.extend_from_slice(b"data");
    body.extend_from_slice(&(pcm_data.len() as u32).to_le_bytes());
    body.extend_from_slice(pcm_data);

    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn pcm16_bytes(frames: &[[i16; 2]], channels: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(frames.len() * usize::from(channels) * 2);
    for &[l, r] in frames {
        out.extend_from_slice(&l.to_le_bytes());
        if channels >= 2 {
            out.extend_from_slice(&r.to_le_bytes());
        }
    }
    out
}

fn npa_archive(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut toc = Vec::new();
    let mut payload = Vec::new();
    for (i, &(name, data)) in entries.iter().enumerate() {
        toc.extend((name.len() as u32).to_le_bytes());
        let base = 0xe1u8
            .wrapping_add(0x96)
            .wrapping_add(0x7f)
            .wrapping_add(0x98);
        toc.extend(name.iter().enumerate().map(|(j, b)| {
            b.wrapping_add(base)
                .wrapping_add(i as u8)
                .wrapping_add(4 * j as u8)
        }));
        toc.push(2);
        toc.extend(0u32.to_le_bytes());
        toc.extend((payload.len() as u32).to_le_bytes());
        toc.extend((data.len() as u32).to_le_bytes());
        toc.extend((data.len() as u32).to_le_bytes());
        payload.extend_from_slice(data);
    }
    let count = (entries.len() as u32).to_le_bytes();
    let mut file = b"NPA\x01\0\0\0NAGATO!!".to_vec();
    file.extend([0, 0]);
    file.extend(count);
    file.extend([0; 4]);
    file.extend(count);
    file.extend([0; 8]);
    file.extend((toc.len() as u32).to_le_bytes());
    file.extend(toc);
    file.extend(payload);
    file
}

#[test]
fn native_gain_curve_and_pan_law_match_directsound_formulas() {
    // Unity gain: vol=1000, enabled=true, cat=1000 -> 0 cB -> 1.0 linear.
    assert_eq!(native_volume_centibels(1000, true, 1000), 0);
    assert_eq!(native_gain_linear(1000, true, 1000), 1.0);

    // Half volume: 3322 * log10(0.5) = -1000.017 -> trunc -1000 cB (-10 dB).
    assert_eq!(native_volume_centibels(500, true, 1000), -1000);
    assert_eq!(native_volume_centibels(1000, true, 500), -1000);
    let half_lin = native_gain_linear(500, true, 1000);
    assert!((half_lin - 10.0_f32.powf(-0.5)).abs() < 1e-6, "{half_lin}");

    // Muted / zero / negative -> -10000 cB -> exact 0.0 linear.
    assert_eq!(native_volume_centibels(0, true, 1000), -10_000);
    assert_eq!(native_volume_centibels(-50, true, 1000), -10_000);
    assert_eq!(native_volume_centibels(1000, false, 1000), -10_000);
    assert_eq!(native_volume_centibels(1000, true, 0), -10_000);
    assert_eq!(native_gain_linear(0, true, 1000), 0.0);
    assert_eq!(native_gain_linear(1000, false, 1000), 0.0);

    // Over-range volume clamps to DirectSound maximum (0 cB).
    assert_eq!(native_volume_centibels(2000, true, 1000), 0);
    assert_eq!(native_volume_centibels(1, true, 1000), -9966);
    assert_eq!(native_volume_centibels(1, true, 500), -10_000);

    // DirectSound pan law (`-1000..=1000` -> `-10000..=10000` cB).
    assert_eq!(native_pan_gains(0), (1.0, 1.0));
    assert_eq!(native_pan_gains(-1000), (1.0, 0.0));
    assert_eq!(native_pan_gains(1000), (0.0, 1.0));
    assert_eq!(native_pan_gains(-2500), (1.0, 0.0));
    assert_eq!(native_pan_gains(2500), (0.0, 1.0));
    let (l_left, r_left) = native_pan_gains(-200);
    assert_eq!(l_left, 1.0);
    assert!((r_left - 0.1).abs() < 1e-6, "{r_left}");
    let (l_right, r_right) = native_pan_gains(200);
    assert!((l_right - 0.1).abs() < 1e-6, "{l_right}");
    assert_eq!(r_right, 1.0);
}

#[test]
fn native_four_sample_amplitude_handles_8bit_16bit_mono_stereo_and_i16_min() {
    assert_eq!(native_pcm_amplitude_16(&[], 1), 0);
    assert_eq!(native_pcm_amplitude_16(&[], 2), 0);
    assert_eq!(native_pcm_amplitude_8(&[], 1), 0);

    // 8 frames -> sampled indices: 0, 2, 6, 7.
    let frames16 = [
        [1000, -3000], // idx 0
        [9999, 9999],  // ignored
        [-2000, 4000], // idx 2
        [9999, 9999],  // ignored
        [9999, 9999],  // ignored
        [9999, 9999],  // ignored
        [5000, -1000], // idx 6
        [i16::MIN, 0], // idx 7 (|i16::MIN| == 32768 without overflow)
    ];
    // Mono: (1000 + 2000 + 5000 + 32768) >> 2 = 40768 >> 2 = 10192.
    assert_eq!(native_pcm_amplitude_16(&frames16, 1), 10_192);
    // Stereo: (1000+3000 + 2000+4000 + 5000+1000 + 32768+0) >> 3 = 48768 >> 3 = 6096.
    assert_eq!(native_pcm_amplitude_16(&frames16, 2), 6_096);

    // 8-bit centered on 128: indices 0, 2, 6, 7.
    let frames8 = [
        [128 + 20, 128 - 40], // idx 0: 20, 40
        [255, 0],             // ignored
        [128 - 60, 128 + 80], // idx 2: 60, 80
        [0, 255],
        [0, 255],
        [0, 255],
        [128, 128], // idx 6: 0, 0
        [0, 255],   // idx 7: 128, 127
    ];
    // Mono: (20 + 60 + 0 + 128) >> 2 = 208 >> 2 = 52.
    assert_eq!(native_pcm_amplitude_8(&frames8, 1), 52);
    // Stereo: (20+40 + 60+80 + 0+0 + 128+127) >> 3 = 455 >> 3 = 56.
    assert_eq!(native_pcm_amplitude_8(&frames8, 2), 56);
}

#[test]
fn wav_decoder_handles_8bit_16bit_extra_odd_chunks_packed_npa_and_rejects_garbage() -> Result<()> {
    let dir = tempdir()?;

    // 1. 8-bit mono WAV with odd-sized JUNK chunk and 100 ms of constant offset +40 from 128.
    let pcm8 = vec![128u8 + 40; 4410];
    let wav8 = make_wav(44_100, 1, 8, &[(b"JUNK", b"odd")], &pcm8);
    fs::write(dir.path().join("tone8.wav"), &wav8)?;

    // 2. 16-bit stereo WAV packed inside an NPA archive (`sound.npa`).
    let frames16 = vec![[16_384i16, -8_192i16]; 4410];
    let wav16 = make_wav(
        44_100,
        2,
        16,
        &[(b"LIST", b"info!")],
        &pcm16_bytes(&frames16, 2),
    );
    fs::write(
        dir.path().join("sound.npa"),
        npa_archive(&[(b"packed.wav", &wav16)]),
    )?;

    // 3. Garbage file and empty-data WAV.
    fs::write(dir.path().join("bad.ogg"), b"not valid audio")?;
    let empty_wav = make_wav(44_100, 1, 16, &[], &[]);
    fs::write(dir.path().join("empty.wav"), &empty_wav)?;

    let vfs = Vfs::mount(dir.path())?;
    let mut audio = SoftwareAudio::new();

    let id8 = SoundId(1);
    audio.create(
        id8,
        &SoundSource {
            category: Category::Voice,
            asset: find_asset(&vfs, b"tone8")?,
        },
    )?;
    assert_eq!(audio.duration_ms(id8), 100);
    audio.set_playback(id8, Playback::Playing);
    // 8-bit amplitude scale matches native `0x4626D0` (|168 - 128| == 40).
    assert_eq!(audio.amplitude(id8), 40);
    let mut out = vec![0.0f32; 8];
    audio.mix_into(&mut out);
    assert!((out[0] - (40.0 / 128.0)).abs() < 1e-5, "{out:?}");
    assert!((out[1] - (40.0 / 128.0)).abs() < 1e-5, "{out:?}");

    let id16 = SoundId(2);
    audio.create(
        id16,
        &SoundSource {
            category: Category::Bgm,
            asset: find_asset(&vfs, b"sound/packed")?,
        },
    )?;
    assert_eq!(audio.duration_ms(id16), 100);
    audio.set_playback(id16, Playback::Playing);
    // Stereo 16-bit amplitude: (16384 + 8192) / 2 = 12288.
    assert_eq!(audio.amplitude(id16), 12_288);

    // Invalid file errors cleanly without poisoning existing tracks.
    let bad = SoundId(3);
    assert!(audio
        .create(
            bad,
            &SoundSource {
                category: Category::Se,
                asset: find_asset(&vfs, b"bad")?,
            },
        )
        .is_err());

    // Empty WAV stops immediately on Play without panicking.
    let empty = SoundId(4);
    audio.create(
        empty,
        &SoundSource {
            category: Category::Se,
            asset: find_asset(&vfs, b"empty")?,
        },
    )?;
    assert_eq!(audio.duration_ms(empty), 0);
    audio.set_playback(empty, Playback::Playing);
    assert!(!audio.is_playing(empty));
    Ok(())
}

#[test]
fn mixer_supports_pause_resume_seek_loop_points_pan_rate_categories_and_silent() -> Result<()> {
    let dir = tempdir()?;

    // 44.1 kHz, 1000 ms (44,100 frames) ramp: left = frame_idx as i16 (clamped), right = -left
    // broken into recognizable zones:
    //   [0..100ms)     = +2000
    //   [100ms..300ms) = +8000  (loop region)
    //   [300ms..500ms) = +16000 (tail past loop end)
    let mut frames = Vec::with_capacity(22_050);
    frames.extend(std::iter::repeat_n([2_000i16, 2_000i16], 4_410));
    frames.extend(std::iter::repeat_n([8_000i16, 8_000i16], 8_820));
    frames.extend(std::iter::repeat_n([16_000i16, 16_000i16], 8_820));
    fs::write(
        dir.path().join("track.wav"),
        make_wav(44_100, 2, 16, &[], &pcm16_bytes(&frames, 2)),
    )?;

    // Second 22.05 kHz mono WAV (200 ms = 4,410 source frames) to test source-rate resampling.
    let mono_22k = vec![[10_000i16, 10_000i16]; 4_410];
    fs::write(
        dir.path().join("half_rate.wav"),
        make_wav(22_050, 1, 16, &[], &pcm16_bytes(&mono_22k, 1)),
    )?;

    let vfs = Vfs::mount(dir.path())?;
    let mut audio = SoftwareAudio::new();

    // 1. Pause & resume preserve exact position and output continuity.
    let bgm = SoundId(1);
    audio.create(
        bgm,
        &SoundSource {
            category: Category::Bgm,
            asset: find_asset(&vfs, b"track")?,
        },
    )?;
    assert_eq!(audio.duration_ms(bgm), 500);
    assert_eq!(audio.remain_ms(bgm), 0); // Stopped -> 0 per native 0x461235.
    assert!(!audio.is_playing(bgm));

    audio.set_playback(bgm, Playback::Playing);
    assert!(audio.is_playing(bgm));
    assert_eq!(audio.remain_ms(bgm), 500);
    assert_eq!(audio.amplitude(bgm), 2_000);

    audio.advance_to(50);
    assert_eq!(audio.position_ms(bgm), 50);
    assert_eq!(audio.remain_ms(bgm), 450);

    audio.set_playback(bgm, Playback::Paused);
    assert!(!audio.is_playing(bgm));
    assert_eq!(audio.position_ms(bgm), 50);
    assert_eq!(audio.remain_ms(bgm), 450); // Paused keeps remain_ms > 0.
                                           // Advancing while paused does not move cursor and mixes silence.
    audio.advance_to(250);
    assert_eq!(audio.position_ms(bgm), 50);
    let mut buf = vec![0.0f32; 64];
    audio.mix_into(&mut buf);
    assert!(buf.iter().all(|&s| s == 0.0));

    audio.set_playback(bgm, Playback::Playing);
    assert!(audio.is_playing(bgm));
    assert_eq!(audio.position_ms(bgm), 50);

    // 2. Sample-accurate loop-point wrap `[100ms, 300ms)` while looping:
    //    Intro `[0..100)` plays once, then wraps `300 -> 100`, never touching `[300..500)` (+16000).
    audio.set_loop(bgm, true);
    audio.set_loop_point(bgm, 100, 300);
    // Advance from 50 ms by 249 ms -> 2205 + floor(249 * 44.1) = 13185 frames (298.98 ms -> trunc 298 ms),
    // leaving 45 frames before loop_end (13230 frames = 300 ms).
    audio.advance_to(250 + 249);
    assert_eq!(audio.position_ms(bgm), 298);
    // Mix 100 stereo frames across the exact 300ms -> 100ms wrap boundary.
    let mut cross = vec![0.0f32; 200];
    audio.mix_into(&mut cross);
    let expected = 8_000.0 / 32_768.0;
    for &sample in &cross {
        assert!(
            (sample - expected).abs() < 1e-5,
            "loop wrap leaked non-loop sample {sample} (expected {expected})"
        );
    }
    // Cursor wrapped cleanly past 100 ms (4410 + 55 = 4465 frames -> 101 ms).
    assert_eq!(audio.position_ms(bgm), 101);
    assert!(audio.time_until_eof_ms(bgm).is_none());

    // Large headless jump of 500 ms across multiple 200 ms loop iterations lands at `101 + (500 % 200) = 201 ms` (within 1 ms of 101+100).
    audio.advance_to(250 + 249 + 500);
    assert!(
        (200..=202).contains(&audio.position_ms(bgm)),
        "pos={}",
        audio.position_ms(bgm)
    );
    assert_eq!(audio.amplitude(bgm), 8_000);

    // Disabling loop lets playback cross 300 ms into the +16000 tail and finish at 500 ms EOF.
    audio.set_loop(bgm, false);
    assert!(audio.time_until_eof_ms(bgm).is_some());
    audio.advance_to(250 + 249 + 500 + 200);
    assert!(audio.is_playing(bgm));
    assert!((400..=402).contains(&audio.position_ms(bgm)));
    // BGM amplitude window is 500 ms: at 401 ms the trailing ring holds ~399 ms of 8,000 and
    // ~101 ms of 16,000, so the 4 native sample points (0, 25%, 75%, end) average
    // `(8000 + 8000 + 8000 + 16000) >> 2 = 10000`.
    assert_eq!(audio.amplitude(bgm), 10_000);
    audio.advance_to(250 + 249 + 500 + 350);
    assert!(!audio.is_playing(bgm));
    assert_eq!(audio.remain_ms(bgm), 0);
    assert_eq!(audio.amplitude(bgm), 0);

    // 3. Seek, pan, category gain, and rate changes.
    audio.set_playback(bgm, Playback::Playing);
    audio.seek_ms(bgm, 350);
    assert_eq!(audio.position_ms(bgm), 350);
    assert_eq!(audio.amplitude(bgm), 16_000);

    // Hard left pan (`-1000`): left audible, right exact 0.0.
    audio.set_pan(bgm, -1000);
    let mut pan_buf = vec![0.0f32; 16];
    audio.mix_into(&mut pan_buf);
    for pair in pan_buf.as_chunks::<2>().0 {
        assert!((pair[0] - (16_000.0 / 32_768.0)).abs() < 1e-5);
        assert_eq!(pair[1], 0.0);
    }

    // Hard right pan (`+1000`): left exact 0.0, right audible.
    audio.set_pan(bgm, 1000);
    audio.mix_into(&mut pan_buf);
    for pair in pan_buf.as_chunks::<2>().0 {
        assert_eq!(pair[0], 0.0);
        assert!((pair[1] - (16_000.0 / 32_768.0)).abs() < 1e-5);
    }

    // Category mute silences BGM output while keeping stream running.
    audio.set_pan(bgm, 0);
    audio.set_category_gain(Category::Bgm, false, 1000);
    audio.mix_into(&mut pan_buf);
    assert!(pan_buf.iter().all(|&s| s == 0.0));
    assert!(audio.is_playing(bgm));
    audio.set_category_gain(Category::Bgm, true, 1000);

    // Frequency 2000 (2x speed): remaining ~150 ms finishes in ~75 ms!
    audio.seek_ms(bgm, 300); // 200 ms remaining
    audio.set_frequency(bgm, 2000);
    assert_eq!(audio.time_until_eof_ms(bgm), Some(100));
    audio.sync_clock_ms(10_000);
    audio.advance_to(10_050);
    assert!(audio.is_playing(bgm));
    assert_eq!(audio.position_ms(bgm), 400);
    audio.advance_to(10_100);
    assert!(!audio.is_playing(bgm));

    // 4. Non-44.1kHz source resampling (22.05 kHz mono, 200 ms) mixes at proper speed & duration.
    let se = SoundId(2);
    audio.create(
        se,
        &SoundSource {
            category: Category::Se,
            asset: find_asset(&vfs, b"half_rate")?,
        },
    )?;
    assert_eq!(audio.duration_ms(se), 200);
    audio.set_playback(se, Playback::Playing);
    audio.sync_clock_ms(0);
    audio.advance_to(100);
    assert!(audio.is_playing(se));
    assert_eq!(audio.position_ms(se), 100);
    let mut se_buf = vec![0.0f32; 8];
    audio.mix_into(&mut se_buf);
    assert!((se_buf[0] - (10_000.0 / 32_768.0)).abs() < 1e-4);
    assert!((se_buf[1] - (10_000.0 / 32_768.0)).abs() < 1e-4);
    audio.advance_to(201);
    assert!(!audio.is_playing(se));

    // 5. SILENT category stays Playing silently until Stop.
    let silent = SoundId(3);
    audio.create(
        silent,
        &SoundSource {
            category: Category::Silent,
            asset: None,
        },
    )?;
    assert_eq!(audio.duration_ms(silent), 0);
    audio.set_playback(silent, Playback::Playing);
    assert!(audio.is_playing(silent));
    assert_eq!(audio.remain_ms(silent), 0);
    assert_eq!(audio.amplitude(silent), 0);
    assert!(audio.time_until_eof_ms(silent).is_none());
    audio.advance_to(5_000);
    assert!(audio.is_playing(silent));
    audio.set_playback(silent, Playback::Stopped);
    assert!(!audio.is_playing(silent));
    Ok(())
}

#[test]
fn headless_advance_has_zero_cumulative_drift_across_1ms_steps_vs_single_jump() -> Result<()> {
    let dir = tempdir()?;
    let frames: Vec<[i16; 2]> = (0..44_100)
        .map(|i| {
            let v = ((i % 256) as i16) * 100;
            [v, v]
        })
        .collect();
    fs::write(
        dir.path().join("one_sec.wav"),
        make_wav(44_100, 2, 16, &[], &pcm16_bytes(&frames, 2)),
    )?;
    let vfs = Vfs::mount(dir.path())?;

    let mut stepped = SoftwareAudio::new();
    let mut jumped = SoftwareAudio::new();
    let id = SoundId(1);
    let src = SoundSource {
        category: Category::Voice,
        asset: find_asset(&vfs, b"one_sec")?,
    };
    stepped.create(id, &src)?;
    jumped.create(id, &src)?;
    stepped.set_playback(id, Playback::Playing);
    jumped.set_playback(id, Playback::Playing);

    for ms in 1..=500 {
        stepped.advance_to(ms);
    }
    jumped.advance_to(500);

    assert_eq!(stepped.position_ms(id), 500);
    assert_eq!(jumped.position_ms(id), 500);
    assert_eq!(stepped.remain_ms(id), 500);
    assert_eq!(jumped.remain_ms(id), 500);
    assert_eq!(stepped.amplitude(id), jumped.amplitude(id));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn sdl_audio_dummy_driver_streams_live_callback_and_reaches_eof_cleanly() -> Result<()> {
    use std::time::{Duration, Instant};

    let _guard = crate::window::SDL_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    struct ResetAudioDriverHint;
    impl Drop for ResetAudioDriverHint {
        fn drop(&mut self) {
            unsafe {
                sdl3::sys::hints::SDL_ResetHint(sdl3::sys::hints::SDL_HINT_AUDIO_DRIVER);
            }
        }
    }
    let _reset = ResetAudioDriverHint;
    unsafe {
        sdl3::sys::hints::SDL_SetHintWithPriority(
            sdl3::sys::hints::SDL_HINT_AUDIO_DRIVER,
            c"dummy".as_ptr(),
            sdl3::sys::hints::SDL_HINT_OVERRIDE,
        );
    }

    let dir = tempdir()?;
    // 120 ms loud WAV so the dummy driver finishes quickly (~0.12 s real time).
    let frames = vec![[12_000i16, -12_000i16]; 5_292];
    fs::write(
        dir.path().join("beep.wav"),
        make_wav(44_100, 2, 16, &[], &pcm16_bytes(&frames, 2)),
    )?;
    let vfs = Vfs::mount(dir.path())?;

    let other_sdl = sdl3::init().map_err(anyhow::Error::msg)?;
    let mut sdl = SdlAudio::open()?;
    assert_eq!(sdl.driver_name(), "dummy");
    // Dropping another SDL context (e.g. a window handle) while SdlAudio is alive must keep
    // SDL initialized via `AudioSubsystem`'s shared refcount.
    drop(other_sdl);

    let id = SoundId(1);
    sdl.create(
        id,
        &SoundSource {
            category: Category::Se,
            asset: find_asset(&vfs, b"beep")?,
        },
    )?;
    assert_eq!(sdl.duration_ms(id), 120);
    sdl.set_playback(id, Playback::Playing);
    assert!(sdl.is_playing(id));
    assert_eq!(sdl.amplitude(id), 12_000);

    // Wait up to 1.5s for SDL3's real-time audio callback thread to play through the 120 ms WAV.
    let deadline = Instant::now() + Duration::from_millis(1500);
    while sdl.is_playing(id) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        !sdl.is_playing(id),
        "SDL3 audio callback did not advance stream to EOF"
    );
    assert_eq!(sdl.remain_ms(id), 0);
    drop(sdl);

    // Dropping the last `Sdl` handle calls `SDL_Quit()`, which clears process hints; re-apply
    // the dummy audio driver hint before verifying immediate reopen (matching `PlayerSession::reset`).
    unsafe {
        sdl3::sys::hints::SDL_SetHintWithPriority(
            sdl3::sys::hints::SDL_HINT_AUDIO_DRIVER,
            c"dummy".as_ptr(),
            sdl3::sys::hints::SDL_HINT_OVERRIDE,
        );
    }
    let mut sdl2 = SdlAudio::open()?;
    assert_eq!(sdl2.driver_name(), "dummy");
    sdl2.create(
        id,
        &SoundSource {
            category: Category::Se,
            asset: find_asset(&vfs, b"beep")?,
        },
    )?;
    sdl2.set_playback(id, Playback::Playing);
    assert!(sdl2.is_playing(id));
    drop(sdl2);
    Ok(())
}

#[test]
fn track_set_playback_at_eof_stops_non_looping_wraps_looping_and_primes_restored_pause(
) -> Result<()> {
    let dir = tempdir()?;
    // 200 ms stereo 44.1 kHz WAV (8,820 frames), two amplitude halves: 4,000 then 12,000.
    let mut frames = Vec::with_capacity(8_820);
    frames.extend(std::iter::repeat_n([4_000i16, 4_000i16], 4_410));
    frames.extend(std::iter::repeat_n([12_000i16, 12_000i16], 4_410));
    fs::write(
        dir.path().join("clip.wav"),
        make_wav(44_100, 2, 16, &[], &pcm16_bytes(&frames, 2)),
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let src = SoundSource {
        category: Category::Voice,
        asset: find_asset(&vfs, b"clip")?,
    };
    let mut audio = SoftwareAudio::new();

    // 1. Non-looping track seeked to >= duration while Stopped must stop at EOF on Play
    //    instead of rewinding to 0 and restarting.
    let id1 = SoundId(1);
    audio.create(id1, &src)?;
    audio.seek_ms(id1, 200);
    audio.set_playback(id1, Playback::Playing);
    assert!(!audio.is_playing(id1));
    assert_eq!(audio.remain_ms(id1), 0);
    assert_eq!(audio.amplitude(id1), 0);

    // Past-EOF seek while Stopped also stops on Play.
    audio.seek_ms(id1, 999);
    audio.set_playback(id1, Playback::Playing);
    assert!(!audio.is_playing(id1));

    // 2. Non-looping track paused at EOF must stop immediately on Resume.
    audio.seek_ms(id1, 200);
    audio.set_playback(id1, Playback::Paused);
    assert_eq!(audio.remain_ms(id1), 0);
    audio.set_playback(id1, Playback::Playing);
    assert!(!audio.is_playing(id1));

    // 3. Looping track seeked to >= duration wraps to custom loop_start on Play and stays Playing.
    let id2 = SoundId(2);
    audio.create(id2, &src)?;
    audio.set_loop(id2, true);
    audio.set_loop_point(id2, 100, 200);
    audio.seek_ms(id2, 250);
    audio.set_playback(id2, Playback::Playing);
    assert!(audio.is_playing(id2));
    assert_eq!(audio.position_ms(id2), 100);
    assert_eq!(audio.amplitude(id2), 12_000);

    // 4. Restoring a Paused track from Stopped at position 0 primes amplitude immediately.
    let id3 = SoundId(3);
    audio.create(id3, &src)?;
    audio.set_playback(id3, Playback::Paused);
    assert!(!audio.is_playing(id3));
    assert_eq!(audio.position_ms(id3), 0);
    assert_eq!(audio.remain_ms(id3), 200);
    assert_eq!(audio.amplitude(id3), 4_000);
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn vorbis_seek_matches_linear_decode_across_short_mid_and_near_eof_offsets() -> Result<()> {
    use super::decode::AudioDecoder;
    use std::path::PathBuf;

    let game_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let vfs = Vfs::mount(&game_dir)?;

    let check_file = |rel_utf8: &str| -> Result<()> {
        let (cp932, _, unmappable) = encoding_rs::SHIFT_JIS.encode(rel_utf8);
        assert!(!unmappable, "unmappable path {rel_utf8}");
        let asset = vfs.resolve(&cp932)?;
        let src = SoundSource {
            category: Category::Bgm,
            asset: Some(asset),
        };

        let mut linear = AudioDecoder::open(&src)?;
        let info = linear.info();
        let total = info.total_frames as usize;
        let mut all = Vec::with_capacity(total);
        let mut chunk = vec![[0i16; 2]; 4096];
        loop {
            let n = linear.read_frames(&mut chunk)?;
            if n == 0 {
                break;
            }
            all.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(
            all.len(),
            total,
            "linear decoded frames ({}) != info.total_frames ({total}) for {rel_utf8}",
            all.len()
        );

        let mut dec = AudioDecoder::open(&src)?;
        let mut offsets = vec![
            0usize,
            1,
            10,
            128,
            441, // 10 ms at 44.1 kHz
            1000,
            4096,
            8191,
            8192,
            8193,
            total / 4,
            total / 2,
            (total * 3) / 4,
            total.saturating_sub(8192),
            total.saturating_sub(4096),
            total.saturating_sub(1024),
            total.saturating_sub(500),
            total.saturating_sub(64),
            total.saturating_sub(10),
            total.saturating_sub(1),
            total,
            // Reverse seeks from EOF back to very short offsets and 0.
            441,
            10,
            0,
        ];
        offsets.retain(|&o| o <= total);

        for target in offsets {
            dec.seek_frame(target as u64)?;
            let expected_len = (total - target).min(2048);
            let mut got = vec![[0i16; 2]; 2048];
            let n = dec.read_frames(&mut got)?;
            assert_eq!(
                n, expected_len,
                "seek_frame({target}) on {rel_utf8} (total={total}) returned {n}, expected {expected_len}"
            );
            let max_diff = got[..n]
                .iter()
                .zip(&all[target..target + n])
                .map(|(a, b)| {
                    (i32::from(a[0]) - i32::from(b[0]))
                        .abs()
                        .max((i32::from(a[1]) - i32::from(b[1])).abs())
                })
                .max()
                .unwrap_or(0);
            assert!(
                max_diff <= 1,
                "seek_frame({target}) on {rel_utf8} (total={total}) differed from linear decode by {max_diff}"
            );
        }
        Ok(())
    };

    // Representative matrix covering stereo BGM, mono voice, single-audio-page SE (EOS padding),
    // multi-page SE with continuation EOS pages, and tiny trailing continuation pages.
    for path in [
        "sound/bgm/ch00.ogg",
        "voice/ch01/00100010ta.ogg",
        "sound/se/se_擬音_杭_突き刺さる.ogg",
        "sound/se/se_日常_pc_マウスクリック03.ogg",
        "sound/se/se_映像_拓巳光と消える.ogg",
        "sound/se/se_擬音_地を蹴る.ogg",
        "sound/se/se_背景_崩壊渋谷_神泉駅ホーム_loop.ogg",
    ] {
        check_file(path)?;
    }

    // Shipped `sound/bgm/ch08.ogg` has a corrupt CRC on Ogg page seq=52 (spanning ~430,940..441,152).
    // Seeking directly inside that missing-page gap must pad silence up to the next valid packet
    // without desyncing subsequent decoded audio.
    let ch08 = SoundSource {
        category: Category::Bgm,
        asset: Some(vfs.resolve(b"sound/bgm/ch08.ogg")?),
    };
    let mut dec = AudioDecoder::open(&ch08)?;
    let ch08_total = dec.info().total_frames;
    dec.seek_frame(441_152)?;
    let mut after_gap = vec![[0i16; 2]; 256];
    assert_eq!(dec.read_frames(&mut after_gap)?, 256);

    dec.seek_frame(441_000)?;
    let mut across_gap = vec![[0i16; 2]; 152 + 256];
    assert_eq!(dec.read_frames(&mut across_gap)?, 152 + 256);
    assert!(
        across_gap[..152].iter().all(|&f| f == [0, 0]),
        "expected silence across corrupt-CRC missing page frames"
    );
    let max_diff = across_gap[152..]
        .iter()
        .zip(&after_gap)
        .map(|(a, b)| {
            (i32::from(a[0]) - i32::from(b[0]))
                .abs()
                .max((i32::from(a[1]) - i32::from(b[1])).abs())
        })
        .max()
        .unwrap_or(0);
    assert!(max_diff <= 1, "post-gap frames desynced by {max_diff}");

    // Near-EOF and EOF seeks on ch08.ogg also succeed cleanly.
    dec.seek_frame(ch08_total - 10)?;
    let mut tail = vec![[0i16; 2]; 64];
    assert_eq!(dec.read_frames(&mut tail)?, 10);
    dec.seek_frame(ch08_total)?;
    assert_eq!(dec.read_frames(&mut tail)?, 0);
    Ok(())
}
