//! Keep the WebRTC RTP clock close to the gateway clock even when a
//! remote mixer runs slow. Never consume microphone input for an extra mix.
use super::stretch::Stretch;
use crate::media::{Mix, MixKind, SAMPLES, output};
use std::time::{Duration, Instant};

const PERIOD: Duration = Duration::from_millis(20);
const WINDOW: u32 = 25;

#[derive(Default)]
pub(crate) struct Downlink<const N: usize = SAMPLES> {
    start: Option<Instant>,
    last: Option<Instant>,
    count: u32,
    previous: Duration,
    drift: Duration,
    credit: i64,
    stretch: Stretch<N>,
    pending: Option<(Instant, [i16; N])>,
}

impl<const N: usize> Downlink<N> {
    // The receive future is repeatedly cancelled by incoming UDP and
    // protocol timers. Take a pending frame only after its deadline.
    pub async fn receive(&mut self, source: &mut output::Receiver) -> Option<Mix<[i16; N]>> {
        if let Some((due, _)) = &self.pending {
            tokio::time::sleep_until((*due).into()).await;
            let (due, pcm) = self.pending.take().unwrap();
            if due.elapsed() < PERIOD && !source.is_closed() {
                return Some(Mix {
                    pcm,
                    kind: MixKind::Playback,
                    queued_at: 0,
                });
            }
        }
        let mix = source.recv().await?;
        if mix.kind == MixKind::Capture {
            return Some(Mix {
                pcm: [0; N],
                kind: MixKind::Capture,
                queued_at: 0,
            });
        }
        Some(Mix {
            pcm: self.adjust(Instant::now(), mix.pcm.samples().try_into().ok()?),
            kind: mix.kind,
            queued_at: mix.queued_at,
        })
    }

    fn adjust(&mut self, now: Instant, pcm: [i16; N]) -> [i16; N] {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) > PERIOD * 5)
        {
            // A restarted stream must never inherit buffered speech.
            *self = Self::default();
        }
        self.last = Some(now);
        // Require two consecutive slow windows. Ignore normal jitter
        // and prolonged outages instead of repaying a stall as a burst.
        if let Some(start) = self.start {
            self.count += 1;
            if self.count == WINDOW {
                let average = now.duration_since(start) / WINDOW;
                let lag = average.saturating_sub(PERIOD);
                let slow =
                    (Duration::from_micros(200)..=Duration::from_micros(2500)).contains(&lag);
                let estimate = if slow { lag } else { Duration::ZERO };
                self.drift = if self.previous.is_zero() || estimate.is_zero() {
                    self.credit = 0;
                    Duration::ZERO
                } else {
                    (self.previous + estimate) / 2
                };
                self.previous = estimate;
                self.count = 0;
                self.start = Some(now);
            }
        } else {
            self.start = Some(now);
        }

        // Use the fraction of a 20 ms frame, including both channels. Limit
        // credit to half a frame when no suitable overlap was found.
        self.credit = (self.credit + self.drift.as_micros() as i64).min(10_000);
        let (pcm, added) = self.stretch.mixed(pcm, self.credit >= 5000);
        self.credit -= (added * 20_000 / N) as i64;
        if let Some(frame) = self.stretch.buffered() {
            self.pending = Some((now + PERIOD / 2, frame));
        }
        pcm
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::SAMPLES;

    #[test]
    fn remote_mixer_drift_does_not_starve_browser_playback() {
        for base in [400, 452, 686] {
            let mut output = Downlink::<SAMPLES>::default();
            let start = Instant::now();
            let mut packets = 0;
            // 47 real mixes per local second, each carrying three voices.
            for tick in 0..47 * 20 {
                let now = start + Duration::from_secs_f64(tick as f64 / 47.);
                let input = std::array::from_fn(|n| {
                    let t = (tick * SAMPLES + n) as f64 / 8000.;
                    [base, base + 380, base + 760]
                        .iter()
                        .map(|&f| (5000. * (std::f64::consts::TAU * f as f64 * t).sin()) as i16)
                        .sum()
                });
                let first = output.adjust(now, input);
                let extra = output.pending.take().map(|(due, pcm)| {
                    assert!(due > now && due < now + Duration::from_millis(20));
                    pcm
                });
                for frame in [Some(first), extra].into_iter().flatten() {
                    assert!(frame.iter().any(|s| s.unsigned_abs() > 1000));
                    packets += 1;
                }
            }
            assert!(
                (994..=1001).contains(&packets),
                "{base} Hz: {packets} packets"
            );
        }
    }

    #[test]
    fn healthy_clock_and_isolated_stalls_leave_audio_bit_exact() {
        let mut output = Downlink::<SAMPLES>::default();
        let start = Instant::now();
        for i in 0..300 {
            let ms = 20 * i + (i % 3) * 3 + if i >= 80 { 65 } else { 0 };
            let pcm = [i as i16; SAMPLES];
            assert_eq!(output.adjust(start + Duration::from_millis(ms), pcm), pcm);
            assert!(output.pending.is_none());
        }
    }

    #[test]
    fn a_long_interruption_discards_the_old_tail_and_clock_estimate() {
        let mut output = Downlink::<SAMPLES>::default();
        let start = Instant::now();
        for tick in 0..56 {
            output.adjust(start + Duration::from_millis(21 * tick), [5000; SAMPLES]);
        }
        assert!(!output.drift.is_zero());
        assert_eq!(
            output.adjust(start + Duration::from_secs(2), [0; SAMPLES]),
            [0; SAMPLES]
        );
        assert!(output.drift.is_zero());
    }

    #[tokio::test]
    async fn cancelled_wait_preserves_one_output_only_frame() {
        let (tx, mut rx) = output::channel();
        assert!(tx.push(Mix {
            pcm: crate::media::Pcm::Phone([42; SAMPLES]),
            kind: MixKind::Duplex,
            queued_at: 123,
        }));
        let mut output = Downlink {
            pending: Some((Instant::now() + Duration::from_secs(1), [21; SAMPLES])),
            ..Downlink::<SAMPLES>::default()
        };
        tokio::select! {
            biased;
            _ = output.receive(&mut rx) => panic!("sent before deadline"),
            _ = std::future::ready(()) => {}
        }
        output.pending.as_mut().unwrap().0 = Instant::now();
        let first = output.receive(&mut rx).await.unwrap();
        assert_eq!(first.kind, MixKind::Playback);
        assert_eq!(first.queued_at, 0);
        assert_eq!(first.pcm, [21; SAMPLES]);
        let next = output.receive(&mut rx).await.unwrap();
        assert_eq!(next.kind, MixKind::Duplex);
        assert_eq!(next.queued_at, 123);
        assert_eq!(next.pcm, [42; SAMPLES]);
    }
}
