use super::*;
use std::f32::consts::TAU;
fn rms(pcm: &[i16]) -> f32 {
    (pcm.iter().map(|&x| (x as f32).powi(2)).sum::<f32>() / pcm.len() as f32).sqrt()
}
fn tone(hz: f32, amplitude: f32) -> Vec<i16> {
    (0..160)
        .map(|i| (amplitude * (TAU * hz * i as f32 / 8000.).sin()) as i16)
        .collect()
}
#[test]
fn speech_measurements_preserve_channel_dc_and_crossings() {
    let mut seed = 57;
    for (channels, len) in [(1, crate::media::SAMPLES), (2, crate::media::STEREO)] {
        for mut samples in [
            vec![i16::MIN; len],
            vec![i16::MAX; len],
            vec![0; len],
            (0..len).map(|i| [i16::MIN, i16::MAX][i % 2]).collect(),
            (0..len).map(|_| noise(&mut seed, 32000)).collect(),
        ] {
            for _ in 0..4 {
                let mut previous = [0i16; 2];
                let mut sum = [0i64; 2];
                let mut power = 0i64;
                let mut crossings = 0usize;
                for (i, &x) in samples.iter().enumerate() {
                    let c = i % channels;
                    sum[c] += i64::from(x);
                    power += i64::from(x).pow(2);
                    crossings += usize::from((previous[c] ^ x) < 0);
                    previous[c] = x;
                }
                let dc = (sum[0].pow(2) + sum[1].pow(2)) as f32 * channels as f32 / len as f32;
                let rms = ((power as f32 - dc).max(0.) / len as f32).sqrt();
                assert_eq!(measurements(&samples, channels), (rms, crossings));
                samples.rotate_left(1);
            }
        }
    }
}

#[test]
fn detects_speech_rejects_dc_and_expires() {
    let mut voice = Voice::new(Options::default());
    let mut quiet = [0; 160];
    assert_eq!(voice.process(&mut [1000; 160], &quiet), 0);
    let mut talk = tone(350., 3100.);
    let original = talk.clone();
    assert!(voice.process(&mut talk, &quiet) > 1500);
    assert_eq!(talk, original);
    for _ in 0..10 {
        voice.process(&mut quiet, &[0; 160]);
    }
    assert_eq!(voice.process(&mut quiet, &[0; 160]), 0);
}
#[test]
fn agc_boosts_quiet_and_limits_peaks_without_unlinking_channels() {
    let mut voice = Voice::new(Options::parse("agc").unwrap());
    let mut stereo = vec![];
    for _ in 0..45 {
        stereo = (0..960)
            .flat_map(|i| {
                let s = (800. * (i as f32 * TAU / 120.).sin()) as i16;
                [s, -s]
            })
            .collect();
        voice.process(&mut stereo, &[0; 1920]);
    }
    assert!(rms(&stereo) > 1700.);
    assert!(stereo.chunks_exact(2).all(|p| p[0] == -p[1]));
    let mut loud = [32000; 1920];
    voice.process(&mut loud, &[0; 1920]);
    assert!(loud.iter().all(|&x| x > 0 && x < 32000));
}
fn noise(seed: &mut u32, scale: i16) -> i16 {
    *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
    (((*seed >> 16) as i16 as i32 * i32::from(scale)) >> 15) as i16
}
#[test]
fn subtracts_delayed_echo_and_preserves_double_talk() {
    let mut voice = Voice::new(Options::parse("aec").unwrap());
    let mut seed = 37;
    let far: Vec<_> = (0..160 * 48).map(|_| noise(&mut seed, 14500)).collect();
    let near = tone(600., 1700.);
    for frame in 0..48 {
        let mut mic = [0; 160];
        for (i, s) in mic.iter_mut().enumerate() {
            if frame > 4 {
                *s = far[frame * 160 + i - 573] / 2;
            }
            if frame >= 36 {
                *s += near[i];
            }
        }
        voice.process(&mut mic, &far[frame * 160..][..160]);
        if (24..36).contains(&frame) {
            assert!(rms(&mic) < 200., "echo remains {}", rms(&mic));
        }
        if frame >= 36 {
            let error: Vec<_> = mic.iter().zip(&near).map(|(a, b)| a - b).collect();
            assert!(rms(&error) < 450., "double talk error {}", rms(&error));
        }
    }
}
#[test]
fn suppresses_stationary_noise_without_gating_speech() {
    let mut voice = Voice::new(Options::parse("ns").unwrap());
    let mut seed = 91;
    let tone = tone(550., 4000.);
    let mut residual = 0.;
    for frame in 0..130 {
        let mut mic: Vec<_> = tone
            .iter()
            .map(|t| noise(&mut seed, 750) + if frame >= 100 { *t } else { 0 })
            .collect();
        let level = voice.process(&mut mic, &[0; 160]);
        if (70..100).contains(&frame) {
            residual += rms(&mic);
            assert_eq!(level, 0);
        }
        if frame > 101 {
            assert!(rms(&mic) > 2100.);
            assert!(level > 0);
        }
    }
    assert!(residual / 30. < 240., "residual {}", residual / 30.);
}
#[test]
fn refuses_unknown_filters() {
    assert!(Options::parse("ns,magic").is_err());
}

