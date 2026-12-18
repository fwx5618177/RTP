//! Optional diagnostics for correlating mixer, gateway and receiver gaps.
//! Intervals are monotonic. Only peak timestamps use the wall-clock origin.
use super::{AtomicU64, Instant, Ordering::Relaxed, SystemTime, UNIX_EPOCH, json};
use std::sync::{
    Mutex,
    atomic::{
        AtomicBool,
        Ordering::{Acquire, Release},
    },
};

#[derive(Clone, Copy)]
pub(crate) enum Route {
    Mirror,
    Staged,
    Reconnect,
}

#[derive(Default, Clone, Copy)]
struct RecoveryPeak {
    samples: u64,
    gap: u64,
    until_failure: u64,
    assignment: u64,
    first_mix: u64,
    end: u64,
}

#[derive(Default, Clone, Copy)]
struct PromotionPeak {
    samples: u64,
    rooms: usize,
    elapsed: u64,
    end: u64,
    phases: [u64; 5],
}

// Instantiated only for peers that switch routes while timing is enabled.
// A second failure before receiving PCM extends the original interruption.
#[derive(Default)]
pub(crate) struct Recovery {
    armed: AtomicBool,
    pending: Mutex<Option<(Route, u64, u64)>>,
}

impl Recovery {
    pub(crate) fn assigned(&self, route: Route, failed: u64, assigned: u64) {
        let mut pending = self.pending.lock().unwrap();
        let start = pending.map_or(failed, |(_, first, _)| first);
        *pending = Some((route, start, assigned));
        self.armed.store(true, Release);
    }

    fn received(&self, timing: &Timing, previous: u64, now: u64) {
        if !self.armed.load(Acquire) {
            return;
        }
        let mut pending = self.pending.lock().unwrap();
        let Some((route, failed, assigned)) = *pending else {
            return;
        };
        if now < assigned {
            return;
        }
        *pending = None;
        self.armed.store(false, Release);
        if previous == 0 || previous > failed || failed > assigned {
            return;
        }
        let mut peak = timing.recovery[route as usize].lock().unwrap();
        peak.samples += 1;
        if now - previous > peak.gap {
            peak.gap = now - previous;
            peak.until_failure = failed - previous;
            peak.assignment = assigned - failed;
            peak.first_mix = now - assigned;
            peak.end = now;
        }
    }
}

// Only the transmit peak carries a breakdown, always for one matching
// frame on one peer. Never subtract global peaks from different calls.
type FramePath = [u64; 6];

#[derive(Default)]
struct Peak {
    max: AtomicU64,
    sample: Mutex<(u64, u64, Option<FramePath>)>,
}

impl Peak {
    fn record(&self, start: u64, end: u64) {
        self.record_frame(start, end, None);
    }

    fn record_frame(&self, start: u64, end: u64, path: Option<FramePath>) {
        let elapsed = end.saturating_sub(start);
        if start == 0 || elapsed <= self.max.load(Relaxed) {
            return;
        }
        // A different stream may have set a larger peak while we waited.
        let mut sample = self.sample.lock().unwrap();
        if elapsed > sample.0 {
            *sample = (elapsed, end, path);
            self.max.store(elapsed, Relaxed);
        }
    }
}

pub(crate) struct Timing {
    start: Instant,
    epoch: u64,
    wake: Peak,
    rtc_wake: Peak,
    mixer: Peak,
    playback: Peak,
    mix_to_playback: Peak,
    encode: Peak,
    transmit: Peak,
    write: Peak,
    recovery: [Mutex<RecoveryPeak>; 3],
    promotion: Mutex<PromotionPeak>,
}

#[derive(Default)]
pub(crate) struct Peer {
    playback: u64,
    transmit: u64,
    packet: Option<Packet>,
}

#[derive(Clone, Copy)]
struct Packet {
    timestamp: u32,
    queued: u64,
    playback: u64,
    encoding: u64,
    encoded: u64,
    submitted: u64,
}

pub(crate) fn active() -> Option<&'static Timing> {
    super::MONITOR.get()?.timing.as_ref()
}

impl Timing {
    pub(super) fn new() -> Self {
        Self {
            start: Instant::now(),
            epoch: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            mixer: Peak::default(),
            wake: Peak::default(),
            rtc_wake: Peak::default(),
            playback: Peak::default(),
            mix_to_playback: Peak::default(),
            encode: Peak::default(),
            transmit: Peak::default(),
            write: Peak::default(),
            recovery: Default::default(),
            promotion: Default::default(),
        }
    }

