//! Adjust the playout lead in small increments using waveform-similarity
//! overlap-add. A correction adds or removes 5–10 ms. The rest of
//! the decoded PCM stays in order and is drained before advancing RTP.
use crate::media::{SAMPLES, STEREO};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Lead {
    Normal,
    Low,
    Exhausted,
}

pub(super) struct Stretch<const N: usize = SAMPLES> {
    tail: Vec<i16>,
    scratch: Vec<i16>,
    used: usize,
    low: u8,
    exhausted: bool,
}

impl<const N: usize> Default for Stretch<N> {
    fn default() -> Self {
        Self {
            tail: vec![0; N + N / 2],
            scratch: Vec::new(),
            used: 0,
            low: 0,
            exhausted: false,
        }
    }
}

impl<const N: usize> Stretch<N> {
    pub fn buffered(&mut self) -> Option<[i16; N]> {
        if self.used < N {
            return None;
        }
        let frame = self.tail[..N].try_into().unwrap();
        self.tail.copy_within(N..self.used, 0);
        self.used -= N;
        self.low = 0;
        self.exhausted = false;
        Some(frame)
    }

    pub fn flush(&mut self) -> Option<[i16; N]> {
        self.low = 0;
        self.exhausted = false;
        if self.used == 0 {
            return None;
        }
        let mut pcm = [0; N];
        pcm[..self.used].copy_from_slice(&self.tail[..self.used]);
        self.used = 0;
        Some(pcm)
    }

    // Remove the best-matching period. Consume the next packet only
    // when the pending tail cannot supply the remaining output samples.
    pub fn shorten(&mut self, pcm: [i16; N], next: &[i16; N]) -> ([i16; N], bool) {
        self.low = 0;
        self.exhausted = false;
        let (_, lag) = best_match(&pcm, N / 4);
        self.scratch.resize(2 * N, 0);
        let joined = &mut self.scratch;
        joined[..self.used].copy_from_slice(&self.tail[..self.used]);
        let mut end = self.used + N - lag;
        joined[self.used..end].copy_from_slice(&pcm[lag..]);
        blend::<N>(&pcm, &mut joined[self.used..end]);
        let consumed = end < N;
        if consumed {
            joined[end..end + N].copy_from_slice(next);
            end += N;
        }
        self.used = end - N;
        self.tail[..self.used].copy_from_slice(&joined[N..end]);
        (joined[..N].try_into().unwrap(), consumed)
    }

    pub fn render(&mut self, pcm: [i16; N], lead: Lead) -> [i16; N] {
        // Two consecutive ticks without any lookahead need faster
        // correction. Draining the last packet of a short burst alone
        // must not trigger it, even if the previous tick was low.
        let empty = lead == Lead::Exhausted;
        let urgent = empty && self.exhausted;
        self.exhausted = empty;
        self.low = if lead == Lead::Low {
            (self.low + 1) % 3
        } else {
            0
        };
        let extra = if urgent || (lead == Lead::Low && self.low == 0) {
            extension(&pcm)
        } else {
            0
        };
        self.append(pcm, extra)
    }

    pub(super) fn mixed(&mut self, pcm: [i16; N], extend: bool) -> ([i16; N], usize) {
        // Several simultaneous voices can have a shorter common period
        // than any individual voice. Keep the same similarity threshold.
        let extra = if extend { matching_lag(&pcm, N / 8) } else { 0 };
        (self.append(pcm, extra), extra)
    }

    fn append(&mut self, pcm: [i16; N], extra: usize) -> [i16; N] {
        if extra == 0 && self.used == 0 {
            return pcm;
        }

        let mut output = [0; N];
        output[..self.used].copy_from_slice(&self.tail[..self.used]);
        let take = N - self.used;
        if extra == 0 {
            output[self.used..].copy_from_slice(&pcm[..take]);
            self.tail[..self.used].copy_from_slice(&pcm[take..]);
            return output;
        }
        self.scratch.resize(2 * N, 0);
        let extended = &mut self.scratch;
        extended[..extra].copy_from_slice(&pcm[..extra]);
        extended[extra..extra + N].copy_from_slice(&pcm);
        blend::<N>(&pcm[extra..], &mut extended[extra..]);
        output[self.used..].copy_from_slice(&extended[..take]);
        self.used += extra;
        self.tail[..self.used].copy_from_slice(&extended[take..N + extra]);
        output
    }
}

fn blend<const N: usize>(first: &[i16], second: &mut [i16]) {
    let channels = if N == STEREO { 2 } else { 1 };
    let span = (N / 4 / channels - 1) as i32;
    for (i, sample) in second[..(N / 4)].iter_mut().enumerate() {
        let t = (i / channels) as i32;
        *sample = ((i32::from(first[i]) * (span - t) + i32::from(*sample) * t) / span) as i16;
    }
}

