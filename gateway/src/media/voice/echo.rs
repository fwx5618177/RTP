//! Sparse acoustic echo cancellation with separate playback references. Each
//! microphone tracks its own signed reflections in the previous 20–500 ms.
//! Storage is allocated on first use. Search at most one 20 ms slice per tick.
const PATHS: usize = 6;
const HISTORY: usize = 25;

// Keep one extra frame after each circular lane. Mirroring its first
// frame makes a fractional-delay reference contiguous across wraparound.
struct History {
    samples: Vec<f32>,
    cursor: usize,
    length: usize,
    channels: usize,
}

impl History {
    fn new(n: usize, channels: usize) -> Self {
        Self {
            samples: vec![0.; (HISTORY + 1) * n * channels],
            cursor: 0,
            length: HISTORY * n,
            channels,
        }
    }

    fn reference(&self, offset: usize) -> &[f32] {
        let n = self.length / HISTORY;
        let (base, start) = if offset >= self.length {
            (self.length + n, offset - self.length)
        } else {
            (0, offset)
        };
        let index = start + self.cursor;
        let index = if index >= self.length {
            index - self.length
        } else {
            index
        };
        &self.samples[base + index..][..n]
    }

    fn push(&mut self, playback: &[i16]) {
        let n = self.length / HISTORY;
        for (c, lane) in self.samples.chunks_exact_mut(self.length + n).enumerate() {
            for (out, pair) in lane[self.cursor..][..n]
                .iter_mut()
                .zip(playback.chunks_exact(self.channels))
            {
                *out = f32::from(pair[c]);
            }
            if self.cursor == 0 {
                lane.copy_within(..n, self.length);
            }
        }
        self.cursor = (self.cursor + n) % self.length;
    }
}

#[derive(Clone, Copy)]
struct Tap {
    offset: usize,
    gain: f32,
    misses: u8,
}

#[derive(Default)]
struct Model {
    taps: Vec<Tap>,
    pending: Option<Tap>,
    search: usize,
    misses: u8,
}

pub(super) struct Echo {
    history: History,
    residual: Vec<f32>,
    models: [Model; 2],
}

fn power(signal: &[f32]) -> f32 {
    signal.iter().map(|s| s * s).sum()
}

// Estimate the coefficient and the fraction of residual power explained
// by this delay. Reject quiet references and implausible loop gains.
fn fit(reference: &[f32], signal: &[f32], step: usize) -> (f32, f32) {
    let (mut cross, mut far, mut near) = (0., 0., 0.);
    for i in (0..signal.len()).step_by(step) {
        let (x, y) = (reference[i], signal[i]);
        cross += x * y;
        far += x * x;
        near += y * y;
    }
    let gain = cross / (far + 1.);
    if far < 10000. * (signal.len() / step) as f32 || gain.abs() > 1.2 {
        return (0., 0.);
    }
    (cross * gain / (near + 1.), gain)
}

fn subtract(residual: &mut [f32], reference: &[f32], gain: f32) {
    for (sample, x) in residual.iter_mut().zip(reference) {
        *sample -= gain * x;
    }
}

impl Model {
    fn candidate(&mut self, history: &History, residual: &[f32]) -> Option<Tap> {
        let n = residual.len();
        // Independently confirm the same signed delay on the next frame.
        if let Some(tap) = self.pending.take() {
            let (score, gain) = fit(history.reference(tap.offset), residual, 1);
            if score >= 0.24 && (gain - tap.gain).abs() <= 0.4 * tap.gain.abs() {
                return Some(Tap {
                    offset: tap.offset,
                    gain,
                    misses: 0,
                });
            }
        }

        // Search recent playback first. Include both 20 and 500 ms exactly.
        let first = (HISTORY - 2 - self.search) * n;
        let last = first + n - 1 + usize::from(self.search == 0);
        self.search = (self.search + 1) % (HISTORY - 1);
        let mut best = (0., first);
        // A tap names a channel as well as a delay. A mono downmix would
        // discard the reference entirely for opposite-polarity speakers.
        for channel in 0..history.channels {
            let lane = channel * history.length;
            for offset in lane + first..=lane + last {
                let (score, _) = fit(history.reference(offset), residual, n / 40);
                if score > best.0 {
                    best = (score, offset);
                }
            }
        }
        let offset = best.1;
        let (score, gain) = fit(history.reference(offset), residual, 1);
        if score >= 0.24 && !self.taps.iter().any(|tap| tap.offset == offset) {
            self.pending = Some(Tap {
                offset,
                gain,
                misses: 0,
            });
        }
        None
    }

