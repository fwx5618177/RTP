//! One grouped socket per local room, format and engine. The PostgreSQL
//! room lock serializes admissions, including the first connection.
mod compact;
pub(super) mod hold;
use super::{MixKind, Port, Stream, status, transport};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot},
    time::{Instant, timeout_at},
};

// Reading regular mixes only tests the downlink. One outstanding challenge
// per room checks both directions even during complete caller silence.
const PROBE_INTERVAL: Duration = Duration::from_millis(100);
// Only already-mirrored rooms on a low-latency pair use this deadline.
const MIRRORED_TIMEOUT: Duration = Duration::from_millis(45);
const MIX_PERIOD: Duration = Duration::from_millis(20);
const PATH_TIMEOUT: Duration = Duration::from_millis(320);
const RESPONSIVE_TIMEOUT: Duration = Duration::from_millis(120);
const STABLE_RTT: Duration = Duration::from_millis(26);

#[derive(Default, Clone, Copy, PartialEq)]
pub(super) enum Monitor {
    #[default]
    Off,
    Regular,
    WithHolds,
    Adaptive,
}
#[cfg(test)]
const LANE: usize = 8 + super::SAMPLES * 2;
const MAX: usize = crate::rooms::MAX_MEMBERS;
type Key = (String, u16, super::Format);
type TimedPcm = (Instant, Vec<u8>);

// Independent 20 ms clocks sometimes straddle a tick. A latest-value
// watch would lose a frame on each crossing. Keep one extra, with a
// cursor per destination so that staging a route cannot steal its audio.
#[derive(Default)]
pub(super) struct Captures {
    frames: [Option<TimedPcm>; 2],
    sequence: u64,
    primary: Option<Instant>,
    assisted: bool,
}
impl Captures {
    pub(super) fn push(&mut self, now: Instant, pcm: &[u8]) {
        self.primary = Some(now);
        self.assisted = false;
        self.sequence += 1;
        let slot = &mut self.frames[(self.sequence % 2) as usize];
        let (at, data) = slot.get_or_insert_with(|| (now, Vec::new()));
        *at = now;
        data.clear();
        data.extend_from_slice(pcm);
    }

    pub(super) fn clear(&mut self) {
        self.frames = [None, None];
        self.assisted = false;
        self.primary = None;
    }

    pub(super) fn catch_up(&mut self, now: Instant) -> Option<&[u8]> {
        if !std::mem::take(&mut self.assisted) {
            return None;
        }
        let (at, pcm) = self.frames[(self.sequence % 2) as usize].as_ref()?;
        if now.duration_since(*at) >= MIX_PERIOD / 2 {
            return None;
        }
        self.primary = Some(now);
        Some(pcm)
    }

    fn read(&self, cursor: &mut u64, dst: &mut [u8], now: Instant) -> bool {
        *cursor = (*cursor).max(self.sequence.saturating_sub(2));
        while *cursor < self.sequence {
            *cursor += 1;
            if let Some((at, data)) = &self.frames[(*cursor % 2) as usize]
                && now.duration_since(*at) < MIX_PERIOD * 2
            {
                dst.copy_from_slice(data);
                return true;
            }
        }
        false
    }
}
pub(super) type StandbyClock = Arc<Mutex<ArrivalClock>>;
#[derive(Default)]
pub struct ArrivalClock {
    last: Option<Instant>,
    // Send time, not receipt time. A delayed ACK released from a backlog
    // cannot establish that the return path still carries fresh input.
    verified: Option<Instant>,
    paced: bool,
}
impl ArrivalClock {
    fn record(&mut self, now: Instant, verified: Option<Instant>) {
        self.verified = verified;
        // Buffered snapshots released together after a common stall have
        // fresh arrival times but do not demonstrate a working audio clock.
        self.paced = self.last.is_some_and(|last| {
            (MIX_PERIOD / 2..=MIX_PERIOD + Duration::from_millis(12))
                .contains(&now.duration_since(last))
        });
        self.last = Some(now);
    }
}
type RecentMix = Arc<Mutex<Option<TimedPcm>>>;
type Reply = oneshot::Sender<io::Result<Reservation>>;
type Request = (u64, Reply);
#[derive(Clone, Default)]
pub(super) struct Groups(Arc<Mutex<HashMap<Key, mpsc::Sender<Request>>>>);

pub struct Reservation {
    pub promotion: super::Promotion,
    pub(crate) hold: Option<hold::GroupHold>,
    bind: oneshot::Sender<Binding>,
    preview: Option<oneshot::Sender<Preview>>,
    recent: Option<RecentMix>,
}
struct Preview {
    port: std::sync::Weak<Port>,
    cursor: u64,
    recent: RecentMix,
    clock: StandbyClock,
    ready: Option<oneshot::Sender<()>>,
    sent: bool,
    source: Option<Stream>,
}
struct Waiting {
    bind: oneshot::Receiver<Binding>,
    preview: oneshot::Receiver<Preview>,
    active: Option<Preview>,
}
impl Waiting {
    fn forward(&mut self, dst: &mut [u8], now: Instant, verified: Option<Instant>) -> bool {
        if self.active.is_none()
            && let Ok(preview) = self.preview.try_recv()
        {
            self.active = Some(preview);
        }
        let Some(preview) = self.active.as_mut() else {
            return false;
        };
        let Some(port) = preview.port.upgrade() else {
            return false;
        };
        if port.closed.load(Relaxed) || self.bind.is_terminated() {
            self.active = None;
            return false;
        }
        let paced = {
            let mut clock = preview.clock.lock().unwrap();
            clock.record(now, verified);
            clock.paced
        };
        // Prime only after one full tick with mirrored input. Thereafter
        // keep the newest real return mix even when the primary no longer
        // clocks our own capture. Other gateways may still be speaking.
        let primed = preview.ready.is_none();
        if preview.sent || primed {
            let mut recent = preview.recent.lock().unwrap();
            let (at, frame) = recent.get_or_insert_with(|| (now, Vec::new()));
            *at = now;
            frame.clear();
            frame.extend_from_slice(dst);
            if let Some(ready) = preview.ready.take() {
                let _ = ready.send(());
            }
        }
        let mut captures = port.preview.get().unwrap().lock().unwrap();
        preview.sent = captures.read(&mut preview.cursor, dst, now);
        // Keep capture running while the route is being committed. The
        // relay has already cleared port.mirrored by then, but still owns
        // this primed reservation. A planned handoff has no source.
        // Standby output must never reach playback or the echo filter.
        if !preview.sent
            && paced
            && primed
            && !port.muted.load(Relaxed)
            && let Some(stream) = &preview.source
            && let Some(primary) = captures.primary
            && (MIX_PERIOD + MIX_PERIOD / 2..PATH_TIMEOUT).contains(&now.duration_since(primary))
        {
            dst.fill(0);
            stream.read_input(&port, dst);
            stream.request_capture(&port);
            captures.push(now, dst);
            captures.assisted = true;
            captures.primary = Some(primary);
            preview.cursor = captures.sequence;
            preview.sent = true;
        }
        if preview.sent && port.muted.load(Relaxed) {
            dst.fill(0);
            preview.cursor = captures.sequence;
        }
        preview.sent
    }
}
struct Binding {
    stream: Stream,
    port: Arc<Port>,
    generation: i64,
    finished: Option<oneshot::Sender<()>>,
}
impl Reservation {
    pub async fn closed(&mut self) {
        self.bind.closed().await;
    }
    pub fn live(&self) -> bool {
        !self.bind.is_closed()
    }
    pub fn primed(&self) -> bool {
        self.preview.is_none()
    }
    pub fn prime(
        &mut self,
        port: &Arc<Port>,
        source: Option<&Stream>,
    ) -> io::Result<oneshot::Receiver<()>> {
        let cursor = port
            .preview
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .sequence;
        let (ready, rx) = oneshot::channel();
        self.preview
            .take()
            .ok_or_else(lost)?
            .send(Preview {
                port: Arc::downgrade(port),
                cursor,
                clock: port
                    .standby_clock
                    .get_or_init(StandbyClock::default)
                    .clone(),
                recent: self.recent.insert(RecentMix::default()).clone(),
                ready: Some(ready),
                sent: false,
                source: source.cloned(),
            })
            .map_err(|_| lost())?;
        Ok(rx)
    }
    pub(super) async fn run(
        self,
        stream: Stream,
        port: Arc<Port>,
        generation: i64,
    ) -> io::Result<()> {
        if self.bind.is_closed() {
            return Err(lost());
        }
        // Only a committed route may deliver the standby mix. If the
        // previous clock missed a tick, don't wait another 20 ms to bind.
        if let Some(recent) = self.recent
            && let Some((at, pcm)) = recent.lock().unwrap().take()
            && let Some(last) = port.preview.get().and_then(|p| p.lock().unwrap().primary)
        {
            let now = Instant::now();
            if at > last
                && now.duration_since(last) >= MIX_PERIOD
                && now.duration_since(at) < MIX_PERIOD
                && !port.closed.load(Relaxed)
                && port.generation.load(Relaxed) <= generation
            {
                stream.deliver(&port, &pcm, MixKind::Playback);
            }
        }
        let (finished, end) = oneshot::channel();
        self.bind
            .send(Binding {
                stream,
                port,
                generation,
                finished: Some(finished),
            })
            .map_err(|_| lost())?;
        end.await.map_err(|_| lost())
    }
}
fn lost() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "room transport ended")
}

