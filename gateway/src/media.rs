//! RTM1 and grouped RTM2–4 adapters. The engine owns the audio clock.
mod capacity;
pub(crate) use capacity::HOLD_BATCH;
pub(crate) const HOLD_PIPELINES: usize = 4;
pub(crate) const PROMOTION_LANES: usize = 2;
mod group;
pub(crate) use group::hold::GroupHold;
pub(crate) mod output;
mod registry;
mod transport;
pub(crate) use transport::Connection as MediaSocket;
pub mod voice;
use std::sync::{Arc, Mutex, OnceLock};
use std::{
    env, io,
    sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
    time::timeout,
};
// A failed group socket wakes all its local seats together. They can reuse
// the same committed route, while keeping independent media reservations.
pub type Promotion = Arc<tokio::sync::OnceCell<(i64, String)>>;

pub enum Connection {
    Single(transport::Connection),
    Group(group::Reservation),
}
use transport::Security;

pub const SAMPLES: usize = 160;
pub type Frame = [i16; SAMPLES];
pub const STEREO: usize = 960 * 2;
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug)]
pub enum Format {
    #[default]
    Phone,
    Stereo,
    AdaptiveStereo,
}
impl Format {
    fn lane(self) -> usize {
        8 + 2 * match self {
            Self::Phone => SAMPLES,
            Self::Stereo | Self::AdaptiveStereo => STEREO,
        }
    }
}

// Full-band PCM changes hands between mixer and endpoint workers twice
// per tick. Recycle the block on the thread that finishes using it. No
// lock, no cross-thread freelist and no wait when the cache is empty.
const MAX_SPARE_BLOCKS: usize = 32;
thread_local! {
    static STEREO_BUFFERS: std::cell::RefCell<Vec<Box<[i16]>>> = const {
        std::cell::RefCell::new(Vec::new())
    };
}

#[derive(Debug, PartialEq)]
pub struct StereoBlock(Box<[i16]>);

impl StereoBlock {
    // Never expose the previous call's samples. Every checkout, including
    // digital silence, initializes the complete fixed-size buffer.
    fn new(fill: impl FnOnce(&mut [i16])) -> Self {
        let mut data = STEREO_BUFFERS
            .with_borrow_mut(Vec::pop)
            .unwrap_or_else(|| vec![0; STEREO].into_boxed_slice());
        fill(&mut data);
        Self(data)
    }
}
impl Drop for StereoBlock {
    fn drop(&mut self) {
        // A task can be destroyed while its runtime thread is exiting.
        let _ = STEREO_BUFFERS.try_with(|buffers| {
            let mut buffers = buffers.borrow_mut();
            if buffers.len() < MAX_SPARE_BLOCKS {
                buffers.push(std::mem::take(&mut self.0));
            }
        });
    }
}

// Keep the telephone hot path inline and the large interleaved frame off
// the task stack. One seat never switches format during its lifetime.
#[derive(Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Pcm {
    Phone(Frame),
    Stereo(StereoBlock),
}
impl Pcm {
    pub fn from_slice(pcm: &[i16]) -> Self {
        if let Ok(frame) = pcm.try_into() {
            return Self::Phone(frame);
        }
        Self::Stereo(StereoBlock::new(|dst| dst.copy_from_slice(pcm)))
    }
    fn decode(bytes: &[u8]) -> Self {
        if bytes.len() == SAMPLES * 2 {
            return Self::Phone(std::array::from_fn(|i| {
                i16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]])
            }));
        }
        let bytes: &[u8; STEREO * 2] = bytes.try_into().expect("stereo frame");
        Self::Stereo(StereoBlock::new(|dst| {
            for (out, pair) in dst.iter_mut().zip(bytes.chunks_exact(2)) {
                *out = i16::from_le_bytes([pair[0], pair[1]]);
            }
        }))
    }
    pub fn samples(&self) -> &[i16] {
        match self {
            Self::Phone(f) => f,
            Self::Stereo(f) => &f.0,
        }
    }
}

