//! A bounded PCM playout queue, clocked by the mixer in 20 ms steps.
mod downlink;
pub(crate) use downlink::Downlink;
mod stretch;
use crate::media::SAMPLES;
use stretch::Lead;

#[derive(Default)]
pub(crate) struct Playout<const N: usize = SAMPLES> {
    next: Option<u16>,
    slots: [Option<[i16; N]>; 8],
    prefill: u8,
    depth: u8,
    stable: u8,
    empty: u8,
    starved: u8,
    last: Option<[i16; N]>,
    stretch: stretch::Stretch<N>,
}
impl<const N: usize> Playout<N> {
    pub(crate) fn insert(&mut self, seq: u16, pcm: [i16; N], jitter_ms: f64) -> bool {
        let offset = self.next.map(|next| seq.wrapping_sub(next) as i16);
        if offset.is_some_and(|n| n < 0) {
            return false;
        }
        // At a full ring a slightly faster sender must not cause a
        // discontinuity. Remove only the oldest queued frame.
        if offset == Some(8) && self.slots.iter().all(Option::is_some) {
            self.slots[usize::from(seq & 7)] = None;
            self.next = Some(seq.wrapping_sub(7));
        } else if offset.is_none_or(|n| n >= 8) {
            *self = Self {
                next: Some(seq),
                ..Self::default()
            };
        }
        if self.starved != 0 {
            // Silence already played counts toward any actual sequence gap.
            // A delayed next packet still has its original position.
            let n = self.next.unwrap();
            self.next = Some(n.wrapping_add(seq.wrapping_sub(n).min(self.starved.into())));
            self.starved = 0;
        }
        let slot = &mut self.slots[usize::from(seq & 7)];
        if slot.is_some() {
            return false;
        }
        *slot = Some(pcm);
        // Share the interarrival estimate with telemetry. Keep at least two
        // frames of headroom for packets arriving together at peak depth.
        let target = 2 + ((jitter_ms / 8.) as u8).min(3);
        if target < self.depth {
            self.stable = self.stable.saturating_add(1);
        } else {
            self.stable = 0;
            // A startup delay is acceptable only before the first audio.
            // During speech build extra depth from contiguous PCM instead.
            if self.last.is_none() {
                self.prefill += target - self.depth;
            }
            self.depth = target;
        }
        true
    }

