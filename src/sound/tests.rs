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
    // multi-page SE with continuation EOS pages, single-packet continuation EOS, 48 kHz SE, and
    // installed PCM WAVE.
    for path in [
        "sound/bgm/ch00.ogg",
        "voice/ch01/00100010ta.ogg",
        "voice/ch04/09000040ay.ogg",
        "sound/se/se_擬音_杭_突き刺さる.ogg",
        "sound/se/se_日常_pc_マウスクリック03.ogg",
        "sound/se/se_映像_拓巳光と消える.ogg",
        "sound/se/se_映像_七海消える.ogg",
        "sound/se/se_擬音_地を蹴る.ogg",
        "sound/se/se_背景_崩壊渋谷_神泉駅ホーム_loop.ogg",
        "cg/sys/config/test.wav",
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

    // Linear playback of ch08.ogg across corrupt-CRC page seq=52 must pad the missing gap with
    // silence so total decoded frames match `total_frames` and post-gap frames match `seek_frame`.
    let mut linear_ch08 = AudioDecoder::open(&ch08)?;
    let mut ch08_all = Vec::with_capacity(ch08_total as usize);
    let mut chunk = vec![[0i16; 2]; 8192];
    loop {
        let n = linear_ch08.read_frames(&mut chunk)?;
        if n == 0 {
            break;
        }
        ch08_all.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(ch08_all.len(), ch08_total as usize);
    dec.seek_frame(445_000)?;
    let mut seek_445k = vec![[0i16; 2]; 256];
    assert_eq!(dec.read_frames(&mut seek_445k)?, 256);
    let post_gap_diff = ch08_all[445_000..445_256]
        .iter()
        .zip(&seek_445k)
        .map(|(a, b)| {
            (i32::from(a[0]) - i32::from(b[0]))
                .abs()
                .max((i32::from(a[1]) - i32::from(b[1])).abs())
        })
        .max()
        .unwrap_or(0);
    assert!(
        post_gap_diff <= 1,
        "ch08.ogg linear playback desynced from seek_frame(445000) by {post_gap_diff}"
    );
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn vorbis_handles_multipage_start_delay_trailing_bytes_corrupt_tail_and_chained_streams(
) -> Result<()> {
    use super::decode::AudioDecoder;
    use std::path::PathBuf;

    fn ogg_crc32(page: &[u8]) -> u32 {
        let mut crc = 0u32;
        for (i, &byte) in page.iter().enumerate() {
            let b = if (22..26).contains(&i) { 0 } else { byte };
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                if (crc & 0x8000_0000) != 0 {
                    crc = (crc << 1) ^ 0x04c1_1db7;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    fn shift_ogg_granules(orig: &[u8], delta: i64) -> Vec<u8> {
        let mut out = orig.to_vec();
        let mut pos = 0usize;
        while pos + 27 <= out.len() {
            assert_eq!(&out[pos..pos + 4], b"OggS");
            let nsegs = usize::from(out[pos + 26]);
            let body: usize = out[pos + 27..pos + 27 + nsegs]
                .iter()
                .map(|&b| usize::from(b))
                .sum();
            let end = pos + 27 + nsegs + body;
            let granule = i64::from_le_bytes(out[pos + 6..pos + 14].try_into().unwrap());
            if granule > 0 {
                let new_g = granule + delta;
                assert!(new_g > 0, "granule underflow {granule} + {delta}");
                out[pos + 6..pos + 14].copy_from_slice(&new_g.to_le_bytes());
                let crc = ogg_crc32(&out[pos..end]);
                out[pos + 22..pos + 26].copy_from_slice(&crc.to_le_bytes());
            }
            pos = end;
        }
        out
    }

    fn corrupt_page_seq(orig: &[u8], target_seq: u32) -> Vec<u8> {
        let mut out = orig.to_vec();
        let mut pos = 0usize;
        while pos + 27 <= out.len() {
            let seq = u32::from_le_bytes(out[pos + 18..pos + 22].try_into().unwrap());
            let nsegs = usize::from(out[pos + 26]);
            let body: usize = out[pos + 27..pos + 27 + nsegs]
                .iter()
                .map(|&b| usize::from(b))
                .sum();
            let end = pos + 27 + nsegs + body;
            if seq == target_seq {
                out[pos + 22] ^= 0xff;
                break;
            }
            pos = end;
        }
        out
    }

    let game_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let dir = tempdir()?;
    let mut chunk = vec![[0i16; 2]; 8192];

    // 1. Multi-page Ogg Vorbis with genuine start_delay=700 on both small (linear seek scan)
    //    and large (> 1 MiB, binary bisection) files.
    for (label, rel_path) in [
        ("voice_delay", "voice/ch01/00100010ta.ogg"),
        ("bgm_delay", "sound/bgm/ch00.ogg"),
    ] {
        let orig = fs::read(game_dir.join(rel_path))?;
        let shifted = shift_ogg_granules(&orig, -700);
        let orig_name = format!("{label}_orig.ogg");
        let delay_name = format!("{label}_700.ogg");
        fs::write(dir.path().join(&orig_name), &orig)?;
        fs::write(dir.path().join(&delay_name), &shifted)?;
        let tvfs = Vfs::mount(dir.path())?;

        let mut orig_dec = AudioDecoder::open(&SoundSource {
            category: Category::Bgm,
            asset: Some(tvfs.resolve(orig_name.as_bytes())?),
        })?;
        let mut orig_all = Vec::with_capacity(orig_dec.info().total_frames as usize);
        loop {
            let n = orig_dec.read_frames(&mut chunk)?;
            if n == 0 {
                break;
            }
            orig_all.extend_from_slice(&chunk[..n]);
        }

        let mut del_dec = AudioDecoder::open(&SoundSource {
            category: Category::Bgm,
            asset: Some(tvfs.resolve(delay_name.as_bytes())?),
        })?;
        let del_total = del_dec.info().total_frames as usize;
        assert_eq!(del_total, orig_all.len() - 700, "{label}");
        let mut del_all = Vec::with_capacity(del_total);
        loop {
            let n = del_dec.read_frames(&mut chunk)?;
            if n == 0 {
                break;
            }
            del_all.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(del_all.len(), del_total, "{label}");
        let lin_diff = del_all
            .iter()
            .zip(&orig_all[700..])
            .map(|(a, b)| {
                (i32::from(a[0]) - i32::from(b[0]))
                    .abs()
                    .max((i32::from(a[1]) - i32::from(b[1])).abs())
            })
            .max()
            .unwrap_or(0);
        assert!(lin_diff <= 1, "{label} linear diff={lin_diff}");

        for &t in &[
            0usize,
            10,
            441,
            8192,
            del_total / 4,
            del_total / 2,
            (del_total * 3) / 4,
            del_total - 500,
            del_total - 1,
        ] {
            del_dec.seek_frame(t as u64)?;
            let mut got = vec![[0i16; 2]; 1024];
            let n = del_dec.read_frames(&mut got)?;
            let exp_len = (del_total - t).min(got.len());
            assert_eq!(n, exp_len, "{label} seek({t}) len");
            let diff = got[..n]
                .iter()
                .zip(&orig_all[700 + t..700 + t + n])
                .map(|(a, b)| {
                    (i32::from(a[0]) - i32::from(b[0]))
                        .abs()
                        .max((i32::from(a[1]) - i32::from(b[1])).abs())
                })
                .max()
                .unwrap_or(0);
            assert!(diff <= 1, "{label} seek({t}) diff={diff}");
        }
    }

    // 2. Trailing non-Ogg bytes after EOS must not truncate `total_frames` or break near-EOF seek.
    let voice_orig = fs::read(game_dir.join("voice/ch01/00100010ta.ogg"))?;
    let mut with_tail = voice_orig.clone();
    with_tail.extend_from_slice(b"TAGtrailing_metadata_padding_bytes_1234567890");
    fs::write(dir.path().join("with_tail.ogg"), &with_tail)?;

    // 3. Corrupt-CRC page inside trailing 256 KiB must preserve `total_frames` and keep linear
    //    playback timestamp-aligned with post-gap seeks.
    let corrupted_tail = corrupt_page_seq(&voice_orig, 5);
    fs::write(dir.path().join("corrupt_tail.ogg"), &corrupted_tail)?;

    // 4. Chained physical Ogg stream (two different serials concatenated) stops at stream 1 EOS.
    let mut second = voice_orig.clone();
    let mut pos = 0;
    while pos + 27 <= second.len() {
        let nsegs = usize::from(second[pos + 26]);
        let body: usize = second[pos + 27..pos + 27 + nsegs]
            .iter()
            .map(|&b| usize::from(b))
            .sum();
        let end = pos + 27 + nsegs + body;
        let ser =
            u32::from_le_bytes(second[pos + 14..pos + 18].try_into().unwrap()).wrapping_add(1);
        second[pos + 14..pos + 18].copy_from_slice(&ser.to_le_bytes());
        let crc = ogg_crc32(&second[pos..end]);
        second[pos + 22..pos + 26].copy_from_slice(&crc.to_le_bytes());
        pos = end;
    }
    let mut chained = voice_orig.clone();
    chained.extend_from_slice(&second);
    fs::write(dir.path().join("chained.ogg"), &chained)?;

    let tvfs = Vfs::mount(dir.path())?;
    let expected_total = AudioDecoder::open(&SoundSource {
        category: Category::Voice,
        asset: Some(tvfs.resolve(b"voice_delay_orig.ogg")?),
    })?
    .info()
    .total_frames;

    let mut tail_dec = AudioDecoder::open(&SoundSource {
        category: Category::Voice,
        asset: Some(tvfs.resolve(b"with_tail.ogg")?),
    })?;
    assert_eq!(tail_dec.info().total_frames, expected_total);
    tail_dec.seek_frame(expected_total - 10)?;
    let mut small = vec![[0i16; 2]; 32];
    assert_eq!(tail_dec.read_frames(&mut small)?, 10);

    let mut cor_dec = AudioDecoder::open(&SoundSource {
        category: Category::Voice,
        asset: Some(tvfs.resolve(b"corrupt_tail.ogg")?),
    })?;
    assert_eq!(cor_dec.info().total_frames, expected_total);
    let mut cor_all = Vec::with_capacity(expected_total as usize);
    loop {
        let n = cor_dec.read_frames(&mut chunk)?;
        if n == 0 {
            break;
        }
        cor_all.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(cor_all.len(), expected_total as usize);
    let check_off = (expected_total - 500) as usize;
    cor_dec.seek_frame(check_off as u64)?;
    let mut cor_seek = vec![[0i16; 2]; 256];
    assert_eq!(cor_dec.read_frames(&mut cor_seek)?, 256);
    let cor_diff = cor_all[check_off..check_off + 256]
        .iter()
        .zip(&cor_seek)
        .map(|(a, b)| (i32::from(a[0]) - i32::from(b[0])).abs())
        .max()
        .unwrap_or(0);
    assert!(cor_diff <= 1, "corrupt_tail linear vs seek diff={cor_diff}");
    // Seeking directly inside the silence-padded gap before EOS must also match linear output.
    let gap_off = 75_000usize;
    cor_dec.seek_frame(gap_off as u64)?;
    let mut gap_seek = vec![[0i16; 2]; 512];
    assert_eq!(cor_dec.read_frames(&mut gap_seek)?, 512);
    assert_eq!(&gap_seek[..], &cor_all[gap_off..gap_off + 512]);

    let mut chain_dec = AudioDecoder::open(&SoundSource {
        category: Category::Voice,
        asset: Some(tvfs.resolve(b"chained.ogg")?),
    })?;
    assert_eq!(chain_dec.info().total_frames, expected_total);
    let mut chain_read = 0u64;
    loop {
        let n = chain_dec.read_frames(&mut chunk)?;
        if n == 0 {
            break;
        }
        chain_read += n as u64;
    }
    assert_eq!(chain_read, expected_total);
    Ok(())
}

#[test]
fn mixer_advance_to_is_monotonic_pause_if_playing_rejects_eof_and_loop_seek_wraps() -> Result<()> {
    let dir = tempdir()?;
    // 200 ms stereo 44.1 kHz WAV: [0..100ms) = 4,000, [100..200ms) = 12,000.
    let mut frames = Vec::with_capacity(8_820);
    frames.extend(std::iter::repeat_n([4_000i16, 4_000i16], 4_410));
    frames.extend(std::iter::repeat_n([12_000i16, 12_000i16], 4_410));
    fs::write(
        dir.path().join("tone.wav"),
        make_wav(44_100, 2, 16, &[], &pcm16_bytes(&frames, 2)),
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let src = SoundSource {
        category: Category::Se,
        asset: find_asset(&vfs, b"tone")?,
    };
    let mut audio = SoftwareAudio::new();
    let id = SoundId(1);
    audio.create(id, &src)?;
    audio.set_playback(id, Playback::Playing);

    // 1. Out-of-order `advance_to` must NOT rewind `rendered_output_frames` and double-advance.
    audio.advance_to(100);
    assert_eq!(audio.playback_state(id), (true, 100));
    audio.advance_to(50);
    assert_eq!(audio.playback_state(id), (true, 100));
    audio.advance_to(100);
    assert_eq!(audio.playback_state(id), (true, 100));

    // 2. `pause_if_playing` pauses active tracks, but rejects an already-finished (EOF) track
    //    without resurrecting it as Paused at frame 0.
    assert!(audio.pause_if_playing(id));
    assert_eq!(audio.playback_state(id), (false, 100));
    assert_eq!(audio.remain_ms(id), 100);
    audio.set_playback(id, Playback::Playing);
    audio.advance_to(250);
    assert_eq!(audio.playback_state(id), (false, 0));
    assert!(!audio.pause_if_playing(id));
    assert_eq!(audio.remain_ms(id), 0);
    assert_eq!(audio.amplitude(id), 0);

    // 3. Seeking a Playing looping track to `duration_ms` wraps to `loop_start` with primed amp.
    audio.set_loop(id, true);
    audio.set_loop_point(id, 100, 200);
    audio.set_playback(id, Playback::Playing);
    audio.seek_ms(id, 200);
    assert_eq!(audio.playback_state(id), (true, 100));
    assert_eq!(audio.amplitude(id), 12_000);
    Ok(())
}

#[test]
fn mixer_custom_loop_end_seek_and_48khz_resampling_parity() -> Result<()> {
    let dir = tempdir()?;
    // 200 ms stereo 44.1 kHz WAV: [0..100ms)=4000, [100..150ms)=12000, [150..200ms)=20000.
    let mut frames = Vec::with_capacity(8_820);
    frames.extend(std::iter::repeat_n([4_000i16, 4_000i16], 4_410));
    frames.extend(std::iter::repeat_n([12_000i16, 12_000i16], 2_205));
    frames.extend(std::iter::repeat_n([20_000i16, 20_000i16], 2_205));
    fs::write(
        dir.path().join("tone44.wav"),
        make_wav(44_100, 2, 16, &[], &pcm16_bytes(&frames, 2)),
    )?;

    // 250 ms stereo 48 kHz WAV (matching shipped 48 kHz SE files): [0..125ms)=5000, [125..250ms)=15000.
    let mut frames48 = Vec::with_capacity(12_000);
    frames48.extend(std::iter::repeat_n([5_000i16, 5_000i16], 6_000));
    frames48.extend(std::iter::repeat_n([15_000i16, 15_000i16], 6_000));
    fs::write(
        dir.path().join("tone48.wav"),
        make_wav(48_000, 2, 16, &[], &pcm16_bytes(&frames48, 2)),
    )?;

    let vfs = Vfs::mount(dir.path())?;
    let src44 = SoundSource {
        category: Category::Bgm,
        asset: find_asset(&vfs, b"tone44")?,
    };
    let mut audio = SoftwareAudio::new();
    let id = SoundId(1);
    audio.create(id, &src44)?;
    audio.set_loop(id, true);
    audio.set_loop_point(id, 100, 150);
    audio.set_playback(id, Playback::Playing);

    // Seeking a Playing looping track to 170 ms (between custom loop_end=150 and duration=200)
    // must immediately wrap to loop_start=100 (matching set_playback/mix_into/advance_headless).
    audio.seek_ms(id, 170);
    assert_eq!(audio.playback_state(id), (true, 100));
    assert_eq!(audio.amplitude(id), 12_000);

    // 48 kHz resampling parity: compare real-time `mix_into`, small-step `advance_to`, and
    // single-jump fast-forward `advance_to` on looping and non-looping tracks.
    let src48 = SoundSource {
        category: Category::Se,
        asset: find_asset(&vfs, b"tone48")?,
    };
    let mut realtime = SoftwareAudio::new();
    let mut stepped = SoftwareAudio::new();
    let mut jumped = SoftwareAudio::new();
    for m in [&mut realtime, &mut stepped, &mut jumped] {
        m.create(id, &src48)?;
        m.set_loop(id, true);
        m.set_loop_point(id, 100, 200);
        m.set_playback(id, Playback::Playing);
    }

    // Advance 350 ms (= 15,435 output frames at 44.1 kHz): 0..200ms then wraps to 100ms + 150ms = 150ms.
    let mut scratch = vec![0.0f32; 441 * 2];
    for _ in 0..35 {
        realtime.mix_into(&mut scratch);
    }
    for step in 1..=35 {
        stepped.advance_to(step * 10);
    }
    jumped.advance_to(350);

    let (rt_play, rt_pos) = realtime.playback_state(id);
    let (st_play, st_pos) = stepped.playback_state(id);
    let (jp_play, jp_pos) = jumped.playback_state(id);
    assert!(rt_play && st_play && jp_play);
    assert!(
        rt_pos.abs_diff(150) <= 1 && st_pos.abs_diff(150) <= 1 && jp_pos.abs_diff(150) <= 1,
        "48 kHz loop wrap mismatch: rt={rt_pos}, stepped={st_pos}, jumped={jp_pos}"
    );
    assert!(realtime.amplitude(id) > 0 && stepped.amplitude(id) > 0 && jumped.amplitude(id) > 0);

    // Non-looping 48 kHz EOF parity across all three paths (250 ms = 11,025 output frames).
    for m in [&mut realtime, &mut stepped, &mut jumped] {
        m.set_loop(id, false);
        m.set_playback(id, Playback::Stopped);
        m.set_playback(id, Playback::Playing);
    }
    for _ in 0..26 {
        realtime.mix_into(&mut scratch);
    }
    stepped.sync_clock_ms(0);
    for step in 1..=26 {
        stepped.advance_to(step * 10);
    }
    jumped.sync_clock_ms(0);
    jumped.advance_to(260);
    assert!(!realtime.is_playing(id) && !stepped.is_playing(id) && !jumped.is_playing(id));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn sdl_audio_dummy_driver_concurrent_controls_and_pause_near_eof_are_race_free() -> Result<()> {
    use std::time::{Duration, Instant};

    let _sdl_guard = crate::window::SDL_LOCK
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
    // 35 ms loud WAV so repeated cycles cross EOF under live callback mixing.
    let frames = vec![[10_000i16, -10_000i16]; 1_544];
    fs::write(
        dir.path().join("short.wav"),
        make_wav(44_100, 2, 16, &[], &pcm16_bytes(&frames, 2)),
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let src = SoundSource {
        category: Category::Se,
        asset: find_asset(&vfs, b"short")?,
    };

    let mut sdl = SdlAudio::open()?;
    assert_eq!(sdl.driver_name(), "dummy");
    let id = SoundId(1);
    sdl.create(id, &src)?;

    for round in 0..12u64 {
        sdl.set_playback(id, Playback::Stopped);
        sdl.set_volume(id, 800 + (round as i32 % 3) * 100);
        sdl.set_pan(id, ((round as i32 % 5) - 2) * 200);
        sdl.set_frequency(id, 1000 + (round as i32 % 3) * 100);
        sdl.set_playback(id, Playback::Playing);

        // Hammer state queries, seeks, and atomic pause_if_playing near EOF while callback runs.
        std::thread::sleep(Duration::from_millis((round % 4) * 12));
        let (playing_before, pos_before) = sdl.playback_state(id);
        if playing_before {
            assert!(pos_before <= 35);
        }
        let paused = sdl.pause_if_playing(id);
        let (playing_after, pos_after) = sdl.playback_state(id);
        assert!(!playing_after);
        if !paused {
            // Once EOF wins the race, pause_if_playing must NOT resurrect Paused with remain > 0.
            assert_eq!(sdl.remain_ms(id), 0);
            assert_eq!(sdl.amplitude(id), 0);
            assert_eq!(pos_after, 0);
        } else {
            // If paused while active, resuming must play cleanly to EOF.
            sdl.set_playback(id, Playback::Playing);
            let deadline = Instant::now() + Duration::from_millis(800);
            while sdl.is_playing(id) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!sdl.is_playing(id), "round {round} did not reach EOF");
        }
    }
    sdl.remove(id);
    drop(sdl);
    Ok(())
}

#[test]
#[ignore = "requires the analyzed game installation"]
fn vorbis_handles_large_chained_same_serial_and_corrupt_continuation_eos() -> Result<()> {
    use super::decode::AudioDecoder;
    use std::path::PathBuf;

    fn ogg_crc32(page: &[u8]) -> u32 {
        let mut crc = 0u32;
        for (i, &byte) in page.iter().enumerate() {
            let b = if (22..26).contains(&i) { 0 } else { byte };
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                if (crc & 0x8000_0000) != 0 {
                    crc = (crc << 1) ^ 0x04c1_1db7;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    fn shift_ogg_granules(orig: &[u8], delta: i64) -> Vec<u8> {
        let mut out = orig.to_vec();
        let mut pos = 0usize;
        while pos + 27 <= out.len() {
            assert_eq!(&out[pos..pos + 4], b"OggS");
            let nsegs = usize::from(out[pos + 26]);
            let body: usize = out[pos + 27..pos + 27 + nsegs]
                .iter()
                .map(|&b| usize::from(b))
                .sum();
            let end = pos + 27 + nsegs + body;
            let granule = i64::from_le_bytes(out[pos + 6..pos + 14].try_into().unwrap());
            if granule > 0 {
                let new_g = granule + delta;
                assert!(new_g > 0);
                out[pos + 6..pos + 14].copy_from_slice(&new_g.to_le_bytes());
                let crc = ogg_crc32(&out[pos..end]);
                out[pos + 22..pos + 26].copy_from_slice(&crc.to_le_bytes());
            }
            pos = end;
        }
        out
    }

    fn corrupt_page_seq(orig: &[u8], target_seq: u32) -> Vec<u8> {
        let mut out = orig.to_vec();
        let mut pos = 0usize;
        while pos + 27 <= out.len() {
            let seq = u32::from_le_bytes(out[pos + 18..pos + 22].try_into().unwrap());
            let nsegs = usize::from(out[pos + 26]);
            let body: usize = out[pos + 27..pos + 27 + nsegs]
                .iter()
                .map(|&b| usize::from(b))
                .sum();
            let end = pos + 27 + nsegs + body;
            if seq == target_seq {
                out[pos + 22] ^= 0xff;
                break;
            }
            pos = end;
        }
        out
    }

    fn page_seqs(orig: &[u8]) -> Vec<u32> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 27 <= orig.len() {
            let seq = u32::from_le_bytes(orig[pos + 18..pos + 22].try_into().unwrap());
            let nsegs = usize::from(orig[pos + 26]);
            let body: usize = orig[pos + 27..pos + 27 + nsegs]
                .iter()
                .map(|&b| usize::from(b))
                .sum();
            out.push(seq);
            pos += 27 + nsegs + body;
        }
        out
    }

    let game_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let dir = tempdir()?;
    let mut chunk = vec![[0i16; 2]; 8192];

    let voice_orig = fs::read(game_dir.join("voice/ch01/00100010ta.ogg"))?;
    let ch00_orig = fs::read(game_dir.join("sound/bgm/ch00.ogg"))?;
    let cont_eos_orig = fs::read(game_dir.join("sound/se/se_映像_拓巳光と消える.ogg"))?;
    let one_pkt_cont_orig = fs::read(game_dir.join("voice/ch04/09000040ay.ogg"))?;

    // 1. Same-serial chained Ogg (`cat voice.ogg voice.ogg`) stops cleanly at stream 1 EOS.
    let mut same_serial = voice_orig.clone();
    same_serial.extend_from_slice(&voice_orig);
    fs::write(dir.path().join("voice_orig.ogg"), &voice_orig)?;
    fs::write(dir.path().join("same_serial.ogg"), &same_serial)?;

    // 2. > 256 KiB chained Ogg where stream 1 has a continuation EOS page (`htype & 5 == 5`):
    //    bisection must recover stream 1's exact penultimate/EOS granulepos so near-EOF seeks
    //    stay sample-accurate (fixing symphonia continuation-EOS timestamp skew).
    let mut cont_big_chain = cont_eos_orig.clone();
    cont_big_chain.extend_from_slice(&ch00_orig);
    fs::write(dir.path().join("cont_orig.ogg"), &cont_eos_orig)?;
    fs::write(dir.path().join("cont_big_chain.ogg"), &cont_big_chain)?;

    // 3. > 256 KiB chained Ogg reusing stream 1's serial: ResetRequired must still terminate
    //    linear decode at stream 1's EOS without feeding stream 2 packets into stream 1's decoder.
    let voice_serial = u32::from_le_bytes(voice_orig[14..18].try_into().unwrap());
    let mut ch00_same_ser = ch00_orig.clone();
    {
        let mut pos = 0usize;
        while pos + 27 <= ch00_same_ser.len() {
            let nsegs = usize::from(ch00_same_ser[pos + 26]);
            let body: usize = ch00_same_ser[pos + 27..pos + 27 + nsegs]
                .iter()
                .map(|&b| usize::from(b))
                .sum();
            let end = pos + 27 + nsegs + body;
            ch00_same_ser[pos + 14..pos + 18].copy_from_slice(&voice_serial.to_le_bytes());
            let crc = ogg_crc32(&ch00_same_ser[pos..end]);
            ch00_same_ser[pos + 22..pos + 26].copy_from_slice(&crc.to_le_bytes());
            pos = end;
        }
    }
    let mut big_same_serial = voice_orig.clone();
    big_same_serial.extend_from_slice(&ch00_same_ser);
    fs::write(dir.path().join("big_same_serial.ogg"), &big_same_serial)?;

    // 4. Corrupt penultimate page followed by continuation EOS (`htype & 5 == 5`) + start_delay=700.
    let ce_seqs = page_seqs(&cont_eos_orig);
    let cont_corrupt_delay = corrupt_page_seq(
        &shift_ogg_granules(&cont_eos_orig, -700),
        ce_seqs[ce_seqs.len() - 2],
    );
    fs::write(
        dir.path().join("cont_corrupt_delay.ogg"),
        &cont_corrupt_delay,
    )?;

    // 5. Corrupt penultimate page followed by single-packet continuation EOS (`09000040ay.ogg`).
    let one_seqs = page_seqs(&one_pkt_cont_orig);
    let one_pkt_corrupt = corrupt_page_seq(&one_pkt_cont_orig, one_seqs[one_seqs.len() - 2]);
    fs::write(dir.path().join("one_pkt_corrupt.ogg"), &one_pkt_corrupt)?;

    let tvfs = Vfs::mount(dir.path())?;
    let voice_total = AudioDecoder::open(&SoundSource {
        category: Category::Voice,
        asset: Some(tvfs.resolve(b"voice_orig.ogg")?),
    })?
    .info()
    .total_frames;

    // Verify 1: same-serial chained stream.
    let mut dec = AudioDecoder::open(&SoundSource {
        category: Category::Voice,
        asset: Some(tvfs.resolve(b"same_serial.ogg")?),
    })?;
    assert_eq!(dec.info().total_frames, voice_total);
    let mut read_total = 0u64;
    loop {
        let n = dec.read_frames(&mut chunk)?;
        if n == 0 {
            break;
        }
        read_total += n as u64;
    }
    assert_eq!(read_total, voice_total);

    // Verify 2: > 256 KiB chained stream with continuation-EOS stream 1.
    let mut orig_c = AudioDecoder::open(&SoundSource {
        category: Category::Se,
        asset: Some(tvfs.resolve(b"cont_orig.ogg")?),
    })?;
    let mut orig_c_all = Vec::new();
    loop {
        let n = orig_c.read_frames(&mut chunk)?;
        if n == 0 {
            break;
        }
        orig_c_all.extend_from_slice(&chunk[..n]);
    }
    let mut chain_c = AudioDecoder::open(&SoundSource {
        category: Category::Se,
        asset: Some(tvfs.resolve(b"cont_big_chain.ogg")?),
    })?;
    assert_eq!(chain_c.info().total_frames as usize, orig_c_all.len());
    let t = orig_c_all.len() - 500;
    chain_c.seek_frame(t as u64)?;
    let mut got = vec![[0i16; 2]; 512];
    let n = chain_c.read_frames(&mut got)?;
    assert_eq!(n, 500);
    let max_diff = got[..n]
        .iter()
        .zip(&orig_c_all[t..t + n])
        .map(|(a, b)| {
            (i32::from(a[0]) - i32::from(b[0]))
                .abs()
                .max((i32::from(a[1]) - i32::from(b[1])).abs())
        })
        .max()
        .unwrap_or(0);
    assert!(
        max_diff <= 1,
        "chained >256KiB continuation-EOS seek desynced by {max_diff}"
    );

    // Verify 3: > 256 KiB same-serial chain stops at ResetRequired instead of decoding stream 2.
    let mut dec = AudioDecoder::open(&SoundSource {
        category: Category::Voice,
        asset: Some(tvfs.resolve(b"big_same_serial.ogg")?),
    })?;
    let mut big_same_read = 0u64;
    loop {
        let n = dec.read_frames(&mut chunk)?;
        if n == 0 {
            break;
        }
        big_same_read += n as u64;
    }
    assert!(
        big_same_read <= voice_total + 4_096,
        "same-serial chained stream leaked into stream 2 ({big_same_read} frames)"
    );

    // Verify 4: corrupt penultimate + continuation EOS + start_delay=700.
    let mut dec = AudioDecoder::open(&SoundSource {
        category: Category::Se,
        asset: Some(tvfs.resolve(b"cont_corrupt_delay.ogg")?),
    })?;
    let tot = dec.info().total_frames as usize;
    let mut lin = Vec::with_capacity(tot);
    loop {
        let n = dec.read_frames(&mut chunk)?;
        if n == 0 {
            break;
        }
        lin.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(lin.len(), tot);
    for &seek_pos in &[0usize, 1000, tot / 2, tot - 500, tot - 10] {
        dec.seek_frame(seek_pos as u64)?;
        let mut sbuf = vec![[0i16; 2]; 256];
        let sn = dec.read_frames(&mut sbuf)?;
        assert_eq!(sn, (tot - seek_pos).min(256));
        let diff = sbuf[..sn]
            .iter()
            .zip(&lin[seek_pos..seek_pos + sn])
            .map(|(a, b)| (i32::from(a[0]) - i32::from(b[0])).abs())
            .max()
            .unwrap_or(0);
        assert!(diff <= 1, "cont_corrupt_delay seek({seek_pos}) diff={diff}");
    }

    // Verify 5: corrupt penultimate + single-packet continuation EOS pads tail cleanly to total_frames.
    let mut dec = AudioDecoder::open(&SoundSource {
        category: Category::Voice,
        asset: Some(tvfs.resolve(b"one_pkt_corrupt.ogg")?),
    })?;
    let tot5 = dec.info().total_frames as usize;
    let mut lin5 = Vec::with_capacity(tot5);
    loop {
        let n = dec.read_frames(&mut chunk)?;
        if n == 0 {
            break;
        }
        lin5.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(lin5.len(), tot5);
    dec.seek_frame((tot5 - 500) as u64)?;
    let mut tail5 = vec![[0i16; 2]; 600];
    let n5 = dec.read_frames(&mut tail5)?;
    assert_eq!(n5, 500);
    assert_eq!(&tail5[..500], &lin5[tot5 - 500..]);
    Ok(())
}