pub struct Engine {
    pub(crate) hot: bool,
    pub opus_format: Format,
    pub filters: voice::Options,
    // Only the first RTM2 open for a room needs serialization. On re-arm
    // many members can make that first attempt at the same time.
    opening: [tokio::sync::Mutex<()>; 32],
    pair: Vec<String>,
    holds: [[capacity::HoldLane; HOLD_PIPELINES * PROMOTION_LANES]; 2],
    registry: registry::Registry,
    token: String,
    security: Option<Security>,
    groups: Option<group::Groups>,
}
impl Engine {
    pub fn from_env() -> io::Result<Self> {
        let token = env::var("MEDIA_TOKEN").unwrap_or_default();
        let addresses: Vec<_> = env::var("MEDIA_ADDR")
            .unwrap_or_else(|_| "127.0.0.1:9700".into())
            .split(',')
            .map(|s| s.trim().to_string())
            .collect();
        if token.trim().is_empty() || token.len() > 255 || addresses.iter().any(String::is_empty) {
            return Err(io::Error::other(
                "set MEDIA_TOKEN (1..255 bytes) and MEDIA_ADDR",
            ));
        }
        let hot = match env::var("MEDIA_HOT_STANDBY").as_deref() {
            Ok("1") => true,
            Ok("0") | Err(env::VarError::NotPresent) => false,
            _ => return Err(io::Error::other("MEDIA_HOT_STANDBY must be 0 or 1")),
        };
        let protocol = env::var("MEDIA_PROTOCOL");
        let engine = Self {
            filters: voice::Options::parse(&env::var("RTP_AUDIO_FILTERS").unwrap_or_default())?,
            opus_format: match protocol.as_deref() {
                Ok("rtm1" | "rtm2") => Format::Phone,
                Ok("rtm3") | Err(env::VarError::NotPresent) => Format::Stereo,
                Ok("rtm4") => Format::AdaptiveStereo,
                _ => {
                    return Err(io::Error::other(
                        "MEDIA_PROTOCOL must be rtm1, rtm2, rtm3 or rtm4",
                    ));
                }
            },
            hot,
            opening: Default::default(),
            holds: Default::default(),
            registry: registry::Registry::new(&addresses, hot)?,
            pair: if hot { addresses } else { Vec::new() },
            token,
            security: Security::load()?,
            groups: (!matches!(protocol.as_deref(), Ok("rtm1"))).then(group::Groups::default),
        };
        if hot
            && (engine.groups.is_none()
                || engine.pair.len() != 2
                || engine.pair[0] == engine.pair[1])
        {
            return Err(io::Error::other(
                "MEDIA_HOT_STANDBY requires two distinct grouped nodes",
            ));
        }
        Ok(engine)
    }

    pub fn standby(&self, active: &str) -> Option<&str> {
        if !self.hot {
            return None;
        }
        self.pair
            .iter()
            .find(|a| a.as_str() != active)
            .map(String::as_str)
    }