    pub(crate) fn tick(&mut self) -> Option<[i16; N]> {
        let mut n = self.next?;
        if let Some(frame) = self.stretch.buffered() {
            return Some(frame);
        }
        if self.prefill > 0 {
            self.prefill -= 1;
            return None;
        }
        // Leave space for bursts even with a persistently faster input.
        // Only compress real, contiguous packets, never across a gap.
        let high = usize::from(self.depth + 2).clamp(5, 7);
        if (0..high)
            .rev()
            .all(|i| self.slots[(usize::from(n) + i) & 7].is_some())
        {
            let first = self.slots[usize::from(n & 7)].take().unwrap();
            n = n.wrapping_add(1);
            let next = &mut self.slots[usize::from(n & 7)];
            let (pcm, consumed) = self.stretch.shorten(first, next.as_ref().unwrap());
            self.last = if consumed {
                n = n.wrapping_add(1);
                next.take()
            } else {
                Some(first)
            };
            self.next = Some(n);
            self.empty = 0;
            self.stable = 0;
            return Some(pcm);
        }
        // After two seconds of lower jitter, skip just one quiet frame.
        // Never shorten a talkspurt by discarding active speech.
        if self.stable >= 100
            && self.slots[usize::from(n & 7)]
                .as_ref()
                .is_some_and(|f| f.iter().all(|s| s.unsigned_abs() < 128))
            && self.slots[usize::from(n.wrapping_add(1) & 7)].is_some()
        {
            self.slots[usize::from(n & 7)] = None;
            n = n.wrapping_add(1);
            self.depth -= 1;
            self.stable = 0;
        }
        self.next = Some(n.wrapping_add(1));
        if let Some(frame) = self.slots[usize::from(n & 7)].take() {
            let queued = |i| self.slots[usize::from(n.wrapping_add(i) & 7)].is_some();
            // After a stall a slower sender may never queue a second
            // packet. Never stretch across a known gap.
            let low = self.empty == 0
                && self.last.is_some()
                && !queued(self.depth.into())
                && (1..=7).take_while(|&i| queued(i)).count()
                    == self.slots.iter().flatten().count();
            self.empty = 0;
            self.last = Some(frame);
            let lead = if !low {
                Lead::Normal
            } else if queued(1) {
                Lead::Low
            } else {
                Lead::Exhausted
            };
            return Some(self.stretch.render(frame, lead));
        }
        self.empty += 1;
        // Only bridge confirmed gaps. A caller that stops sending must
        // immediately go quiet, even if the last frame was loud.
        if self.slots.iter().all(Option::is_none) {
            // A faster output clock must not run ahead of the sender.
            self.next = Some(n);
            self.starved += 1;
        } else if self.empty <= 2
            && let Some(frame) = self.last
        {
            return Some(
                self.stretch
                    .render(frame.map(|s| s / (1 << self.empty)), Lead::Normal),
            );
        }
        self.last = None;
        let tail = self.stretch.flush();
        if self.empty >= 8 {
            *self = Self::default();
        }
        tail
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{Frame, SAMPLES};

    #[test]
    fn fade_two_missing_packets_across_wrap_only_with_future_speech() {
        let mut q = Playout::<SAMPLES>::default();
        assert!(q.insert(65534, [-2048; SAMPLES], 0.0));
        assert!(q.insert(2, [500; SAMPLES], 0.0));
        assert!(!q.insert(2, [900; SAMPLES], 50.0));
        assert_eq!(q.tick(), None);
        assert_eq!(q.tick(), None);
        assert_eq!(q.tick(), Some([-2048; SAMPLES]));
        assert_eq!(q.tick(), Some([-1024; SAMPLES]));
        assert!(!q.insert(65535, [99; SAMPLES], 0.0));
        assert_eq!(q.tick(), Some([-512; SAMPLES]));
        assert_eq!(q.tick(), None);
        assert_eq!(q.tick(), Some([500; SAMPLES]));
        assert_eq!(q.tick(), None);
        assert!(q.insert(80, [123; SAMPLES], 0.0));
        assert_eq!(q.tick(), None);
    }

    #[test]
    fn a_slow_sender_does_not_get_locked_out_after_starvation() {
        let mut q = Playout::<SAMPLES>::default();
        q.insert(1, [1; SAMPLES], 0.);
        for _ in 0..3 {
            q.tick();
        }
        assert!(q.tick().is_none());
        assert!(q.insert(2, [2; SAMPLES], 0.));
        assert_eq!(q.tick(), Some([2; SAMPLES]));
        assert!(q.tick().is_none());
        assert!(q.insert(4, [4; SAMPLES], 0.));
        assert_eq!(q.tick(), Some([4; SAMPLES]));
        assert!(!q.insert(3, [3; SAMPLES], 0.));
    }

    #[test]
    fn slow_capture_stays_audible_without_replaying_a_stopped_source() {
        let mut queue = Playout::<SAMPLES>::default();
        let mut packet = 0usize;
        let mut silent = 0;
        for tick in 0..1200 {
            // 48 frames/s against a 50 Hz mixer, including sequence rollover.
            if tick % 25 != 24 {
                let frame = std::array::from_fn(|n| {
                    (6000.
                        * (std::f64::consts::TAU * 440. * (packet * SAMPLES + n) as f64 / 8000.)
                            .sin()) as i16
                });
                assert!(queue.insert(65500u16.wrapping_add(packet as u16), frame, 0.));
                packet += 1;
            }
            let out = queue.tick();
            if tick < 2 {
                assert!(out.is_none());
            } else if out.is_none_or(|f| f.iter().all(|s| s.unsigned_abs() < 1000)) {
                silent += 1;
            }
        }
        assert_eq!(silent, 0);
        // Drain bounded real audio. No unbounded PLC on a silent link.
        for _ in 0..5 {
            queue.tick();
        }
        for _ in 0..20 {
            assert!(queue.tick().is_none());
        }
    }

    #[test]
    fn capture_recovers_its_playout_lead_after_a_short_stall() {
        // Exactly eight 400 Hz cycles per frame. Measure the energy
        // of the quantized input rather than the ideal sine wave.
        let tone: Frame = std::array::from_fn(|n| {
            (6000. * (std::f64::consts::TAU * (n % 20) as f64 / 20.).sin()) as i16
        });
        let energy = |pcm: Frame| pcm.iter().map(|&x| i64::from(x).pow(2)).sum::<i64>();
        let reference = energy(tone);
        for rate in 45..=49 {
            let mut queue = Playout::<SAMPLES>::default();
            let mut seq = 65500_u16;
            let mut resumed = false;
            for tick in 0..1200 {
                // A 40 ms capture stall consumes the initial two-frame lead.
                // The source resumes with contiguous sequence numbers, but
                // never sends two packets within one mixer interval.
                if tick * rate / 50 != (tick + 1) * rate / 50 && !(60..62).contains(&tick) {
                    assert!(queue.insert(seq, tone, 0.));
                    seq = seq.wrapping_add(1);
                    resumed |= tick >= 62;
                }
                let out = queue.tick();
                if resumed {
                    let frame = out.expect("playout stalled after capture resumed");
                    assert!(2 * energy(frame) >= reference, "rate {rate}, tick {tick}");
                    if tick >= 80 {
                        assert_eq!(energy(frame), reference, "rate {rate}, tick {tick}");
                    }
                }
            }
            for _ in 0..5 {
                queue.tick();
            }
            assert!((0..10).all(|_| queue.tick().is_none()));
        }
    }

    #[test]
    fn jitter_step_during_speech_does_not_insert_silence() {
        let mut queue = Playout::<SAMPLES>::default();
        for n in 0..80 {
            assert!(queue.insert(n, [600; SAMPLES], if n >= 25 { 32. } else { 0. }));
            assert_eq!(queue.tick(), (n >= 2).then_some([600; SAMPLES]), "tick {n}");
        }
    }

    #[test]
    fn a_fast_sender_does_not_cancel_opposite_phase_audio() {
        // A 125 Hz tone inverts every 20 ms. Blending whole adjacent
        // packets would cancel the middle of every correction.
        let tone =
            |i: usize| (12000. * (std::f64::consts::TAU * (i % 64) as f64 / 64.).sin()) as i16;
        let mut queue = Playout::<SAMPLES>::default();
        let mut packet = 0usize;
        for tick in 0..500 {
            for _ in 0..(1 + usize::from(tick % 16 == 15)) {
                let frame = std::array::from_fn(|i| tone(packet * SAMPLES + i));
                assert!(queue.insert(packet as u16, frame, 0.));
                packet += 1;
            }
            if let Some(pcm) = queue.tick() {
                let offset = (tick - 2) * SAMPLES;
                assert!(
                    pcm.into_iter().eq((offset..offset + SAMPLES).map(tone)),
                    "tick {tick}"
                );
            } else {
                assert!(tick < 2);
            }
        }
    }

    #[test]
    fn modest_positive_clock_skew_does_not_flush_the_whole_ring() {
        let mut q = Playout::<SAMPLES>::default();
        let mut seq = 65000u16;
        for i in 0..1500 {
            for _ in 0..(1 + usize::from(i % 50 == 49)) {
                assert!(q.insert(seq, [700; SAMPLES], 0.));
                seq = seq.wrapping_add(1);
            }
            assert_eq!(q.tick().is_some(), i >= 2, "clock skew at tick {i}");
        }
    }

    #[test]
    fn adapt_to_jitter_and_release_delay_gradually_during_quiet() {
        let mut q = Playout::<SAMPLES>::default();
        for n in 0..6 {
            assert!(q.insert(n, [500; SAMPLES], 40.0));
            assert_eq!(q.tick().is_some(), n == 5);
        }
        for n in 6..126 {
            assert!(q.insert(n, [500; SAMPLES], 0.0));
            assert_eq!(q.tick(), Some([500; SAMPLES]));
        }
        assert_eq!(q.next, Some(121));
        for n in 126..440 {
            assert!(q.insert(n, [0; SAMPLES], 0.0));
            assert!(q.tick().is_some());
        }
        assert_eq!(q.next, Some(438));
    }
}