    pub(crate) fn now(&self) -> u64 {
        1 + self.start.elapsed().as_micros() as u64
    }

    pub(crate) fn epoch_ms(&self) -> u64 {
        self.epoch + self.now() / 1000
    }

    // Independent of the socket clocks. Measure excess wake latency on
    // the gateway runtime without scheduling a burst of catch-up ticks.
    pub(crate) async fn watch_runtime(&self, rtc: bool) {
        let peak = if rtc { &self.rtc_wake } else { &self.wake };
        let period = std::time::Duration::from_millis(20);
        loop {
            let due = self.now() + period.as_micros() as u64;
            tokio::time::sleep(period).await;
            peak.record(due, self.now());
        }
    }

    pub(crate) fn mix(&self, last: &AtomicU64, recovery: Option<&Recovery>) -> u64 {
        let now = self.now();
        let previous = last.fetch_max(now, Relaxed);
        self.mixer.record(previous, now);
        if let Some(recovery) = recovery {
            recovery.received(self, previous, now);
        }
        now
    }

    pub(crate) fn playing(&self, peer: &mut Peer, queued: u64) {
        let now = self.now();
        self.mix_to_playback.record(queued, now);
        self.playback.record(peer.playback, now);
        peer.playback = now;
    }

    pub(crate) fn submitted(
        &self,
        peer: &mut Peer,
        timestamp: u32,
        queued: u64,
        encoding: u64,
        encoded: u64,
    ) {
        let submitted = self.now();
        self.encode.record(encoding, encoded);
        // A synthetic drift correction has no corresponding mixer tick.
        peer.packet = (queued != 0).then_some(Packet {
            timestamp,
            queued,
            playback: peer.playback,
            encoding,
            encoded,
            submitted,
        });
    }

    pub(crate) fn sent(&self, peer: &mut Peer, timestamp: u32, before: u64) {
        self.sent_at(peer, timestamp, before, self.now());
    }

    fn sent_at(&self, peer: &mut Peer, timestamp: u32, before: u64, now: u64) {
        let path = peer.packet.take_if(|p| p.timestamp == timestamp).map(|p| {
            [
                p.playback - p.queued,
                p.encoding - p.playback,
                p.encoded - p.encoding,
                p.submitted - p.encoded,
                before - p.submitted,
                now - before,
            ]
        });
        self.transmit.record_frame(peer.transmit, now, path);
        self.write.record(before, now);
        peer.transmit = now;
    }

    // Every phase belongs to one committed batch. Lock time includes
    // connection checkout and BEGIN, but excludes the promotion queue.
    pub(crate) fn promotion(&self, rooms: usize, stamps: [u64; 6]) {
        if rooms == 0 {
            return;
        }
        let mut peak = self.promotion.lock().unwrap();
        peak.samples += 1;
        let elapsed = stamps[5] - stamps[0];
        if elapsed > peak.elapsed {
            peak.rooms = rooms;
            peak.elapsed = elapsed;
            peak.end = stamps[5];
            peak.phases = std::array::from_fn(|i| stamps[i + 1] - stamps[i]);
        }
    }