    // Only dial locally configured hosts. A database value must never redirect
    // the shared engine credential to an arbitrary address.
    pub async fn connect(
        self: &Arc<Self>,
        room: u16,
        id: u64,
        address: Option<&str>,
        move_off: bool,
        needed: usize,
        format: Format,
    ) -> io::Result<(Connection, String)> {
        let pool = self.pool();
        let count = pool.nodes.len();
        let first = match address {
            None => usize::from(room) % count,
            Some(value) => pool
                .nodes
                .iter()
                .position(|a| a.address == value)
                .ok_or_else(|| {
                    io::Error::other("assigned media endpoint missing from MEDIA_ADDR")
                })?,
        };
        let start = first + usize::from(move_off);
        let mut order = if address.is_some() && !move_off {
            vec![first]
        } else {
            (0..count).map(|i| (start + i) % count).collect()
        };
        // A replica already occupies capacity on the paired node. RTMR
        // checks the missing seats, while a load snapshot counts all seats.
        if !self.hot || !move_off {
            if address.is_none() || move_off {
                order.retain(|&i| !pool.draining.contains(&pool.nodes[i].address));
            }
            self.rank(&pool, &mut order, needed, move_off.then_some(first))
                .await;
        }
        let mut last = io::Error::other("no media node with enough seats");
        for index in order {
            let addr = &pool.nodes[index].address;
            let admission = async {
                if self.groups.is_some() && needed > 1 && (!move_off || index != first) {
                    self.reserve(addr, room, needed as u64).await?;
                }
                self.handshake(addr, room, id, format).await
            };
            match admission.await {
                Ok(socket) => {
                    self.record_admission(&pool, index);
                    return Ok((socket, addr.clone()));
                }
                // A full room or invalid token cannot be bypassed by changing nodes.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::PermissionDenied
                            | io::ErrorKind::AlreadyExists
                            | io::ErrorKind::InvalidData
                    ) =>
                {
                    return Err(e);
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }
    pub async fn listen_room(
        &self,
        address: &str,
        room: u16,
        key: &str,
    ) -> io::Result<MediaSocket> {
        if !self.pool().nodes.iter().any(|a| a.address == address)
            || key == self.token
            || key.is_empty()
            || key.len() > 255
        {
            return Err(io::Error::other("invalid recording target or token"));
        }
        timeout(
            Duration::from_secs(2),
            self.open_with(address, b"RTMA", room, 0, key),
        )
        .await?
    }
    async fn open(
        &self,
        address: &str,
        magic: &[u8; 4],
        room: u16,
        id: u64,
    ) -> io::Result<MediaSocket> {
        self.open_with(address, magic, room, id, &self.token).await
    }
    async fn open_with(
        &self,
        address: &str,
        magic: &[u8; 4],
        room: u16,
        id: u64,
        key: &str,
    ) -> io::Result<transport::Connection> {
        let stream = TcpStream::connect(address).await?;
        stream.set_nodelay(true)?;
        let mut stream: transport::Connection = match &self.security {
            Some(profile) => profile.connect(address, stream).await?,
            None => Box::new(stream),
        };
        let mut request = Vec::with_capacity(15 + key.len());
        request.extend_from_slice(magic);
        request.extend_from_slice(&room.to_be_bytes());
        request.extend_from_slice(&id.to_be_bytes());
        request.push(key.len() as u8);
        request.extend_from_slice(key.as_bytes());
        stream.write_all(&request).await?;
        status(stream.read_u8().await?)?;
        Ok(stream)
    }
    async fn handshake(
        &self,
        address: &str,
        room: u16,
        id: u64,
        format: Format,
    ) -> io::Result<Connection> {
        timeout(Duration::from_millis(700), async {
            let key = (address.to_owned(), room, format);
            if let Some(groups) = &self.groups
                && let Some(join) = groups.existing(&key, id).await
            {
                return join.map(Connection::Group);
            }
            let _opening = if self.hot {
                let guard = self.opening[usize::from(room) % self.opening.len()]
                    .lock()
                    .await;
                if let Some(groups) = &self.groups
                    && groups.contains(&key)
                {
                    // A concurrent first open succeeded. Release the stripe
                    // before awaiting admission so other seats can batch.
                    drop(guard);
                    return groups
                        .existing(&key, id)
                        .await
                        .ok_or(io::ErrorKind::ConnectionAborted)?
                        .map(Connection::Group);
                }
                Some(guard)
            } else {
                None
            };
            let magic = match format {
                Format::AdaptiveStereo => b"RTM4",
                Format::Stereo => b"RTM3",
                Format::Phone if self.groups.is_some() => b"RTM2",
                Format::Phone => b"RTM1",
            };
            if self.hot
                && let Some(groups) = &self.groups
            {
                let mut extended = *magic;
                extended[3] |= group::hold::FLAG;
                match self.open(address, &extended, room, id).await {
                    Ok(stream) => {
                        return Ok(Connection::Group(groups.open(
                            key,
                            id,
                            stream,
                            group::Monitor::WithHolds,
                        )));
                    }
                    // Old mixers reject the extended hello before admission.
                    // Retry with the same security policy and token.
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
                    Err(e) => return Err(e),
                }
            }
            let stream = self.open(address, magic, room, id).await?;
            Ok(match &self.groups {
                None => Connection::Single(stream),
                Some(groups) => Connection::Group(groups.open(
                    key,
                    id,
                    stream,
                    if self.hot {
                        group::Monitor::Regular
                    } else if self.pool().nodes.len() > 1 {
                        group::Monitor::Adaptive
                    } else if self.dynamic() {
                        group::Monitor::Regular
                    } else {
                        group::Monitor::Off
                    },
                )),
            })
        })
        .await?
    }
}

fn status(code: u8) -> io::Result<()> {
    match code {
        0 => Ok(()),
        1 => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "media token rejected",
        )),
        2 => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "duplicate member or full media room",
        )),
        3 => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "media engine at capacity",
        )),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid media response",
        )),
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MixKind {
    Duplex,
    Playback, // A cached mix must not advance the microphone twice.
    Capture,  // The standby can clock input but cannot play before COMMIT.
}
pub struct Mix<T = Pcm> {
    pub pcm: T,
    pub kind: MixKind,
    // Gateway monotonic microseconds, zero when no mixer timing applies.
    pub queued_at: u64,
}