#[test]
fn suppresses_three_reflections_reacquires_and_protects_near_speech() {
    for (n, channels) in [(160usize, 1), (960, 2)] {
        let mut voice = Voice::new(Options::parse("aec").unwrap());
        let mut seed = 79;
        let far: Vec<_> = (0..n * 214).map(|_| noise(&mut seed, 13500)).collect();
        for frame in 0..214 {
            let mut mic = Vec::new();
            let mut near = Vec::new();
            let mut playback = Vec::new();
            for i in frame * n..(frame + 1) * n {
                let sample = |delay: usize| {
                    f32::from(
                        *i.checked_sub(delay * (n / 160))
                            .and_then(|j| far.get(j))
                            .unwrap_or(&0),
                    )
                };
                let reflected = if frame < 80 {
                    0.46 * sample(249) - 0.33 * sample(740) + 0.22 * sample(1376)
                } else if frame < 124 {
                    0.46 * sample(249) - 0.33 * sample(740) + 0.22 * sample(1943)
                } else if frame < 199 {
                    0.5 * sample(1721) + 0.32 * sample(453) - 0.24 * sample(2122)
                } else {
                    0.
                };
                for c in 0..channels {
                    let speech = if (62..80).contains(&frame) || frame >= 192 {
                        noise(&mut seed, 3500)
                    } else {
                        0
                    };
                    near.push(speech);
                    playback.push(far[i]);
                    mic.push(speech + (reflected * [1., 0.65][c]).round() as i16);
                }
            }
            voice.process(&mut mic, &playback);
            if (55..80).contains(&frame) || (119..124).contains(&frame) || frame >= 184 {
                let error: Vec<_> = mic.iter().zip(&near).map(|(a, b)| a - b).collect();
                assert!(
                    rms(&error) < 220.,
                    "{n} frame {frame} RMS error {}",
                    rms(&error)
                );
                if frame >= 199 {
                    assert_eq!(mic, near);
                }
            }
        }
    }
}

#[test]
fn echo_tracks_gain_change_without_a_new_delay() {
    let mut echo = echo::Echo::new(160, 1);
    let mut seed = 82;
    let mut far = [0; 160];
    for frame in 0..56 {
        let mut mic = far.map(|s| if frame < 30 { s / 2 } else { s / 3 });
        far = std::array::from_fn(|_| noise(&mut seed, 14000));
        echo.cancel(&mut mic, &far, 1);
        if frame > 36 {
            assert!(rms(&mic) < 30., "gain step left {} RMS", rms(&mic));
        }
    }
}

#[test]
fn echo_uses_both_playback_channels_even_when_the_downmix_is_silent() {
    const N: usize = 960;
    for inverted in [true, false] {
        let mut echo = echo::Echo::new(N, 2);
        let mut seed = 113;
        let far: Vec<_> = (0..N * 84)
            .map(|_| {
                let left = noise(&mut seed, 12000);
                [
                    left,
                    if inverted {
                        -left
                    } else {
                        noise(&mut seed, 12000)
                    },
                ]
            })
            .collect();
        for frame in 0..84 {
            let mut mic = Vec::with_capacity(N * 2);
            let mut playback = Vec::with_capacity(N * 2);
            let mut error = Vec::with_capacity(N * 2);
            for i in frame * N..(frame + 1) * N {
                playback.extend(far[i]);
                let delayed =
                    |delay, channel: usize| i.checked_sub(delay).map_or(0, |j| far[j][channel]);
                for (c, reflection) in [
                    delayed(1953, 0) / 2 - delayed(5381, 1) / 3 + delayed(9840, 0) / 5,
                    delayed(4021, 1) / 2 + delayed(11247, 0) / 3,
                ]
                .into_iter()
                .enumerate()
                {
                    let local = if frame >= 69 {
                        noise(&mut seed, 2700) / (1 + c as i16)
                    } else {
                        0
                    };
                    error.push(local);
                    mic.push(reflection + local);
                }
            }
            echo.cancel(&mut mic, &playback, 2);
            if frame >= 61 {
                for (d, s) in error.iter_mut().zip(mic) {
                    *d -= s;
                }
                assert!(
                    rms(&error) < 130.,
                    "inverted={inverted} frame {frame}: {}",
                    rms(&error)
                );
            }
        }
    }
}

#[test]
fn six_signed_reflections_to_half_a_second_do_not_cancel_local_speech() {
    for (n, channels) in [(160usize, 1), (960, 2)] {
        let mut echo = echo::Echo::new(n, channels);
        let mut seed = 192;
        let far: Vec<i16> = (0..n * 235 * channels)
            .map(|_| noise(&mut seed, 11000))
            .collect();
        for frame in 0..235 {
            let mut mic = Vec::new();
            let mut local = Vec::new();
            for i in frame * n..(frame + 1) * n {
                for c in 0..channels {
                    let mut reflected = 0.;
                    for (j, (delay, gain)) in [
                        (160, 0.5),
                        (511, -0.35),
                        (1084, 0.25),
                        (2037, -0.18),
                        (3161, 0.14),
                        (4000, -0.1),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        if let Some(k) = i.checked_sub(delay * (n / 160)) {
                            reflected += gain * f32::from(far[k * channels + (c + j) % channels]);
                        }
                    }
                    let speech = if frame >= 210 {
                        noise(&mut seed, 2900)
                    } else {
                        0
                    };
                    local.push(speech);
                    mic.push(speech + reflected.round() as i16);
                }
            }
            let width = n * channels;
            echo.cancel(&mut mic, &far[frame * width..][..width], channels);
            if frame >= 180 {
                let error: Vec<_> = mic.iter().zip(local).map(|(a, b)| a - b).collect();
                assert!(
                    rms(&error) < 130.,
                    "n={n} frame={frame} residual={}",
                    rms(&error)
                );
            }
        }
    }
}