impl Groups {
    pub(super) fn contains(&self, key: &Key) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(key)
            .is_some_and(|sender| !sender.is_closed())
    }

    pub(super) async fn existing(&self, key: &Key, id: u64) -> Option<io::Result<Reservation>> {
        let sender = self.0.lock().unwrap().get(key)?.clone();
        let (reply, rx) = oneshot::channel();
        sender.send((id, reply)).await.ok()?;
        rx.await.ok()
    }

    pub(super) fn open(
        &self,
        key: Key,
        id: u64,
        socket: transport::Connection,
        monitor: Monitor,
    ) -> Reservation {
        let (tx, rx) = mpsc::channel(MAX);
        self.0.lock().unwrap().insert(key.clone(), tx.clone());
        let groups = self.clone();
        let mut room = Room {
            format: key.2,
            monitor,
            first: (monitor == Monitor::Adaptive).then_some(id),
            holds: (monitor == Monitor::WithHolds).then(hold::Control::new),
            ..Default::default()
        };
        let first = room.reserve(id);
        tokio::spawn(async move {
            if let Err(e) = room.serve(socket, rx).await {
                if let Some(timing) = crate::telemetry::timing::active()
                    && e.kind() == io::ErrorKind::TimedOut
                {
                    let details = room.timeout_details(Instant::now(), timing.epoch_ms());
                    // Assemble one line before writing. Both test gateways
                    // may report hundreds of simultaneous socket failures.
                    let line = format!("media room {}: {e} {details}\n", key.1);
                    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
                } else {
                    eprintln!("media room {}: {e}", key.1);
                }
            }
            let mut entries = groups.0.lock().unwrap();
            if entries
                .get(&key)
                .is_some_and(|entry| entry.same_channel(&tx))
            {
                entries.remove(&key);
            }
        });
        first
    }
}

enum Seat {
    Waiting(Waiting),
    Live(Binding),
}
#[derive(Default)]
struct Room {
    monitor: Monitor,
    holds: Option<hold::Control>,
    first: Option<u64>,
    format: super::Format,
    promotion: super::Promotion,
    seats: BTreeMap<u64, Seat>,
    joining: HashMap<u64, Reply>,
    challenge: Option<Challenge>,
    verified: Option<Instant>,
    prompt: u8,
    stable: u8,
    jitter_limit: Duration,
    replies: u8,
    last_snapshot: Option<Instant>,
    writing: bool,
    probe_expired: bool,
}
#[derive(Debug)]
enum Received {
    Mix,
    ProbeAck,
}

#[derive(Clone, Copy)]
struct Challenge {
    mirrored: bool,
    nonce: u64,
    sent: Instant,
    until: Instant,
    // Mirror grace uses the first mix. Adaptive probes track the last
    // mix instead to reject queued frames arriving in a burst.
    unanswered: Option<Instant>,
    paced_mixes: u8,
}
impl Challenge {
    fn expedited(self) -> bool {
        self.mirrored && self.until.duration_since(self.sent) < PATH_TIMEOUT
    }

    // A primed seat alone is insufficient when both paths have stalled.
    fn shared_pause(self, clock: Option<&StandbyClock>, now: Instant) -> bool {
        self.expedited()
            && !clock.is_some_and(|clock| {
                let clock = clock.lock().unwrap();
                clock.paced
                    && clock
                        .verified
                        .is_some_and(|sent| now.duration_since(sent) <= 3 * MIX_PERIOD)
                    && clock.last.is_some_and(|last| {
                        last > self.sent && now.duration_since(last) <= Duration::from_millis(24)
                    })
            })
    }
}

// Keep polling the same operation after a common stall. Restarting a
// partially read snapshot or written record would corrupt grouped framing.
async fn guard_io<T>(
    operation: impl Future<Output = io::Result<T>>,
    probe: Option<Challenge>,
    clock: Option<&StandbyClock>,
    idle: Duration,
) -> io::Result<T> {
    let deadline = probe.map_or_else(|| Instant::now() + idle, |p| p.until);
    let mut operation = std::pin::pin!(operation);
    match timeout_at(deadline, &mut operation).await {
        Ok(result) => result,
        Err(e) => {
            let Some(p) = probe.filter(|p| p.shared_pause(clock, Instant::now())) else {
                return Err(e.into());
            };
            // Keep the same read/write future pinned. If only the mirror
            // resumes on a steady clock, a real outage need not wait 320ms.
            let end = p.sent + PATH_TIMEOUT;
            loop {
                let retry = (Instant::now() + MIX_PERIOD).min(end);
                match timeout_at(retry, &mut operation).await {
                    Ok(result) => return result,
                    Err(e) if retry == end || !p.shared_pause(clock, Instant::now()) => {
                        return Err(e.into());
                    }
                    Err(_) => {}
                }
            }
        }
    }
}

impl Room {
    fn timeout_details(&self, now: Instant, end: u64) -> serde_json::Value {
        let mut role = "joining";
        for seat in self.seats.values() {
            match seat {
                Seat::Live(_) => {
                    role = "active";
                    break;
                }
                Seat::Waiting(wait) if wait.active.is_some() => role = "preview",
                _ => {}
            }
        }
        let age = |start| now.saturating_duration_since(start).as_micros() as u64;
        let phase = if self.writing {
            "write"
        } else if self.probe_expired {
            "probe"
        } else {
            "read"
        };
        serde_json::json!({
            "gatewayTimeout": phase, "role": role, "endMs": end, "pid": std::process::id(),
            "lastMixAgeUs": self.last_snapshot.map(age),
            "verifiedProbeAgeUs": self.verified.map(age),
            "pendingProbeUs": self.challenge.map(|p| age(p.sent)),
            "unansweredMixes": self.challenge.filter(|p| p.mirrored).map(|p| p.paced_mixes),
            "mirrored": self.challenge.is_some_and(|p| p.mirrored),
        })
    }

    fn check_progress(&mut self, clock: Option<&StandbyClock>, now: Instant) {
        if let Some(p) = self.challenge.as_mut()
            && now.duration_since(p.sent) >= Duration::from_millis(32)
            && p.shared_pause(clock, now)
        {
            // Recheck the standby clock on the next tick. A single
            // delayed snapshot must not disable hot recovery for 320 ms.
            self.prompt = 0;
            p.until = p.until.max(now + MIX_PERIOD).min(p.sent + PATH_TIMEOUT);
        }
    }