    pub(super) fn report(&self) {
        let batch = *self.promotion.lock().unwrap();
        if batch.samples > 0 {
            let [lock, count, reserve, update, commit] = batch.phases;
            let row = json!({"gatewayPromotion":"commit", "pid":std::process::id(),
                "samples":batch.samples, "rooms":batch.rooms, "maxUs":batch.elapsed,
                "endMs":self.epoch + batch.end / 1000, "lockUs":lock, "countUs":count,
                "reserveUs":reserve, "updateUs":update, "commitUs":commit});
            eprintln!("{row}");
        }
        for (route, name) in [
            (Route::Mirror, "mirror"),
            (Route::Staged, "staged"),
            (Route::Reconnect, "reconnect"),
        ] {
            let peak = *self.recovery[route as usize].lock().unwrap();
            if peak.samples != 0 {
                let row = json!({"gatewayRecovery": name, "pid":std::process::id(),
                    "samples":peak.samples, "maxUs":peak.gap, "endMs":self.epoch + peak.end / 1000,
                    "untilFailureUs":peak.until_failure, "assignmentUs":peak.assignment,
                    "firstMixUs":peak.first_mix});
                eprintln!("{row}");
            }
        }
        for (stage, peak) in [
            ("runtimeLate", &self.wake),
            ("rtcRuntimeLate", &self.rtc_wake),
            ("mix", &self.mixer),
            ("playback", &self.playback),
            ("mixToPlayback", &self.mix_to_playback),
            ("encode", &self.encode),
            ("transmit", &self.transmit),
            ("sendCall", &self.write),
        ] {
            let (us, end, path) = *peak.sample.lock().unwrap();
            if us != 0 {
                let mut row = json!({"gatewayStage":stage, "pid":std::process::id(),
                    "maxUs":us, "endMs":self.epoch + end / 1000});
                if let Some([queue, prepare, encode, write, dispatch, send]) = path {
                    row["frameMixToPlaybackUs"] = queue.into();
                    row["framePrepareUs"] = prepare.into();
                    row["frameEncodeUs"] = encode.into();
                    row["frameWriteUs"] = write.into();
                    row["frameDispatchUs"] = dispatch.into();
                    row["frameSendUs"] = send.into();
                }
                eprintln!("{row}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promotion_diagnostics_keep_all_phases_of_the_same_committed_batch() {
        let timer = Timing::new();
        timer.promotion(3, [10, 11, 14, 21, 25, 30]);
        timer.promotion(0, [1, 2, 3, 4, 5, 100]);
        timer.promotion(4, [40, 49, 50, 51, 52, 53]);
        let peak = *timer.promotion.lock().unwrap();
        assert_eq!((peak.samples, peak.rooms, peak.end), (2, 3, 30));
        assert_eq!(peak.phases, [1, 3, 7, 4, 5]);
        assert_eq!(peak.elapsed, 20);
    }

    #[test]
    fn recovery_peak_matches_one_peer_and_includes_failed_attempts() {
        let timer = Timing::new();
        let recovery = Recovery::default();
        recovery.assigned(Route::Mirror, 20, 40);
        recovery.received(&timer, 10, 39); // arrived before activation
        recovery.assigned(Route::Reconnect, 60, 90);
        recovery.received(&timer, 10, 94);
        recovery.received(&timer, 94, 500);
        recovery.assigned(Route::Reconnect, 510, 520);
        recovery.received(&timer, 500, 540);
        recovery.assigned(Route::Mirror, 545, 550);
        recovery.received(&timer, 540, 558);
        let peak = *timer.recovery[Route::Reconnect as usize].lock().unwrap();
        assert_eq!((peak.samples, peak.gap, peak.end), (2, 84, 94));
        assert_eq!(
            (peak.until_failure, peak.assignment, peak.first_mix),
            (10, 70, 4)
        );
        let mirror = *timer.recovery[Route::Mirror as usize].lock().unwrap();
        assert_eq!((mirror.samples, mirror.gap), (1, 18));
    }

    #[test]
    fn largest_send_gap_only_includes_the_matching_frame() {
        let timer = Timing::new();
        let mut peer = Peer {
            transmit: 100,
            ..Default::default()
        };
        let packet = Packet {
            timestamp: 0,
            queued: 150,
            playback: 180,
            encoding: 200,
            encoded: 211,
            submitted: 222,
        };
        peer.packet = Some(packet);
        // An older packet crossing the timestamp wrap must not take
        // the next packet's measurements.
        timer.sent_at(&mut peer, u32::MAX - 959, 220, 225);
        assert!(timer.transmit.sample.lock().unwrap().2.is_none());
        timer.sent_at(&mut peer, 0, 351, 355);
        // A duplicate or retransmission cannot re-use the sample.
        assert!(peer.packet.is_none());
        timer.sent_at(&mut peer, 0, 360, 362);
        let (gap, at, path) = *timer.transmit.sample.lock().unwrap();
        assert_eq!((gap, at), (130, 355));
        let path = path.unwrap();
        assert_eq!(path, [30, 20, 11, 11, 129, 4]);
        assert_eq!(path.iter().sum::<u64>(), 355 - packet.queued);
        timer.sent_at(&mut peer, 960, 800, 803);
        assert!(timer.transmit.sample.lock().unwrap().2.is_none());
    }

    #[test]
    fn ignore_first_packet_and_keep_the_timestamp_of_the_worst_gap() {
        let peak = Peak::default();
        for (start, end) in [
            (0, 1_000_000),
            (12, 32),
            (1000, 980),
            (34, 990),
            (1012, 1070),
        ] {
            peak.record(start, end);
        }
        assert_eq!(*peak.sample.lock().unwrap(), (956, 990, None));
    }
}
