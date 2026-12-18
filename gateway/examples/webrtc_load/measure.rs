// Decode every packet to 20 ms mono. Count weak target tones over five
// frames separately from outright silence and wall-clock delivery stalls.
use serde::Serialize;
use std::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
struct Cadence {
    last: Option<Instant>,
    max_ms: f64,
    end_ms: u64,
}
impl Cadence {
    fn observe(&mut self, start: Option<Instant>, at: Instant) {
        if let Some(last) = self.last.or(start) {
            let gap = at.saturating_duration_since(last).as_secs_f64() * 1000. - 20.;
            if gap > self.max_ms {
                self.max_ms = gap;
                if let Some(start) = start {
                    self.end_ms = at.saturating_duration_since(start).as_millis() as u64;
                }
            }
        }
        self.last = Some(at);
    }
}

// Independent 20 ms witnesses per load station. Neither drives an endpoint
// nor changes the acceptance criteria. Use the same origin as the audio
// meters so a CPU scheduling gap can be compared with the packet timestamps.
#[derive(Default)]
struct Clocks {
    thread: Mutex<Cadence>,
    runtime: Mutex<Cadence>,
}

pub struct Scheduler {
    clocks: Arc<Clocks>,
    start: Instant,
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    #[serde(flatten)]
    audio: Summary,
    #[serde(flatten)]
    clocks: Snapshot,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    max_thread_stall_ms: f64,
    max_thread_stall_end_ms: u64,
    max_runtime_stall_ms: f64,
    max_runtime_stall_end_ms: u64,
}

impl Snapshot {
    pub fn report(self, audio: Summary) -> Report {
        Report {
            audio,
            clocks: self,
        }
    }
}

impl Scheduler {
    pub fn start(start: Instant) -> std::io::Result<Self> {
        const TICK: Duration = Duration::from_millis(20);
        let clocks = Arc::new(Clocks::default());
        let (stop, rx) = mpsc::channel();
        let os = clocks.clone();
        let thread = std::thread::Builder::new()
            .name("load-clock".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(TICK) {
                    os.thread
                        .lock()
                        .unwrap()
                        .observe(Some(start), Instant::now());
                }
            })?;
        let workers = clocks.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(TICK).await;
                workers
                    .runtime
                    .lock()
                    .unwrap()
                    .observe(Some(start), Instant::now());
            }
        });
        Ok(Self {
            clocks,
            start,
            stop,
            thread: Some(thread),
            task,
        })
    }

    pub fn snapshot(&self, end: Instant) -> Snapshot {
        self.clocks.snapshot(self.start, end)
    }
}