    fn observe_probe(&mut self, elapsed: Duration) {
        // Without a hot replica, allow one additional mix period for a
        // delayed echo. Eight clean RTTs are required again after a slow
        // reply. Keep this separate from the more aggressive hot path.
        if self.monitor == Monitor::Adaptive {
            // Keep the two streaks independent. A 27–40 ms echo ends
            // the low-jitter streak without discarding the wider margin.
            self.stable = if elapsed <= STABLE_RTT {
                self.stable.saturating_add(1)
            } else {
                0
            };
            self.prompt = if elapsed <= 2 * MIX_PERIOD {
                self.prompt.saturating_add(1)
            } else {
                0
            };
            return;
        }
        // At high CPU load an otherwise healthy path can take two ticks
        // to echo a probe. Keep the measured margin until a full second
        // of punctual replies, without extending the non-mirrored limit.
        if elapsed >= Duration::from_millis(30) {
            self.jitter_limit = self
                .jitter_limit
                .max((elapsed * 2).min(Duration::from_millis(120)));
        }
        self.replies = self.replies.saturating_add(1);
        self.prompt = if elapsed <= Duration::from_millis(24) {
            if self.prompt >= 49 {
                self.jitter_limit = Duration::ZERO;
            }
            self.prompt.saturating_add(1)
        } else {
            0
        };
    }

    // A primary without a hot replica cannot use the standby clock as a
    // witness. Shorten its timeout only after a sustained run of prompt
    // round trips. Keep the conservative limit for jittery routes.
    fn path_timeout(&self) -> Duration {
        match self.monitor {
            Monitor::Adaptive if self.stable >= 12 => STABLE_RTT * 2,
            Monitor::Adaptive if self.prompt >= 8 => RESPONSIVE_TIMEOUT,
            _ => PATH_TIMEOUT,
        }
    }

    fn probe(&self, nonce: u64, now: Instant, mirrored: bool) -> Challenge {
        let limit = if !mirrored {
            self.path_timeout()
        } else if self.replies < 4 {
            // Allow one extra tick during transport startup and re-arming.
            MIRRORED_TIMEOUT + MIX_PERIOD
        } else {
            MIRRORED_TIMEOUT
        };
        Challenge {
            mirrored,
            nonce,
            sent: now,
            until: now + limit.max(self.jitter_limit),
            unanswered: None,
            paced_mixes: 0,
        }
    }

    // A scheduling pause can delay both the snapshot and its ACK.
    fn expired_after_snapshot(&mut self, now: Instant) -> bool {
        let Some(probe) = self.challenge.as_mut() else {
            return false;
        };
        let window = MIX_PERIOD / 2;
        if self.monitor == Monitor::Adaptive && self.prompt >= 8 && !probe.mirrored {
            // A healthy return path keeps sending mixes during an uplink
            // cut. Require three spaced frames and at least two stable
            // round trips before concluding that the echo was lost.
            probe.paced_mixes = match probe.unanswered.replace(now) {
                Some(last)
                    if (window..=MIX_PERIOD + window).contains(&now.duration_since(last)) =>
                {
                    probe.paced_mixes.saturating_add(1)
                }
                _ => 1,
            };
            return now >= probe.until
                || (probe.paced_mixes >= 3 && now.duration_since(probe.sent) >= STABLE_RTT * 2);
        }
        let first = *probe.unanswered.get_or_insert(now);
        if probe.expedited() {
            // A burst of buffered PCM is only one observation of the
            // return path. Count up to two independently clocked mixes.
            probe.paced_mixes = if now.duration_since(first) >= window {
                2
            } else {
                1
            };
            // If the first unanswered mix was late, the echo may only
            // make the next tick. Never renew this grace on later mixes.
            probe.until = probe
                .until
                .max(first + MIX_PERIOD)
                .min(probe.sent + PATH_TIMEOUT);
        }
        now >= probe.until
            || (self.prompt >= 50
                && probe.expedited()
                && probe.paced_mixes >= 2
                && now.duration_since(probe.sent) >= Duration::from_millis(32))
    }

    fn reserve(&mut self, id: u64) -> Reservation {
        let (tx, rx) = oneshot::channel();
        let (preview, receiver) = oneshot::channel();
        self.seats.insert(
            id,
            Seat::Waiting(Waiting {
                bind: rx,
                preview: receiver,
                active: None,
            }),
        );
        Reservation {
            promotion: self.promotion.clone(),
            hold: self.holds.as_ref().map(|control| control.sender.clone()),
            bind: tx,
            preview: Some(preview),
            recent: None,
        }
    }