fn best_match<const N: usize>(pcm: &[i16; N], minimum: usize) -> (i64, usize) {
    // Compare 5 ms windows. Use a wide accumulator even for full-scale
    // opposite-polarity samples.
    // Always splice a whole L/R pair, even for anti-correlated channels.
    let mut best = (i64::MAX, minimum);
    for lag in (minimum..=N / 2).step_by(if N == STEREO { 2 } else { 1 }) {
        let mut error = 0;
        // A partial squared error is a lower bound. Preserve the exact
        // minimum (and first-lag tie break) without scanning poor matches
        // to the end of a 480-sample stereo window.
        for (a, b) in pcm[..N / 4].chunks(32).zip(pcm[lag..].chunks(32)) {
            error += a
                .iter()
                .zip(b)
                .map(|(&x, &y)| {
                    // 65535² fits in u32. Widen only for the sum so
                    // vector lanes can multiply four differences at once.
                    let delta = (i32::from(x) - i32::from(y)).unsigned_abs();
                    i64::from(delta * delta)
                })
                .sum::<i64>();
            if error >= best.0 {
                break;
            }
        }
        if error < best.0 {
            best = (error, lag);
            if error == 0 {
                break;
            }
        }
    }
    best
}

fn extension<const N: usize>(pcm: &[i16; N]) -> usize {
    matching_lag(pcm, N / 4)
}

fn matching_lag<const N: usize>(pcm: &[i16; N], minimum: usize) -> usize {
    // Don't stretch an unrelated transient.
    let (error, lag) = best_match(pcm, minimum);
    let energy: i64 = pcm[..(N / 4)].iter().map(|&s| i64::from(s).pow(2)).sum();
    if error <= energy / 2 { lag } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_tick_preserves_partial_tail_without_allocating_scratch() {
        fn check<const N: usize>() {
            let mut stretch = Stretch::<N>::default();
            let pcm = std::array::from_fn(|i| i as i16);
            for used in [0, 2, N / 4, N / 2, N - 2, N] {
                stretch.used = used;
                stretch.tail[..used].fill(-5);
                let frame = stretch.append(pcm, 0);
                assert_eq!(frame[..used], vec![-5; used]);
                assert_eq!(frame[used..], pcm[..N - used]);
                assert_eq!(stretch.used, used);
                assert_eq!(stretch.tail[..used], pcm[N - used..]);
                assert_eq!(stretch.scratch.capacity(), 0);
            }
        }
        check::<SAMPLES>();
        check::<STEREO>();
    }

    #[test]
    fn full_scale_error_uses_a_wide_sum_and_the_first_tied_lag() {
        fn check<const N: usize>(first: i16, rest: i16) {
            let mut pcm = [rest; N];
            pcm[..N / 4].fill(first);
            let maximum = 65535_i64.pow(2) * (N / 4) as i64;
            assert_eq!(best_match(&pcm, N / 4), (maximum, N / 4));
        }
        check::<SAMPLES>(i16::MIN, i16::MAX);
        check::<STEREO>(i16::MAX, i16::MIN);
    }

    #[test]
    fn stereo_lag_matches_full_search_for_periodic_noise_and_opposite_polarity() {
        for period in [1, 21, 41, 194, 960] {
            let mut random = 123u32;
            let source: Vec<_> = (0..period)
                .map(|_| {
                    random = random.wrapping_mul(1664525).wrapping_add(1013904223);
                    (random >> 16) as i16
                })
                .collect();
            let frame: [i16; STEREO] = std::array::from_fn(|i| {
                let x = source[(i / 2) % period];
                if i % 2 == 0 { x } else { x.saturating_neg() }
            });
            for start in [STEREO / 4, STEREO / 8] {
                let reference = (start..=STEREO / 2)
                    .step_by(2)
                    .map(|lag| {
                        let energy = (0..STEREO / 4)
                            .map(|i| (i64::from(frame[i]) - i64::from(frame[i + lag])).pow(2))
                            .sum::<i64>();
                        (energy, lag)
                    })
                    .min()
                    .unwrap();
                assert_eq!(best_match(&frame, start), reference);
            }
        }
    }

    #[test]
    fn preserve_period_and_drain_real_tail_once() {
        // A 64-sample period cannot be spliced at the frame boundary.
        let sample =
            |i: usize| (28000. * (std::f64::consts::TAU * (i % 64) as f64 / 64.).sin()) as i16;
        let mut stretch = Stretch::<SAMPLES>::default();
        let mut output = Vec::new();
        for n in 0..9 {
            let pcm = std::array::from_fn(|i| sample(n * SAMPLES + i));
            output.extend(stretch.render(pcm, Lead::Low));
            if let Some(extra) = stretch.buffered() {
                output.extend(extra);
            }
        }
        let len = 9 * SAMPLES + 3 * 64;
        assert_eq!(output.len(), 10 * SAMPLES);
        output.extend(stretch.flush().unwrap());
        assert!(output[..len].iter().copied().eq((0..len).map(sample)));
        assert!(output[len..].iter().all(|s| *s == 0));
        assert!(stretch.flush().is_none());
    }

    #[test]
    fn reject_an_unrelated_full_scale_transient() {
        let mut transient = [i16::MIN; SAMPLES];
        transient[..SAMPLES / 4].fill(i16::MAX);
        assert_eq!(extension(&transient), 0);
    }
}
