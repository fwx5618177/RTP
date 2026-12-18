//! Per-call capture processing. The remote reference is the mix-minus
//! actually delivered to this endpoint, never the room's microphone sum.
mod echo;
mod noise;
#[cfg(test)]
mod tests;

use std::io;

#[derive(Clone, Copy, Default)]
pub struct Options {
    aec: bool,
    ns: bool,
    agc: bool,
}

impl Options {
    pub fn parse(list: &str) -> io::Result<Self> {
        let mut options = Self::default();
        if !list.trim().is_empty() {
            for item in list.split(',') {
                match item.trim() {
                    "aec" => options.aec = true,
                    "ns" => options.ns = true,
                    "agc" => options.agc = true,
                    _ => return Err(io::Error::other("RTP_AUDIO_FILTERS accepts aec,ns,agc")),
                }
            }
        }
        Ok(options)
    }
}

pub struct Voice {
    options: Options,
    echo: Option<echo::Echo>,
    noise: Option<noise::Denoiser>,
    gain: f32,
    floor: f32,
    envelope: f32,
    hang: u8,
}

// Separate reductions avoid a loop-carried per-channel dependency. Compare
// each sign with the preceding sample of the same channel, starting at zero.
fn measurements(mic: &[i16], channels: usize) -> (f32, usize) {
    let mut sum = [0i64; 2];
    if channels == 2 {
        for pair in mic.chunks_exact(2) {
            sum[0] += i64::from(pair[0]);
            sum[1] += i64::from(pair[1]);
        }
    } else {
        sum[0] = mic.iter().map(|&x| i64::from(x)).sum();
    }
    let power: i64 = mic.iter().map(|&x| i64::from(x).pow(2)).sum();
    let crossings = mic[..channels].iter().filter(|&&x| x < 0).count()
        + mic[channels..]
            .iter()
            .zip(mic)
            .map(|(&a, &b)| usize::from((a ^ b) < 0))
            .sum::<usize>();
    let len = mic.len() as f32;
    let dc = (sum[0].pow(2) + sum[1].pow(2)) as f32 * channels as f32 / len;
    (((power as f32 - dc).max(0.) / len).sqrt(), crossings)
}

impl Voice {
    pub fn new(options: Options) -> Self {
        Self {
            options,
            echo: None,
            noise: None,
            gain: 1.,
            floor: 80.,
            envelope: 0.,
            hang: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Self::new(self.options);
    }

    // Return the short-term active speech level in PCM units. VAD is
    // observational: a negative decision never gates the microphone.
    pub fn process(&mut self, mic: &mut [i16], playback: &[i16]) -> u32 {
        let channels = if mic.len() == super::STEREO { 2 } else { 1 };
        if self.options.aec {
            self.echo
                .get_or_insert_with(|| echo::Echo::new(mic.len() / channels, channels))
                .cancel(mic, playback, channels);
        }
        let (rms, crossings) = measurements(mic, channels);
        let voiced = rms > (self.floor * 2.8).max(240.) && crossings * 5 < mic.len() * 2;
        if voiced {
            self.envelope = self.envelope.max(rms);
            self.hang = 6;
        } else {
            self.floor += 0.08 * (rms.min(1200.) - self.floor);
            self.hang = self.hang.saturating_sub(1);
        }
        if self.options.ns {
            self.noise
                .get_or_insert_with(|| noise::Denoiser::new(mic.len() / channels, channels))
                .filter(mic, channels, voiced);
        }
        if self.options.agc {
            let peak = mic
                .iter()
                .map(|x| x.unsigned_abs())
                .max()
                .unwrap_or_default();
            let target = if voiced {
                (4600. / rms).clamp(0.25, 6.)
            } else {
                1.
            };
            let speed = if target < self.gain { 0.65 } else { 0.08 };
            self.gain =
                (self.gain + (target - self.gain) * speed).min(30000. / f32::from(peak.max(1)));
            for x in mic {
                *x = (f32::from(*x) * self.gain).round() as i16;
            }
        }
        let level = if self.hang > 0 {
            self.envelope.round() as u32
        } else {
            0
        };
        self.envelope *= 0.88;
        level
    }
}