pub struct Member {
    pub id: u64,
    pub initially_muted: bool,
    input: mpsc::Sender<(Pcm, u32)>,
    voice: Box<voice::Voice>,
    pub output: output::Receiver,
}
#[derive(Clone)]
pub struct Stream {
    input: Arc<Mutex<mpsc::Receiver<(Pcm, u32)>>>,
    output: output::Sender,
}
pub fn channels(id: u64, initially_muted: bool, filters: voice::Options) -> (Member, Stream) {
    let (tx, input) = mpsc::channel(4);
    let (output, rx) = output::channel();
    (
        Member {
            id,
            initially_muted,
            input: tx,
            voice: Box::new(voice::Voice::new(filters)),
            output: rx,
        },
        Stream {
            input: Arc::new(Mutex::new(input)),
            output,
        },
    )
}

impl Member {
    pub fn reset_capture(&mut self) {
        self.voice.reset();
    }

    pub fn capture<const N: usize>(&mut self, pcm: Option<[i16; N]>, playback: &[i16; N]) {
        let mut frame = pcm.unwrap_or([0; N]);
        let level = self.voice.process(&mut frame, playback);
        // Drain the denoiser's half-frame on the first missing packet.
        if (pcm.is_some() || frame.iter().any(|x| *x != 0))
            && let Ok(slot) = self.input.try_reserve()
        {
            slot.send((Pcm::from_slice(&frame), level));
        }
    }
}

pub struct Assignment {
    pub generation: i64,
    pub address: String,
    pub socket: Option<Connection>,
}

#[derive(Default)]
pub struct Port {
    pub format: Format,
    pub next: Mutex<Option<Assignment>>,
    pub mirrored: AtomicBool,
    pub changed: tokio::sync::Notify,
    // Allocated only for mirrored seats and planned moves.
    preview: OnceLock<Mutex<group::Captures>>,
    pub standby_clock: OnceLock<group::StandbyClock>,
    pub room: u16,
    pub generation: AtomicI64,
    pub muted: AtomicBool,
    pub closed: AtomicBool,
    pub frames: AtomicU64,
    pub level: std::sync::atomic::AtomicU32,
    pub drops: AtomicU64,
    last_mix: AtomicU64,
    pub(crate) recovery: OnceLock<crate::telemetry::timing::Recovery>,
}
impl Port {
    pub fn new(room: u16, format: Format, muted: bool) -> Self {
        Self {
            room,
            format,
            muted: AtomicBool::new(muted),
            ..Default::default()
        }
    }

    pub fn set_muted(&self, muted: bool) {
        if self.muted.swap(muted, Relaxed) != muted
            && let Some(captures) = self.preview.get()
        {
            captures.lock().unwrap().clear();
        }
    }

    pub fn assign(&self, generation: i64) {
        if self.generation.fetch_max(generation, Relaxed) < generation {
            self.changed.notify_one();
        }
    }

    // A committed route can arrive while the old connection is still
    // waiting for its next snapshot. The generation filters stale wakeups.
    pub async fn reassigned(&self, generation: i64) {
        while self.generation.load(Relaxed) <= generation {
            self.changed.notified().await;
        }
    }
}