impl Clocks {
    fn snapshot(&self, start: Instant, end: Instant) -> Snapshot {
        let peak = |clock: &Mutex<Cadence>| {
            let mut sample = clock.lock().unwrap().clone();
            sample.observe(Some(start), end);
            (sample.max_ms, sample.end_ms)
        };
        let (max_thread_stall_ms, max_thread_stall_end_ms) = peak(&self.thread);
        let (max_runtime_stall_ms, max_runtime_stall_end_ms) = peak(&self.runtime);
        Snapshot {
            max_thread_stall_ms,
            max_thread_stall_end_ms,
            max_runtime_stall_ms,
            max_runtime_stall_end_ms,
        }
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        self.task.abort();
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
#[derive(Clone)]
pub struct Meter {
    reference: [(f32, f32); 160],
    start: Option<Instant>,
    seq: Option<u16>,
    received: u64,
    lost: u64,
    quiet: u32,
    max_silence_ms: u32,
    audio: Cadence,
    wire: Cadence,
    send: Cadence,
    jitter: f64,
    max_jitter: f64,
    group: u8,
    hits: u8,
    samples: u64,
    weak: u64,
    streak: u32,
    longest: u32,
    sent: u64,
}
impl Meter {
    pub fn new(hz: u32) -> Self {
        Self {
            reference: std::array::from_fn(|i| {
                (std::f32::consts::TAU * hz as f32 * i as f32 / 8000.).sin_cos()
            }),
            start: None,
            seq: None,
            received: 0,
            lost: 0,
            quiet: 0,
            max_silence_ms: 0,
            audio: Cadence::default(),
            wire: Cadence::default(),
            send: Cadence::default(),
            jitter: 0.,
            max_jitter: 0.,
            group: 0,
            hits: 0,
            samples: 0,
            weak: 0,
            streak: 0,
            longest: 0,
            sent: 0,
        }
    }
    pub fn begin(&mut self, at: Instant) {
        self.start = Some(at);
    }

    pub fn transmitted(&mut self, at: Instant) {
        self.sent += 1;
        self.send.observe(self.start, at);
    }

    pub fn wire(&mut self, at: Instant) {
        self.wire.observe(self.start, at);
    }

    pub fn snapshot(&self, at: Instant) -> Self {
        // Charging the tail to the running meter would split a single outage
        // into separate, shorter intervals at every reporting boundary.
        let mut report = self.clone();
        report.end(at);
        report
    }

    fn end(&mut self, at: Instant) {
        // There may be no later packet to reveal a stalled endpoint.
        self.audio.observe(self.start, at);
        self.wire.observe(self.start, at);
        self.send.observe(self.start, at);
    }

    pub fn frame(&mut self, seq: u16, at: Instant, pcm: &[i16; 160]) -> bool {
        if let (Some(previous), Some(last)) = (self.seq, self.audio.last) {
            let step = seq.wrapping_sub(previous);
            if step == 0 || step > 32767 {
                return false;
            }
            self.lost += u64::from(step - 1);
            let interval = at.duration_since(last).as_secs_f64() * 1000.;
            self.jitter += ((interval - 20. * f64::from(step)).abs() - self.jitter) / 16.;
            self.max_jitter = self.max_jitter.max(self.jitter);
        }
        self.audio.observe(self.start, at);
        self.seq = Some(seq);
        self.received += 1;
        let (mut x, mut y, mut power) = (0., 0., 0.);
        for (&s, &(sin, cos)) in pcm.iter().zip(&self.reference) {
            let sample = f32::from(s);
            x += sin * sample;
            y += cos * sample;
            power += sample * sample;
        }
        self.quiet = if power < 160. * 32768. * 32768. * 1e-5 {
            self.quiet + 20
        } else {
            0
        };
        self.max_silence_ms = self.max_silence_ms.max(self.quiet);
        let found = x * x + y * y > (80. * 32768. * 0.00562f32).powi(2);
        self.hits += u8::from(found);
        self.group += 1;
        if self.group == 5 {
            let weak = self.hits < 2;
            self.samples += 1;
            self.weak += u64::from(weak);
            self.streak = if weak { self.streak + 1 } else { 0 };
            self.longest = self.longest.max(self.streak);
            self.hits = 0;
            self.group = 0;
        }
        found
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    peers: u64,
    lost: u64,
    received: u64,
    samples: u64,
    weak_tone_samples: u64,
    min_packets_per_second: f64,
    max_consecutive_weak: u32,
    max_audio_stall_ms: f64,
    max_audio_stall_end_ms: u64,
    max_wire_stall_ms: f64,
    max_wire_stall_end_ms: u64,
    max_send_stall_ms: f64,
    max_send_stall_end_ms: u64,
    max_jitter_ms: f64,
    max_silence_ms: u32,
}
impl Summary {
    pub fn merge(readings: &[Meter], elapsed: Duration) -> Self {
        let worst = |cadence: fn(&Meter) -> &Cadence| {
            readings
                .iter()
                .map(cadence)
                .max_by(|a, b| a.max_ms.total_cmp(&b.max_ms))
                .map_or((0., 0), |c| (c.max_ms, c.end_ms))
        };
        let (max_audio_stall_ms, max_audio_stall_end_ms) = worst(|m| &m.audio);
        let (max_wire_stall_ms, max_wire_stall_end_ms) = worst(|m| &m.wire);
        let (max_send_stall_ms, max_send_stall_end_ms) = worst(|m| &m.send);
        Self {
            peers: readings.len() as u64,
            lost: readings.iter().map(|m| m.lost).sum(),
            received: readings.iter().map(|m| m.received).sum(),
            samples: readings.iter().map(|m| m.samples).sum(),
            weak_tone_samples: readings.iter().map(|m| m.weak).sum(),
            min_packets_per_second: readings
                .iter()
                .map(|m| m.sent.min(m.received))
                .min()
                .unwrap_or_default() as f64
                / elapsed.as_secs_f64(),
            max_consecutive_weak: readings.iter().map(|m| m.longest).max().unwrap_or_default(),
            max_audio_stall_ms,
            max_audio_stall_end_ms,
            max_wire_stall_ms,
            max_wire_stall_end_ms,
            max_send_stall_ms,
            max_send_stall_end_ms,
            max_jitter_ms: readings.iter().map(|m| m.max_jitter).fold(0., f64::max),
            max_silence_ms: readings
                .iter()
                .map(|m| m.max_silence_ms)
                .max()
                .unwrap_or_default(),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn station_clocks_sample_the_tail_without_resetting_either_peak() {
        let start = Instant::now();
        let mut clocks = Clocks::default();
        let tick = |ms| start + Duration::from_millis(ms);
        clocks
            .thread
            .get_mut()
            .unwrap()
            .observe(Some(start), tick(20));
        clocks
            .runtime
            .get_mut()
            .unwrap()
            .observe(Some(start), tick(75));
        let first = clocks.snapshot(start, tick(80));
        let last = clocks.snapshot(start, tick(95));
        assert_eq!(first.max_thread_stall_ms, 40.);
        assert_eq!(last.max_thread_stall_ms, 55.);
        assert_eq!(last.max_thread_stall_end_ms, 95);
        assert_eq!(last.max_runtime_stall_ms, 55.);
        assert_eq!(last.max_runtime_stall_end_ms, 75);
    }
    #[test]
    fn reporting_does_not_reset_outages_or_sequence_tracking() {
        let start = Instant::now();
        let mut meter = Meter::new(440);
        meter.begin(start);
        meter.frame(65535, start + Duration::from_millis(20), &[0; 160]);
        let snapshot = meter.snapshot(start + Duration::from_millis(100));
        assert_eq!(snapshot.audio.max_ms, 60.);
        assert_eq!(snapshot.send.max_ms, 80.);
        meter.frame(1, start + Duration::from_millis(180), &[0; 160]);
        meter.end(start + Duration::from_millis(200));
        assert_eq!(meter.audio.max_ms, 140.);
        assert_eq!(meter.send.max_ms, 180.);
        assert_eq!(meter.lost, 1);
        assert_eq!(meter.received, 2);
        assert_eq!(meter.max_silence_ms, 40);
    }

    #[test]
    fn wire_interval_is_independent_of_decoder_and_local_send_gaps() {
        let t = Instant::now();
        let mut a = Meter::new(440);
        a.begin(t);
        for ms in [20, 40, 60, 80, 100] {
            a.wire(t + Duration::from_millis(ms));
        }
        a.transmitted(t + Duration::from_millis(60));
        a.frame(1, t + Duration::from_millis(90), &[0; 160]);
        a.end(t + Duration::from_millis(110));
        let mut b = Meter::new(440);
        b.begin(t);
        b.wire(t + Duration::from_millis(20));
        for ms in [20, 40, 60, 80] {
            b.transmitted(t + Duration::from_millis(ms));
        }
        b.frame(1, t + Duration::from_millis(30), &[0; 160]);
        b.end(t + Duration::from_millis(100));
        let result = Summary::merge(&[a, b], Duration::from_millis(110));
        assert_eq!(
            (result.max_wire_stall_ms, result.max_wire_stall_end_ms),
            (60., 100)
        );
        assert_eq!(
            (result.max_send_stall_ms, result.max_send_stall_end_ms),
            (40., 60)
        );
        assert_eq!(
            (result.max_audio_stall_ms, result.max_audio_stall_end_ms),
            (70., 90)
        );
    }
    #[test]
    fn stall_time_is_taken_from_the_worst_stream_including_a_missing_tail() {
        let start = Instant::now();
        let mut a = Meter::new(440);
        a.begin(start);
        a.frame(1, start + Duration::from_millis(25), &[0; 160]);
        a.frame(2, start + Duration::from_millis(150), &[0; 160]);
        a.frame(3, start + Duration::from_millis(170), &[0; 160]);
        let mut b = Meter::new(440);
        b.begin(start);
        b.frame(1, start + Duration::from_millis(40), &[0; 160]);
        b.frame(2, start + Duration::from_millis(155), &[0; 160]);
        let mut meters = [a, b];
        let report = Summary::merge(&meters, Duration::from_millis(200));
        assert_eq!(report.max_audio_stall_ms, 105.);
        assert_eq!(report.max_audio_stall_end_ms, 150);
        meters[1].end(start + Duration::from_millis(400));
        let report = Summary::merge(&meters, Duration::from_millis(400));
        assert_eq!(report.max_audio_stall_ms, 225.);
        assert_eq!(report.max_audio_stall_end_ms, 400);
    }

    #[test]
    fn leading_and_trailing_outages_count_even_without_another_packet() {
        let now = Instant::now();
        let mut meter = Meter::new(800);
        meter.begin(now);
        meter.frame(42, now + Duration::from_millis(130), &[0; 160]);
        assert!((meter.audio.max_ms - 110.).abs() < 0.01);
        meter.end(now + Duration::from_millis(300));
        assert!((meter.audio.max_ms - 150.).abs() < 0.01);
        assert_eq!(meter.max_silence_ms, 20);
        let mut empty = Meter::new(800);
        empty.begin(now);
        empty.end(now + Duration::from_millis(500));
        assert!((empty.audio.max_ms - 480.).abs() < 0.01);
    }

    #[test]
    fn distinguish_target_from_other_tones_and_count_loss_across_wrap() {
        let mut meter = Meter::new(800);
        let time = std::time::Instant::now();
        let signal = |hz: f32| {
            std::array::from_fn(|i| {
                (5000. * (std::f32::consts::TAU * hz * i as f32 / 8000.).sin()) as i16
            })
        };
        assert!(meter.frame(65534, time, &signal(800.)));
        assert!(!meter.frame(65535, time + Duration::from_millis(20), &signal(1200.)));
        assert!(!meter.frame(1, time + Duration::from_millis(60), &[0; 160]));
        assert!(!meter.frame(2, time + Duration::from_millis(80), &[0; 160]));
        assert!(meter.frame(3, time + Duration::from_millis(100), &signal(800.)));
        assert_eq!(meter.received, 5);
        assert_eq!(meter.lost, 1);
        assert_eq!(meter.max_silence_ms, 40);
        assert_eq!(meter.audio.max_ms, 20.);
    }
}