    async fn serve(
        &mut self,
        mut socket: transport::Connection,
        mut requests: mpsc::Receiver<Request>,
    ) -> io::Result<()> {
        let mut next_probe = Instant::now();
        let mut clock = None;
        let lane = self.format.lane();
        let mut input = Vec::with_capacity(4 * lane);
        let mut output = Vec::with_capacity(1 + 4 * (lane + 10));
        loop {
            // The timeout covers a whole snapshot, including admission replies.
            let idle = if self.monitor != Monitor::Off {
                self.path_timeout()
            } else {
                Duration::from_secs(3)
            };
            self.read_mix(&mut socket, &mut input, clock.as_ref(), idle)
                .await?;
            let received = Instant::now();
            self.last_snapshot = Some(received);
            self.check_progress(clock.as_ref(), received);
            if self.expired_after_snapshot(received) {
                self.probe_expired = true;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "media path probe expired",
                ));
            }
            output.clear();
            output.push(0);
            let mut previous = None;
            let mut standby = None;
            let mut previewing = false;
            for row in input.chunks_exact_mut(lane) {
                let id = u64::from_be_bytes(row[..8].try_into().unwrap());
                if previous.is_some_and(|p| id <= p) {
                    return Err(io::Error::other("invalid member order"));
                }
                previous = Some(id);
                // A snapshot already in flight may still contain a departed seat.
                let Some(seat) = self.seats.get_mut(&id) else {
                    continue;
                };
                if let Seat::Waiting(rx) = seat
                    && let Ok(binding) = rx.bind.try_recv()
                {
                    *seat = Seat::Live(binding);
                }
                let send = match seat {
                    Seat::Live(binding)
                        if !binding.port.closed.load(Relaxed)
                            && binding.port.generation.load(Relaxed) <= binding.generation =>
                    {
                        if self.first == Some(id) {
                            self.first = None;
                        }
                        if standby.is_none() && binding.port.mirrored.load(Relaxed) {
                            standby = binding.port.standby_clock.get().cloned();
                        }
                        binding.stream.exchange(&binding.port, &mut row[8..]);
                        true
                    }
                    Seat::Waiting(waiting) => {
                        let sent = waiting.forward(&mut row[8..], received, self.verified);
                        previewing |= waiting.active.as_ref().is_some_and(|p| p.source.is_some());
                        sent
                    }
                    _ => false,
                };
                if send {
                    output[0] += 1;
                    output.extend_from_slice(row);
                }
            }
            if output[0] == 0 {
                output.clear();
            } else if self.format == super::Format::AdaptiveStereo {
                compact::pack(&mut output);
            }
            let now = Instant::now();
            if self.monitor != Monitor::Off
                && self.challenge.is_none()
                // Piggyback a challenge on standby input too. Keep its
                // own timeout conservative even when the primary is hot.
                && (standby.is_some() || previewing || now >= next_probe)
            {
                let nonce = rand::random::<u64>();
                clock = standby;
                self.challenge = Some(self.probe(nonce, now, clock.is_some()));
                // A responsive non-mirrored path probes every mix. Do
                // not add a separate 100 ms blind interval before a cut.
                next_probe = if self.monitor == Monitor::Adaptive {
                    now
                } else {
                    now + PROBE_INTERVAL
                };
                output.extend_from_slice(&[0, 3]);
                output.extend_from_slice(&nonce.to_be_bytes());
            }
            while let Ok((id, reply)) = requests.try_recv() {
                if reply.is_closed() {
                    continue;
                }
                if self.seats.contains_key(&id) || self.joining.contains_key(&id) {
                    let _ = reply.send(Err(io::Error::from(io::ErrorKind::AlreadyExists)));
                    continue;
                }
                self.joining.insert(id, reply);
                output.extend_from_slice(&[0, 1]);
                output.extend_from_slice(&id.to_be_bytes());
            }
            // Release members independently. Never send a last-member leave
            // ahead of a pending join: the last member owns the socket.
            if self.joining.is_empty() {
                self.seats.retain(|id, seat| {
                    let keep = match seat {
                        Seat::Waiting(rx) => !rx.bind.is_terminated(),
                        Seat::Live(b) => {
                            if b.stream.closed() || b.port.closed.load(Relaxed) {
                                if let Some(done) = b.finished.take() {
                                    let _ = done.send(());
                                }
                                false
                            } else {
                                b.port.generation.load(Relaxed) <= b.generation
                            }
                        }
                    };
                    if !keep {
                        output.extend_from_slice(&[0, 2]);
                        output.extend_from_slice(&id.to_be_bytes());
                    }
                    keep
                });
                if self.seats.is_empty() {
                    return Ok(());
                }
            }
            if !output.is_empty() {
                self.writing = true;
                guard_io(
                    socket.write_all(&output),
                    self.challenge,
                    clock.as_ref(),
                    Duration::from_millis(500),
                )
                .await?;
                self.writing = false;
            }
        }
    }

    async fn read_mix(
        &mut self,
        socket: &mut transport::Connection,
        input: &mut Vec<u8>,
        clock: Option<&StandbyClock>,
        idle: Duration,
    ) -> io::Result<()> {
        let mut probe = self.challenge;
        // The first mix can already be in flight when a probe is sent.
        // Its echo may be at the front of the next TLS record. Bound
        // the read grace from send time, never from successive arrivals.
        // Two independently clocked mixes retain the fast uplink deadline.
        if let Some(p) = &mut probe
            && p.expedited()
            && p.paced_mixes < 2
        {
            p.until = p.until.max(p.sent + 3 * MIX_PERIOD);
        }
        loop {
            match guard_io(self.snapshot(socket, input), probe, clock, idle).await? {
                Received::Mix => return Ok(()),
                Received::ProbeAck => {
                    // An ACK can be flushed before the next mix. Finish that
                    // frame on its own tick, bounded by the original hard cap.
                    // snapshot consumes the nonce, so no second ACK can renew it.
                    if let Some(p) = &mut probe {
                        p.until = p
                            .until
                            .max(Instant::now() + MIX_PERIOD)
                            .min(p.sent + PATH_TIMEOUT);
                    }
                }
            }
        }
    }

    // Only the first seat on a new connection has no ongoing mix clock.
    // Binding happens after the route commits. Keep it even if the first
    // downlink byte wins the race while we wait for fresh microphone PCM.
    async fn first_input(&mut self, id: u64) -> Option<Vec<u8>> {
        let seat = self.seats.get_mut(&id)?;
        if let Seat::Waiting(waiting) = seat {
            *seat = Seat::Live((&mut waiting.bind).await.ok()?);
        }
        let Seat::Live(binding) = seat else {
            unreachable!()
        };
        let port = &binding.port;
        let allowed = || {
            !port.closed.load(Relaxed)
                && !port.muted.load(Relaxed)
                && port.generation.load(Relaxed) <= binding.generation
        };
        if port.frames.load(Relaxed) == 0 || !allowed() {
            return None;
        }
        let stream = &binding.stream;
        let input = std::future::poll_fn(|cx| stream.input.lock().unwrap().poll_recv(cx)).await?;
        if !allowed() || stream.closed() {
            return None;
        }
        let mut row = vec![0; 1 + self.format.lane()];
        row[0] = 1;
        row[1..9].copy_from_slice(&id.to_be_bytes());
        Stream::encode_input(port, &mut row[9..], Some(input));
        if self.format == super::Format::AdaptiveStereo {
            compact::pack(&mut row);
        }
        // Refill the usual one-tick pipeline for the first duplex exchange.
        stream.request_capture(port);
        Some(row)
    }

    async fn snapshot(
        &mut self,
        socket: &mut transport::Connection,
        input: &mut Vec<u8>,
    ) -> io::Result<Received> {
        loop {
            // A probe ACK or a mix sent before the route commits does not
            // clock this seat. Stop racing input only after a write or the
            // first actual duplex exchange on this connection.
            let header = if let Some(id) = self.first {
                tokio::select! {
                    biased;
                    byte = socket.read_u8() => byte?,
                    row = self.first_input(id) => {
                        self.first = None;
                        if let Some(row) = row {
                            socket.write_all(&row).await?;
                        }
                        socket.read_u8().await?
                    }
                }
            } else if let Some(holds) = &mut self.holds {
                holds.header(socket).await?
            } else {
                socket.read_u8().await?
            };
            let packed = header & compact::FLAG != 0;
            let count = usize::from(header & !compact::FLAG);
            if count > MAX
                || (packed && (count == 0 || self.format != super::Format::AdaptiveStereo))
            {
                return Err(io::Error::other("invalid room snapshot header"));
            }
            if count > 0 {
                let stride = if packed {
                    compact::SHORT
                } else {
                    self.format.lane()
                };
                input.resize(count * stride, 0);
                socket.read_exact(input).await?;
                if packed {
                    compact::expand(input);
                }
                return Ok(Received::Mix);
            }
            let code = socket.read_u8().await?;
            let id = socket.read_u64().await?;
            if code & hold::FLAG != 0 {
                self.holds
                    .as_mut()
                    .ok_or_else(|| io::Error::other("unnegotiated room reservation"))?
                    .complete(id, code & !hold::FLAG)?;
                continue;
            }
            if code == 4 {
                let Some(probe) = self.challenge.filter(|p| p.nonce == id) else {
                    return Err(io::Error::other("unexpected media probe response"));
                };
                self.verified = Some(probe.sent);
                self.observe_probe(probe.sent.elapsed());
                self.challenge = None;
                return Ok(Received::ProbeAck);
            }
            let reply = self
                .joining
                .remove(&id)
                .ok_or_else(|| io::Error::other("unsolicited join response"))?;
            let _ = reply.send(status(code).map(|()| self.reserve(id)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn initial_silent_snapshot_does_not_consume_the_recovery_opportunity() {
        use super::super::{Connection, Format, SAMPLES, channels};
        let (socket, mut mixer) = tokio::io::duplex(4096);
        let seat = Groups::default().open(
            ("target".into(), 1, Format::Phone),
            17,
            Box::new(socket),
            Monitor::Adaptive,
        );
        // A mixer can tick before the route transaction commits. It may
        // receive a probe, but no media until the reservation is bound.
        let mut row = [0; 1 + LANE];
        row[0] = 1;
        row[1..9].copy_from_slice(&17u64.to_be_bytes());
        mixer.write_all(&row).await.unwrap();
        let mut probe = [0; 10];
        mixer.read_exact(&mut probe).await.unwrap();
        assert_eq!(probe[..2], [0, 3]);
        probe[1] = 4;
        mixer.write_all(&probe).await.unwrap();
        let (mut member, stream) = channels(17, false, Default::default());
        let port = Arc::new(Port::default());
        port.frames.store(1, Relaxed);
        let task = tokio::spawn(async move { stream.run(Connection::Group(seat), &port, 2).await });
        assert_eq!(member.output.recv().await.unwrap().kind, MixKind::Capture);
        member.capture(Some([123; SAMPLES]), &[0; SAMPLES]);
        tokio::time::timeout(Duration::from_millis(150), mixer.read_exact(&mut row))
            .await
            .expect("waited for a second mix after commit")
            .unwrap();
        assert_eq!(&row[9..11], &123i16.to_le_bytes());
        drop(mixer);
        let _ = task.await.unwrap();
    }

    #[tokio::test]
    async fn first_recovered_stereo_frame_respects_wire_format() {
        use super::super::{Connection, Format, STEREO, channels};
        for (format, right, packed) in [
            (Format::Stereo, 45, false),
            (Format::AdaptiveStereo, 45, false),
            (Format::AdaptiveStereo, 23, true),
        ] {
            let (socket, mut mixer) = tokio::io::duplex(4096);
            let seat = Groups::default().open(
                ("target".into(), 1, format),
                17,
                Box::new(socket),
                Monitor::Adaptive,
            );
            let (mut member, stream) = channels(17, false, Default::default());
            let port = Arc::new(Port::new(1, format, false));
            port.frames.store(1, Relaxed);
            let task =
                tokio::spawn(async move { stream.run(Connection::Group(seat), &port, 2).await });
            assert_eq!(member.output.recv().await.unwrap().kind, MixKind::Capture);
            let pcm = std::array::from_fn(|i| if i % 2 == 0 { 23 } else { right });
            member.capture(Some(pcm), &[0; STEREO]);
            let mut row = vec![
                0;
                1 + if packed {
                    compact::SHORT
                } else {
                    format.lane()
                }
            ];
            tokio::time::timeout(Duration::from_millis(200), mixer.read_exact(&mut row))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row[0], if packed { 1 | compact::FLAG } else { 1 });
            assert_eq!(&row[1..9], &17u64.to_be_bytes());
            for (index, pair) in row[9..].chunks_exact(2).enumerate() {
                assert_eq!(
                    pair,
                    pcm[if packed { index * 2 } else { index }].to_le_bytes()
                );
            }
            drop(mixer);
            let _ = task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn recovered_seat_sends_only_fresh_input_before_first_mix() {
        use super::super::{Connection, Format, SAMPLES, channels};
        for action in ["send", "mute", "reassign", "closed", "mix_first"] {
            let (socket, mut mixer) = tokio::io::duplex(4096);
            let seat = Groups::default().open(
                ("target".into(), 1, Format::Phone),
                17,
                Box::new(socket),
                Monitor::Adaptive,
            );
            let (mut member, stream) = channels(17, false, Default::default());
            let port = Arc::new(Port::default());
            port.frames.store(1, Relaxed);
            member.capture(Some([99; SAMPLES]), &[0; SAMPLES]);
            let owner = port.clone();
            let task =
                tokio::spawn(async move { stream.run(Connection::Group(seat), &owner, 2).await });
            assert_eq!(member.output.recv().await.unwrap().kind, MixKind::Capture);
            match action {
                "mute" => port.set_muted(true),
                "reassign" => port.generation.store(3, Relaxed),
                "closed" => port.closed.store(true, Relaxed),
                _ => {}
            }
            if action != "mix_first" {
                member.capture(Some([123; SAMPLES]), &[0; SAMPLES]);
            }
            let read = |ms| Instant::now() + Duration::from_millis(ms);
            if action == "send" {
                let mut row = [0; 1 + LANE];
                timeout_at(read(200), mixer.read_exact(&mut row))
                    .await
                    .expect("missed first tick")
                    .unwrap();
                assert_eq!(row[0], 1);
                assert_eq!(&row[1..9], &17u64.to_be_bytes());
                assert_eq!(&row[9..11], &123i16.to_le_bytes());
                assert_eq!(member.output.recv().await.unwrap().kind, MixKind::Capture);
                member.capture(Some([124; SAMPLES]), &[0; SAMPLES]);
            }
            assert!(timeout_at(read(10), mixer.read_u8()).await.is_err());
            if matches!(action, "send" | "mix_first") {
                let mut row = [0; 1 + LANE];
                row[0] = 1;
                row[1..9].copy_from_slice(&17u64.to_be_bytes());
                mixer.write_all(&row).await.unwrap();
                timeout_at(read(200), mixer.read_exact(&mut row))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    &row[9..11],
                    &(if action == "send" { 124i16 } else { 0 }).to_le_bytes()
                );
                assert_eq!(member.output.recv().await.unwrap().kind, MixKind::Duplex);
            }
            drop(mixer);
            let _ = task.await.unwrap();
        }
    }

    #[test]
    fn standby_keeps_two_clocked_frames_in_order_and_never_replays() {
        let mut room = Room::default();
        let mut reservation = room.reserve(1);
        let port = Arc::new(Port::default());
        let (mut member, stream) = super::super::channels(1, false, Default::default());
        let _ready = reservation.prime(&port, None).unwrap();
        let Seat::Waiting(waiting) = room.seats.get_mut(&1).unwrap() else {
            unreachable!()
        };
        let mut row = [0; LANE - 8];
        let mut speak = |value| {
            member.capture(
                Some([value; super::super::SAMPLES]),
                &[0; super::super::SAMPLES],
            );
            stream.exchange(&port, &mut [0; LANE - 8]);
        };
        // Two real exchanges can straddle one late standby tick.
        speak(101);
        speak(202);
        let now = Instant::now();
        assert!(waiting.forward(&mut row, now, None));
        assert_eq!(row[0], 101);
        assert!(waiting.forward(&mut row, now + MIX_PERIOD, None));
        assert_eq!(row[0], 202);
        assert!(!waiting.forward(&mut row, now + MIX_PERIOD * 2, None));
        // Drop the oldest frame on overflow, and discard the rest on a stall.
        speak(3);
        speak(4);
        speak(5);
        let now = Instant::now();
        assert!(waiting.forward(&mut row, now, None));
        assert_eq!(row[0], 4);
        assert!(!waiting.forward(&mut row, now + MIX_PERIOD * 3, None));
    }

    #[test]
    fn mute_and_close_invalidate_captured_audio_before_standby_reads() {
        let mut room = Room::default();
        let mut reservation = room.reserve(1);
        let port = Arc::new(Port::default());
        let (mut member, stream) = super::super::channels(1, false, Default::default());
        let _ready = reservation.prime(&port, None).unwrap();
        let Seat::Waiting(waiting) = room.seats.get_mut(&1).unwrap() else {
            unreachable!()
        };
        let mut row = [0; LANE - 8];
        for flag in [&port.muted, &port.closed] {
            member.capture(
                Some([123; super::super::SAMPLES]),
                &[0; super::super::SAMPLES],
            );
            stream.exchange(&port, &mut row);
            flag.store(true, Relaxed);
            assert!(
                !waiting.forward(&mut row, Instant::now(), None) || row.iter().all(|&b| b == 0)
            );
            flag.store(false, Relaxed);
            assert!(!waiting.forward(&mut row, Instant::now(), None));
        }
    }

    #[tokio::test]
    async fn compact_frames_need_explicit_negotiation_and_valid_counts() {
        use super::super::Format;
        for (format, header) in [
            (Format::Phone, 0x81),
            (Format::Stereo, 0x81),
            (Format::AdaptiveStereo, 0x80),
            (Format::AdaptiveStereo, 0xe5),
        ] {
            let mut room = Room {
                format,
                ..Default::default()
            };
            let (mut peer, reader) = tokio::io::duplex(8);
            let mut socket: transport::Connection = Box::new(reader);
            peer.write_u8(header).await.unwrap();
            drop(peer);
            let err = room
                .snapshot(&mut socket, &mut Vec::new())
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "invalid room snapshot header");
        }
    }

    #[tokio::test]
    async fn a_queued_ack_survives_scheduler_delay_but_must_match_the_nonce() {
        for nonce in [42_u64, 43] {
            let (mut peer, reader) = tokio::io::duplex(512);
            let mut socket: transport::Connection = Box::new(reader);
            peer.write_all(&[0, 4]).await.unwrap();
            peer.write_u64(nonce).await.unwrap();
            peer.write_u8(1).await.unwrap();
            peer.write_all(&[0; LANE]).await.unwrap();
            let mut room = Room {
                challenge: Some(Challenge {
                    mirrored: true,
                    nonce: 42,
                    unanswered: None,
                    paced_mixes: 0,
                    sent: Instant::now() - MIRRORED_TIMEOUT,
                    until: Instant::now() - Duration::from_millis(1),
                }),
                ..Room::default()
            };
            let result = room
                .read_mix(&mut socket, &mut Vec::new(), None, PATH_TIMEOUT)
                .await;
            assert_eq!(result.is_ok(), nonce == 42);
            assert_eq!(room.challenge.is_none(), nonce == 42);
            assert_eq!(room.verified.is_some(), nonce == 42);
        }
    }

    #[tokio::test]
    async fn a_primed_seat_closes_the_switch_gap_only_after_binding() {
        for (active_age, standby_age, expected) in [(35, 5, true), (12, 5, false), (60, 31, false)]
        {
            let mut room = Room::default();
            let mut reservation = room.reserve(1);
            let port = Arc::new(Port::default());
            let (mut member, stream) = super::super::channels(1, false, Default::default());
            let ready = reservation.prime(&port, None).unwrap();
            let now = Instant::now();
            port.preview
                .get()
                .unwrap()
                .lock()
                .unwrap()
                .push(now - Duration::from_millis(active_age), &[9; LANE - 8]);
            let Seat::Waiting(waiting) = room.seats.get_mut(&1).unwrap() else {
                unreachable!()
            };
            let mut mix = [0; LANE - 8];
            assert!(waiting.forward(
                &mut mix,
                now - Duration::from_millis(standby_age + 20),
                None
            ));
            assert_eq!(mix[0], 9);
            mix.fill(1);
            assert!(!waiting.forward(&mut mix, now - Duration::from_millis(standby_age), None));
            ready.await.unwrap();
            assert!(member.output.try_recv().is_err());
            let bound = tokio::spawn(reservation.run(stream, port, 1));
            let _binding = (&mut waiting.bind).await.unwrap();
            assert_eq!(
                member.output.try_recv().ok().map(|mix| {
                    assert_eq!(mix.kind, MixKind::Playback);
                    mix.pcm
                }),
                expected.then_some(super::super::Pcm::Phone([257; super::super::SAMPLES]))
            );
            bound.abort();
        }
    }

    #[tokio::test]
    async fn a_stalled_gateway_can_still_receive_other_gateways_on_promotion() {
        let mut room = Room::default();
        let mut reservation = room.reserve(9);
        let port = Arc::new(Port::default());
        let (mut member, stream) = super::super::channels(9, false, Default::default());
        let ready = reservation.prime(&port, None).unwrap();
        let now = Instant::now();
        let sent = now - Duration::from_millis(75);
        port.preview
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .push(sent, &[7; LANE - 8]);
        let Seat::Waiting(waiting) = room.seats.get_mut(&9).unwrap() else {
            unreachable!()
        };
        let mut pcm = [0; LANE - 8];
        assert!(waiting.forward(&mut pcm, sent + Duration::from_millis(10), None));
        for (age, value) in [(45, 1), (25, 2), (5, 3)] {
            pcm.fill(value);
            assert!(!waiting.forward(&mut pcm, now - Duration::from_millis(age), None));
        }
        ready.await.unwrap();
        assert!(member.output.try_recv().is_err());
        let task = tokio::spawn(reservation.run(stream, port, 1));
        let _binding = (&mut waiting.bind).await.unwrap();
        let latest = member.output.try_recv().expect("fresh standby mix");
        assert_eq!(
            latest.pcm,
            super::super::Pcm::Phone([771; super::super::SAMPLES])
        );
        assert_eq!(latest.kind, MixKind::Playback);
        assert!(member.output.try_recv().is_err());
        task.abort();
    }

    #[tokio::test]
    async fn standby_clocks_capture_without_playing_uncommitted_pcm() {
        use super::super::{MixKind, SAMPLES};
        let mut room = Room::default();
        let mut reservation = room.reserve(1);
        let port = Arc::new(Port::default());
        let (mut member, stream) = super::super::channels(1, false, Default::default());
        let ready = reservation.prime(&port, Some(&stream)).unwrap();
        let Seat::Waiting(waiting) = room.seats.get_mut(&1).unwrap() else {
            unreachable!()
        };
        let mut row = [0u8; LANE - 8];
        let now = Instant::now();
        port.preview
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .push(now - Duration::from_millis(55), &row);
        assert!(waiting.forward(&mut row, now - Duration::from_millis(45), None));
        assert!(!waiting.forward(&mut row, now - Duration::from_millis(25), None));
        ready.await.unwrap();
        // The primary relay has exited and withdrawn the readiness flag.
        // A reservation may still take another mix tick before COMMIT.
        assert!(!port.mirrored.load(Relaxed));
        member.capture(Some([909; SAMPLES]), &[0; SAMPLES]);
        row.fill(77);
        assert!(waiting.forward(&mut row, now - Duration::from_millis(5), None));
        assert_eq!(i16::from_le_bytes([row[0], row[1]]), 909);
        let request = member.output.try_recv().unwrap();
        assert_eq!(request.kind, MixKind::Capture);
        assert_eq!(request.pcm.samples(), &[0; SAMPLES]);
        assert!(member.output.try_recv().is_err());
        // The original clock catches up just after the standby. Both
        // engines need the same mic frame and the member advances once.
        member.capture(Some([110; SAMPLES]), &[0; SAMPLES]);
        stream.exchange(&port, &mut row);
        assert_eq!(member.output.try_recv().unwrap().kind, MixKind::Playback);
        assert_eq!(i16::from_le_bytes([row[0], row[1]]), 909);
        assert!(!waiting.forward(&mut row, now, None));
        stream.exchange(&port, &mut row);
        assert_eq!(member.output.try_recv().unwrap().kind, MixKind::Duplex);
        assert_eq!(i16::from_le_bytes([row[0], row[1]]), 110);
        port.set_muted(true);
        assert!(!waiting.forward(&mut row, now + MIX_PERIOD, None));
        assert!(member.output.try_recv().is_err());
    }

    #[test]
    fn stable_non_mirrored_paths_lose_the_short_deadline_on_jitter() {
        let mut room = Room {
            monitor: Monitor::Adaptive,
            ..Room::default()
        };
        for _ in 0..11 {
            room.observe_probe(MIX_PERIOD);
        }
        assert_eq!(room.path_timeout(), RESPONSIVE_TIMEOUT);
        room.observe_probe(MIX_PERIOD);
        let now = Instant::now();
        let p = room.probe(42, now, false);
        assert_eq!(p.until - now, Duration::from_millis(52));
        assert!(!p.expedited());
        room.observe_probe(Duration::from_millis(28));
        assert_eq!(room.path_timeout(), RESPONSIVE_TIMEOUT);
        for _ in 0..11 {
            room.observe_probe(MIX_PERIOD);
        }
        assert_eq!(room.path_timeout(), RESPONSIVE_TIMEOUT);
        room.observe_probe(MIX_PERIOD);
        assert_eq!(room.path_timeout(), Duration::from_millis(52));
        room.observe_probe(Duration::from_millis(41));
        assert_eq!(room.path_timeout(), PATH_TIMEOUT);
        room.monitor = Monitor::Regular;
        for _ in 0..50 {
            room.observe_probe(MIX_PERIOD);
        }
        assert_eq!(room.path_timeout(), PATH_TIMEOUT);
    }

    #[test]
    fn ordinary_failover_requires_prompt_replies_and_never_uses_the_mirror_clock() {
        let mut room = Room {
            monitor: Monitor::Adaptive,
            ..Room::default()
        };
        let now = Instant::now();
        for _ in 0..7 {
            room.observe_probe(MIX_PERIOD);
            assert_eq!(room.path_timeout(), PATH_TIMEOUT);
        }
        room.observe_probe(MIX_PERIOD);
        let p = room.probe(7, now, false);
        assert!(!p.expedited());
        assert!(!p.shared_pause(None, now + RESPONSIVE_TIMEOUT));
        assert_eq!(p.until, now + RESPONSIVE_TIMEOUT);
        room.observe_probe(Duration::from_millis(34));
        assert_eq!(room.path_timeout(), RESPONSIVE_TIMEOUT);
        room.observe_probe(Duration::from_millis(41));
        for _ in 0..7 {
            room.observe_probe(MIX_PERIOD);
            assert_eq!(room.path_timeout(), PATH_TIMEOUT);
        }
        room.observe_probe(MIX_PERIOD);
        assert_eq!(room.path_timeout(), RESPONSIVE_TIMEOUT);
        // No early uplink promotion at 32 ms without a primed mirror.
        room.challenge = Some(room.probe(8, now, false));
        assert!(!room.expired_after_snapshot(now + MIX_PERIOD));
        assert!(!room.expired_after_snapshot(now + MIX_PERIOD * 2));
        assert!(room.expired_after_snapshot(now + RESPONSIVE_TIMEOUT));
        room.monitor = Monitor::Regular;
        assert_eq!(room.path_timeout(), PATH_TIMEOUT);
    }

    #[test]
    fn ordinary_uplink_needs_three_paced_mixes_without_an_echo() {
        let mut room = Room {
            monitor: Monitor::Adaptive,
            ..Room::default()
        };
        let start = Instant::now();
        let tick = |ms| start + Duration::from_millis(ms);
        for rtt in [None, Some(35), Some(41)] {
            if let Some(ms) = rtt {
                for _ in 0..8 {
                    room.observe_probe(Duration::from_millis(ms));
                }
            }
            for times in [
                [20, 40, 60],
                [55, 56, 57],
                [20, 21, 60],
                [10, 30, 49],
                [20, 40, 95],
            ] {
                room.challenge = Some(room.probe(7, start, false));
                assert!(!room.expired_after_snapshot(tick(times[0])));
                assert!(!room.expired_after_snapshot(tick(times[1])));
                assert_eq!(
                    room.expired_after_snapshot(tick(times[2])),
                    rtt == Some(35) && times == [20, 40, 60],
                    "rtt={rtt:?} mixes={times:?}"
                );
            }
        }
    }

    #[test]
    fn transient_path_jitter_backs_off_without_losing_the_fast_path_after_recovery() {
        let mut room = Room::default();
        let now = Instant::now();
        for _ in 0..50 {
            room.observe_probe(MIX_PERIOD);
        }
        room.observe_probe(Duration::from_millis(41));
        assert!(room.probe(1, now, true).until >= now + Duration::from_millis(80));
        assert_eq!(room.probe(2, now, false).until, now + PATH_TIMEOUT);
        for _ in 0..50 {
            room.observe_probe(MIX_PERIOD);
        }
        assert_eq!(room.probe(3, now, true).until, now + MIRRORED_TIMEOUT);
    }

    #[test]
    fn early_expiry_requires_two_unacknowledged_mixes_on_a_prompt_mirrored_path() {
        let mut room = Room::default();
        let start = Instant::now();
        let tick = |ms| start + Duration::from_millis(ms);
        assert_eq!(room.probe(0, start, true).until, tick(65));
        for _ in 0..50 {
            room.observe_probe(Duration::from_millis(20));
        }
        room.challenge = Some(room.probe(1, start, true));
        assert_eq!(room.challenge.unwrap().until, tick(45));
        assert!(!room.expired_after_snapshot(tick(21)));
        assert!(room.expired_after_snapshot(tick(41)));
        room.challenge = Some(room.probe(2, start, true));
        assert!(!room.expired_after_snapshot(tick(15)));
        assert!(!room.expired_after_snapshot(tick(30)));
        room.challenge = Some(room.probe(3, start, false));
        assert!(!room.expired_after_snapshot(tick(20)));
        assert!(!room.expired_after_snapshot(tick(40)));
        assert_eq!(room.challenge.unwrap().until, tick(320));
        room.observe_probe(Duration::from_millis(27));
        room.challenge = Some(room.probe(4, start, true));
        assert!(!room.expired_after_snapshot(tick(20)));
        assert!(!room.expired_after_snapshot(tick(40)));
        assert!(room.expired_after_snapshot(tick(45)));
    }

    #[test]
    fn timeout_diagnostics_keep_probe_and_audio_progress_separate() {
        let now = Instant::now();
        let mut room = Room::default();
        let idle = room.timeout_details(now, 1234);
        assert_eq!(idle["role"], "joining");
        assert_eq!(idle["gatewayTimeout"], "read");
        assert!(idle["lastMixAgeUs"].is_null());
        assert!(idle["pendingProbeUs"].is_null());
        room.last_snapshot = Some(now - Duration::from_millis(7));
        room.challenge = Some(room.probe(77, now - Duration::from_millis(46), true));
        room.probe_expired = true;
        let probe = room.timeout_details(now, 2345);
        assert_eq!(probe["gatewayTimeout"], "probe");
        assert_eq!(probe["endMs"], 2345);
        assert_eq!(probe["lastMixAgeUs"], 7_000);
        assert_eq!(probe["pendingProbeUs"], 46_000);
        assert_eq!(probe["mirrored"], true);
        room.probe_expired = false;
        room.writing = true;
        assert_eq!(room.timeout_details(now, 2345)["gatewayTimeout"], "write");
    }

    #[test]
    fn late_first_mix_gets_one_full_tick_to_drain_a_delayed_echo() {
        let mut room = Room::default();
        let start = Instant::now();
        for _ in 0..50 {
            room.observe_probe(MIX_PERIOD);
        }
        room.challenge = Some(room.probe(9, start, true));
        let late = start + Duration::from_millis(36);
        assert!(!room.expired_after_snapshot(late));
        let deadline = room.challenge.unwrap().until;
        assert_eq!(deadline, late + MIX_PERIOD);
        assert!(!room.expired_after_snapshot(late + Duration::from_millis(2)));
        assert_eq!(room.challenge.unwrap().until, deadline);
        assert!(room.expired_after_snapshot(deadline));
    }

    #[test]
    fn compressed_snapshots_leave_time_to_drain_a_queued_ack() {
        let mut room = Room::default();
        let start = Instant::now();
        let tick = |ms| start + Duration::from_millis(ms);
        for _ in 0..50 {
            room.observe_probe(MIX_PERIOD);
        }
        room.challenge = Some(room.probe(1, start, true));
        assert!(!room.expired_after_snapshot(tick(38)));
        assert!(!room.expired_after_snapshot(tick(39)));
        assert!(room.expired_after_snapshot(tick(59)));
        room.challenge = Some(room.probe(2, start, true));
        assert!(!room.expired_after_snapshot(tick(48)));
        assert!(!room.expired_after_snapshot(tick(49)));
        assert!(room.expired_after_snapshot(tick(68)));
        room.challenge = Some(room.probe(3, start, false));
        assert!(room.expired_after_snapshot(tick(320)));
    }

    fn verified_mix(clock: &StandbyClock, now: Instant) {
        clock.lock().unwrap().record(now, Some(now - MIX_PERIOD));
    }

    #[test]
    fn a_single_late_mirror_does_not_delay_the_entire_promotion() {
        let mut room = Room::default();
        let start = Instant::now();
        let clock = StandbyClock::default();
        for _ in 0..50 {
            room.observe_probe(MIX_PERIOD);
        }
        room.challenge = Some(room.probe(1, start, true));
        let stale = start + Duration::from_millis(40);
        room.check_progress(Some(&clock), stale);
        assert!(!room.expired_after_snapshot(stale));
        verified_mix(&clock, stale);
        verified_mix(&clock, stale + MIX_PERIOD);
        let now = stale + MIX_PERIOD;
        room.check_progress(Some(&clock), now);
        assert!(room.expired_after_snapshot(now));
    }

    #[test]
    fn steady_standby_downlink_alone_does_not_prove_a_working_uplink() {
        let sent = Instant::now();
        let mut room = Room::default();
        for _ in 0..50 {
            room.observe_probe(MIX_PERIOD);
        }
        let clock = StandbyClock::default();
        room.challenge = Some(room.probe(7, sent, true));
        for i in 1..=16 {
            let now = sent + i * MIX_PERIOD;
            clock.lock().unwrap().record(now, None);
            room.check_progress(Some(&clock), now);
            assert_eq!(room.expired_after_snapshot(now), i == 16);
        }
    }

    #[test]
    fn stale_echo_cannot_revalidate_a_standby_after_a_backlog() {
        let sent = Instant::now();
        let probe = Room::default().probe(1, sent, true);
        let clock = StandbyClock::default();
        let tick = |ms| sent + Duration::from_millis(ms);
        for ms in [60, 80] {
            clock.lock().unwrap().record(tick(ms), Some(sent));
        }
        assert!(probe.shared_pause(Some(&clock), tick(80)));
        clock.lock().unwrap().record(tick(100), Some(tick(80)));
        assert!(!probe.shared_pause(Some(&clock), tick(100)));
    }

    #[test]
    fn a_late_burst_on_both_links_is_not_a_healthy_backup_clock() {
        let sent = Instant::now();
        let challenge = Room::default().probe(77, sent, true);
        let clock = StandbyClock::default();
        let tick = |ms| sent + Duration::from_millis(ms);
        for ms in [0, 60, 61] {
            verified_mix(&clock, tick(ms));
            assert!(challenge.shared_pause(Some(&clock), tick(ms)));
        }
        verified_mix(&clock, tick(81));
        assert!(!challenge.shared_pause(Some(&clock), tick(82)));
        assert!(challenge.shared_pause(Some(&clock), tick(110)));
    }

    #[tokio::test]
    async fn first_unanswered_mix_can_be_followed_by_a_late_echo_on_the_next_tick() {
        // At 45 ms the first mix is 22 ms old. The next TLS record can
        // already be in flight, with its probe echo ahead of the PCM.
        for second_mix in [false, true] {
            let (mut peer, reader) = tokio::io::duplex(1024);
            let mut socket: transport::Connection = Box::new(reader);
            let mut room = Room::default();
            for _ in 0..12 {
                room.observe_probe(MIX_PERIOD);
            }
            let now = Instant::now();
            let sent = now - MIRRORED_TIMEOUT;
            room.challenge = Some(room.probe(7, sent, true));
            let first = sent + Duration::from_millis(23);
            room.last_snapshot = Some(first);
            assert!(!room.expired_after_snapshot(first));
            if second_mix {
                let second = sent + MIX_PERIOD * 2;
                room.last_snapshot = Some(second);
                assert!(!room.expired_after_snapshot(second));
            }
            let clock = StandbyClock::default();
            verified_mix(&clock, now - MIX_PERIOD);
            verified_mix(&clock, now);
            peer.write_all(&[0, 4]).await.unwrap();
            let send = async {
                tokio::time::sleep(Duration::from_millis(4)).await;
                peer.write_u64(7).await.unwrap();
                peer.write_u8(1).await.unwrap();
                peer.write_all(&[38; LANE]).await.unwrap();
            };
            let mut input = Vec::new();
            let (mix, ()) = tokio::join!(
                biased;
                room.read_mix(&mut socket, &mut input, Some(&clock), PATH_TIMEOUT),
                send
            );
            if second_mix {
                assert_eq!(mix.unwrap_err().kind(), io::ErrorKind::TimedOut);
            } else {
                mix.unwrap();
                assert_eq!(input, [38; LANE]);
                assert!(room.challenge.is_none());
            }
        }
    }

    #[tokio::test]
    async fn one_late_return_tick_can_complete_without_promoting_a_healthy_room() {
        let (mut peer, reader) = tokio::io::duplex(1024);
        let mut socket: transport::Connection = Box::new(reader);
        let mut room = Room::default();
        for _ in 0..50 {
            room.observe_probe(MIX_PERIOD);
        }
        let now = Instant::now();
        room.challenge = Some(room.probe(7, now - MIRRORED_TIMEOUT, true));
        let clock = StandbyClock::default();
        verified_mix(&clock, now - MIX_PERIOD);
        verified_mix(&clock, now);
        let send = async {
            tokio::time::sleep(Duration::from_millis(3)).await;
            peer.write_all(&[0, 4]).await.unwrap();
            peer.write_u64(7).await.unwrap();
            peer.write_u8(1).await.unwrap();
            peer.write_all(&[38; LANE]).await.unwrap();
        };
        let mut input = Vec::new();
        let (mix, ()) = tokio::join!(
            biased;
            room.read_mix(&mut socket, &mut input, Some(&clock), PATH_TIMEOUT),
            send
        );
        mix.unwrap();
        assert_eq!(input, [38; LANE]);
        assert!(room.challenge.is_none());
    }

    #[tokio::test]
    async fn verified_probe_just_before_timeout_allows_the_next_partial_mix() {
        for ack in [true, false] {
            let (mut peer, reader) = tokio::io::duplex(1024);
            let mut socket: transport::Connection = Box::new(reader);
            let mut room = Room::default();
            if ack {
                peer.write_all(&[0, 4]).await.unwrap();
                peer.write_u64(9).await.unwrap();
            }
            peer.write_all(&[1, 17]).await.unwrap();
            let now = Instant::now();
            room.challenge = Some(room.probe(9, now - MIRRORED_TIMEOUT - MIX_PERIOD, true));
            let clock = StandbyClock::default();
            verified_mix(&clock, now - MIX_PERIOD);
            verified_mix(&clock, now);
            let rest = async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                peer.write_all(&[26; LANE - 1]).await.unwrap();
            };
            let mut input = Vec::new();
            let (mix, ()) = tokio::join!(
                biased;
                room.read_mix(&mut socket, &mut input, Some(&clock), PATH_TIMEOUT),
                rest
            );
            if ack {
                mix.unwrap();
                assert_eq!(&input[..2], &[17, 26]);
                assert_eq!(input.len(), LANE);
                assert!(room.challenge.is_none());
            } else {
                assert_eq!(mix.unwrap_err().kind(), io::ErrorKind::TimedOut);
            }
        }
    }

    #[tokio::test]
    async fn shared_pause_preserves_partial_snapshot_instead_of_changing_routes() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut socket: transport::Connection = Box::new(reader);
        let mut input = vec![];
        let mut room = Room::default();
        for _ in 0..4 {
            room.observe_probe(MIX_PERIOD);
        }
        let sent = Instant::now() - MIRRORED_TIMEOUT;
        let probe = room.probe(1, sent, true);
        room.challenge = Some(probe);
        let clock = StandbyClock::default();
        verified_mix(&clock, sent);
        writer.write_all(&[1, 17]).await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            writer.write_all(&[26; LANE - 1]).await.unwrap();
        });
        guard_io(
            room.snapshot(&mut socket, &mut input),
            Some(probe),
            Some(&clock),
            PATH_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(input.len(), LANE);
        assert_eq!(&input[..2], &[17, 26]);
        room.check_progress(Some(&clock), Instant::now());
        assert!(!room.expired_after_snapshot(Instant::now()));
        let retry = room.challenge.unwrap().until;
        assert!(retry > sent + MIRRORED_TIMEOUT && retry < sent + PATH_TIMEOUT);
        let now = Instant::now();
        verified_mix(&clock, now - MIX_PERIOD);
        verified_mix(&clock, now);
        let err = guard_io(
            std::future::pending::<io::Result<()>>(),
            Some(probe),
            Some(&clock),
            PATH_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
}