impl Stream {
    pub fn closed(&self) -> bool {
        self.output.is_closed()
    }
    pub async fn run(
        &self,
        socket: Connection,
        port: &Arc<Port>,
        generation: i64,
    ) -> io::Result<()> {
        // Discard speech captured while the previous transport was unavailable.
        if !matches!(&socket,Connection::Group(reservation) if reservation.primed()) {
            while self.input.lock().unwrap().try_recv().is_ok() {}
            // A previously active seat has already missed a clock tick.
            // Ask for fresh microphone input while the new mixer prepares
            // its first return. Never expose a stale capture or play zeros.
            if port.frames.load(Relaxed) > 0
                && !port.closed.load(Relaxed)
                && !port.muted.load(Relaxed)
                && port.generation.load(Relaxed) <= generation
            {
                self.request_capture(port);
            }
        }
        let mut socket = match socket {
            Connection::Single(socket) => socket,
            Connection::Group(reservation) => {
                return reservation
                    .run(self.clone(), port.clone(), generation)
                    .await;
            }
        };
        let mut bytes = [0u8; SAMPLES * 2];
        while !port.closed.load(Relaxed) {
            tokio::select! {
                _= self.output.closed()=> break,
                read=timeout(Duration::from_secs(3),socket.read_exact(&mut bytes))=>{read??;}
            }
            if port.closed.load(Relaxed) {
                break;
            }
            if port.generation.load(Relaxed) > generation {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "room reassigned",
                ));
            }
            self.exchange(port, &mut bytes);
            timeout(Duration::from_millis(500), socket.write_all(&bytes)).await??;
        }
        Ok(())
    }
    fn request_capture(&self, port: &Port) {
        self.deliver(
            port,
            &[0; 2 * STEREO][..port.format.lane() - 8],
            MixKind::Capture,
        );
    }
    fn deliver(&self, port: &Port, bytes: &[u8], kind: MixKind) {
        let pcm = Pcm::decode(bytes);
        let queued_at = if kind != MixKind::Capture
            && let Some(timing) = crate::telemetry::timing::active()
        {
            timing.mix(&port.last_mix, port.recovery.get())
        } else {
            0
        };
        if !self.output.push(Mix {
            pcm,
            kind,
            queued_at,
        }) {
            port.drops.fetch_add(1, Relaxed);
        }
    }
    fn exchange(&self, port: &Port, bytes: &mut [u8]) {
        if let Some(preview) = port.preview.get() {
            let mut captures = preview.lock().unwrap();
            let now = tokio::time::Instant::now();
            if let Some(recent) = captures.catch_up(now) {
                self.deliver(port, bytes, MixKind::Playback);
                bytes.copy_from_slice(recent);
                if port.muted.load(Relaxed) {
                    bytes.fill(0);
                }
                return;
            }
            self.deliver(port, bytes, MixKind::Duplex);
            self.read_input(port, bytes);
            captures.push(now, bytes);
        } else {
            self.deliver(port, bytes, MixKind::Duplex);
            self.read_input(port, bytes);
        }
    }
    fn read_input(&self, port: &Port, bytes: &mut [u8]) {
        let input = self.input.lock().unwrap().try_recv().ok();
        Self::encode_input(port, bytes, input);
    }
    fn encode_input(port: &Port, bytes: &mut [u8], input: Option<(Pcm, u32)>) {
        let mut written = 0;
        if let Some((input, level)) = input {
            port.frames.fetch_add(1, Relaxed);
            if !port.muted.load(Relaxed) {
                port.level.fetch_max(level, Relaxed);
                written = (2 * input.samples().len()).min(bytes.len());
                for (pair, sample) in bytes.chunks_exact_mut(2).zip(input.samples()) {
                    pair.copy_from_slice(&sample.to_le_bytes());
                }
            }
        }
        bytes[written..].fill(0);
        if port.muted.load(Relaxed) {
            bytes.fill(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_frames_reuse_bounded_storage_and_overwrite_every_sample() {
        // Both directions put ownership into the channel. Leased blocks
        // must remain distinct while queued, then be reusable after drop.
        let old = Pcm::from_slice(&[123; STEREO]);
        let first = old.samples().as_ptr();
        let held = Pcm::from_slice(&[456; STEREO]);
        assert_ne!(held.samples().as_ptr(), first);
        drop(old);
        let bytes = vec![0x85; STEREO * 2];
        let next = Pcm::decode(&bytes);
        assert_eq!(next.samples().as_ptr(), first);
        assert_eq!(next.samples(), &[-31355; STEREO]);
        assert_eq!(held.samples(), &[456; STEREO]);
        drop(next);
        let silence = Pcm::from_slice(&[0; STEREO]);
        assert_eq!(silence.samples().as_ptr(), first);
        assert_eq!(silence.samples(), &[0; STEREO]);
        let extra = (0..128).map(|_| Pcm::decode(&bytes)).collect::<Vec<_>>();
        drop(extra);
        assert_eq!(STEREO_BUFFERS.with_borrow(Vec::len), MAX_SPARE_BLOCKS);
    }

    #[test]
    fn stalled_listener_keeps_the_two_latest_mixes_in_order() {
        for n in [SAMPLES, STEREO] {
            let (mut member, stream) = channels(9, false, voice::Options::default());
            let port = Port::default();
            for value in 1..=7 {
                stream.deliver(&port, &vec![value; n * 2], MixKind::Duplex);
            }
            assert_eq!(port.drops.load(Relaxed), 5);
            for value in [6i16, 7] {
                let mix = member.output.try_recv().unwrap();
                assert_eq!(mix.kind, MixKind::Duplex);
                assert!(mix.pcm.samples().iter().all(|&s| s == value * 257));
            }
            assert!(member.output.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn capture_requests_cannot_evict_audio_or_survive_newer_playback() {
        let (mut member, stream) = channels(8, false, voice::Options::default());
        let port = Port::default();
        stream.request_capture(&port);
        stream.deliver(&port, &[1; 2 * SAMPLES], MixKind::Playback);
        stream.deliver(&port, &[2; 2 * SAMPLES], MixKind::Duplex);
        stream.request_capture(&port);
        drop(stream);
        assert_eq!(port.drops.load(Relaxed), 2);
        for kind in [MixKind::Playback, MixKind::Duplex] {
            assert_eq!(member.output.recv().await.unwrap().kind, kind);
        }
        assert!(member.output.recv().await.is_none());
    }

    #[test]
    fn simultaneous_mix_producers_never_lose_wakeups() {
        let (mut member, stream) = channels(12, false, voice::Options::default());
        let port = Port::default();
        let mut received = 0;
        std::thread::scope(|scope| {
            for kind in [MixKind::Duplex, MixKind::Playback, MixKind::Capture] {
                let writer = stream.clone();
                let port = &port;
                scope.spawn(move || {
                    for _ in 0..5000 {
                        writer.deliver(port, &[1; 2 * SAMPLES], kind);
                    }
                });
            }
            drop(stream);
            loop {
                match member.output.try_recv() {
                    Ok(_) => received += 1,
                    Err(mpsc::error::TryRecvError::Empty) => std::thread::yield_now(),
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
                }
            }
        });
        assert_eq!(received + port.drops.load(Relaxed), 15000);
    }

    #[test]
    fn slow_receiver_drops_mixes_but_consumes_input_and_never_reflects_output() {
        fn check<const N: usize>() {
            let (mut member, stream) = channels(8, false, voice::Options::default());
            let port = Port::default();
            let mut bytes = vec![5; 2 * N];
            for (muted, input, expected) in [
                (false, None, 0),
                (true, Some(45), 0),
                (false, Some(-777), -777),
                (false, None, 0),
            ] {
                bytes.fill(5);
                port.set_muted(muted);
                member.capture(input.map(|x| [x; N]), &[0; N]);
                stream.exchange(&port, &mut bytes);
                assert_eq!(Pcm::decode(&bytes).samples(), &[expected; N]);
            }
            assert_eq!(port.drops.load(Relaxed), 2);
            assert_eq!(port.frames.load(Relaxed), 2);
            for _ in 0..2 {
                let out = member.output.try_recv().unwrap();
                assert_eq!(out.kind, MixKind::Duplex);
                assert_eq!(out.pcm.samples(), &[0x505; N]);
            }
        }
        check::<SAMPLES>();
        check::<STEREO>();
    }

    #[tokio::test]
    async fn cold_reconnect_requests_fresh_input_before_the_first_return_mix() {
        let (mut member, stream) = channels(8, false, Default::default());
        let port = Arc::new(Port::default());
        // An old queued frame must not leak into the new room.
        member.capture(Some([777; SAMPLES]), &[0; SAMPLES]);
        port.frames.store(1, Relaxed);
        let (mut engine, peer) = tokio::io::duplex(4096);
        let mut run = std::pin::pin!(stream.run(Connection::Single(Box::new(peer)), &port, 2));
        let check = async {
            let request = member.output.recv().await.unwrap();
            assert_eq!(request.kind, MixKind::Capture);
            assert_eq!(request.pcm.samples(), &[0; SAMPLES]);
            member.capture(Some([123; SAMPLES]), &[0; SAMPLES]);
            engine.write_all(&[0; 2 * SAMPLES]).await.unwrap();
            let mut mic = [0; 2 * SAMPLES];
            engine.read_exact(&mut mic).await.unwrap();
            assert_eq!(Pcm::decode(&mic).samples(), &[123; SAMPLES]);
            assert_eq!(member.output.recv().await.unwrap().kind, MixKind::Duplex);
        };
        tokio::select! {
            _ = &mut run => panic!("lost active stream"),
            _ = check => {},
            _ = tokio::time::sleep(Duration::from_millis(100)) => panic!("missed first input tick"),
        }
    }

    #[tokio::test]
    async fn route_switch_wakes_the_relay_even_if_the_old_socket_stalls() {
        let port = Port::default();
        port.assign(4);
        port.assign(3);
        assert!(
            timeout(Duration::from_millis(2), port.reassigned(4))
                .await
                .is_err()
        );
        let ((), ()) = tokio::join!(
            async {
                timeout(Duration::from_secs(1), port.reassigned(4))
                    .await
                    .unwrap()
            },
            async {
                tokio::task::yield_now().await;
                port.assign(5);
            }
        );
        assert_eq!(port.generation.load(Relaxed), 5);
    }
}