    fn filter(&mut self, history: &History, residual: &mut [f32]) -> bool {
        let input = power(residual);
        if input < 100. * residual.len() as f32 {
            self.pending = None;
            return false;
        }
        for tap in &self.taps {
            subtract(residual, history.reference(tap.offset), tap.gain);
        }
        let remaining = power(residual);
        // Do not inject a stale prediction into unrelated near-end audio.
        // A persistent mismatch restarts acquisition after a route change.
        if !self.taps.is_empty() && remaining > 0.92 * input {
            self.pending = None;
            self.misses += 1;
            if self.misses == 3 {
                self.taps.clear();
                self.misses = 0;
            }
            return false;
        }
        self.misses = 0;
        // A single reflection can move while the others still dominate
        // the microphone. Retire it only after consecutive frames in
        // which its predicted contribution reappears inverted in the error.
        self.taps.retain_mut(|tap| {
            let reference = history.reference(tap.offset);
            if remaining > 0.03 * input {
                let (score, delta) = fit(reference, residual, 1);
                let updated = tap.gain + delta;
                if score > 0.18 && updated.abs() < 0.4 * tap.gain.abs() {
                    tap.misses += 1;
                    if tap.misses == 3 {
                        subtract(residual, reference, -tap.gain);
                        return false;
                    }
                    return true;
                }
                // A volume step can leave substantial residual power even
                // though the same delay still explains almost all of it.
                if score > 0.97 && updated.abs() <= 1.2 {
                    tap.gain = updated;
                    subtract(residual, reference, delta);
                }
            }
            tap.misses = 0;
            true
        });
        let mut acquired = false;
        if self.taps.len() < PATHS && remaining > 100. * residual.len() as f32 {
            if let Some(tap) = self.candidate(history, residual) {
                subtract(residual, history.reference(tap.offset), tap.gain);
                self.taps.push(tap);
                acquired = true;
            }
        } else {
            self.pending = None;
        }
        // Fit the paths jointly on acquisition. Freeze gains during double
        // talk and track small changes only on echo-dominated frames.
        if acquired || remaining < 0.03 * input {
            for _ in 0..if acquired { 4 } else { 1 } {
                for tap in &mut self.taps {
                    let reference = history.reference(tap.offset);
                    let (_, delta) = fit(reference, residual, 1);
                    if (tap.gain + delta).abs() <= 1.2 {
                        tap.gain += delta;
                        subtract(residual, reference, delta);
                    }
                }
            }
        }
        !self.taps.is_empty()
    }
}

impl Echo {
    pub fn new(n: usize, channels: usize) -> Self {
        Self {
            history: History::new(n, channels),
            residual: vec![0.; n],
            models: std::array::from_fn(|_| Model {
                taps: Vec::with_capacity(PATHS),
                ..Model::default()
            }),
        }
    }

    pub fn cancel(&mut self, mic: &mut [i16], playback: &[i16], channels: usize) {
        for (c, model) in self.models[..channels].iter_mut().enumerate() {
            for (s, pair) in self.residual.iter_mut().zip(mic.chunks_exact(channels)) {
                *s = f32::from(pair[c]);
            }
            if model.filter(&self.history, &mut self.residual) {
                for (pair, s) in mic.chunks_exact_mut(channels).zip(&self.residual) {
                    pair[c] = s.round() as i16;
                }
            }
        }
        self.history.push(playback);
    }
}
