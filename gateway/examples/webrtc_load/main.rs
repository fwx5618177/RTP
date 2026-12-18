//! A WebRTC load station driven by tests/e2e/native.mjs. Each endpoint
//! owns its ICE, DTLS, SRTP, RTP clock and decoder. Identical test
//! waveforms reuse pre-encoded Opus clips to limit driver CPU.
mod link;
mod measure;
#[path = "../../src/web/packet_order.rs"]
mod packet_order;
use measure::{Meter, Summary};
use reqwest::{Client, Url};
use std::{
    env, io,
    net::Ipv4Addr,
    sync::Arc,
    time::{Duration, Instant},
};
use str0m::{
    Candidate, Event, Input, Output, RtcConfig,
    change::SdpAnswer,
    media::{Direction, MediaKind, MediaTime},
    net::{Protocol, Receive},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
    task::JoinSet,
    time::{self, MissedTickBehavior},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Clip = Arc<Vec<Vec<u8>>>;

// RTP/RTCP mux. This is a socket-read diagnostic, before SRTP authentication.
fn media_packet(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && bytes[0] >> 6 == 2 && !(192..=223).contains(&bytes[1])
}

fn tone(hz: u32) -> Result<Clip> {
    let mut encoder = opus::Encoder::new(48000, opus::Channels::Mono, opus::Application::Audio)?;
    encoder.set_bitrate(opus::Bitrate::Bits(48000))?;
    let frame: [i16; 960] = std::array::from_fn(|i| {
        (6200. * (std::f32::consts::TAU * hz as f32 * i as f32 / 48000.).sin()) as i16
    });
    let mut clip = Vec::new();
    for n in 0..60 {
        let data = encoder.encode_vec(&frame, 1275)?;
        if n >= 10 {
            clip.push(data);
        }
    }
    Ok(Arc::new(clip))
}
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Warm,
    Sample(Instant),
    Report(Instant),
    Stop,
}

fn receiver(profile: &str) -> Result<RtcConfig> {
    let config = RtcConfig::new().clear_codecs().enable_opus(true, false);
    match profile {
        "default" => Ok(config),
        "gateway" => Ok(packet_order::bounded(config)),
        _ => Err("invalid RTP_LOAD_REORDER".into()),
    }
}

struct Site {
    receiver: RtcConfig,
    client: Client,
    origin: Url,
    token: String,
    bind: Ipv4Addr,
    expected: Ipv4Addr,
    progress: mpsc::Sender<Option<Meter>>,
}

#[derive(serde::Deserialize)]
struct Answer {
    id: String,
    sdp: String,
}
impl Site {
    async fn run(
        self: Arc<Self>,
        room: u16,
        clip: Clip,
        target: u32,
        mut phase: watch::Receiver<Phase>,
    ) -> Result<()> {
        let socket = UdpSocket::bind((self.bind, 0)).await?;
        let local = socket.local_addr()?;
        let mut rtc = self.receiver.clone().build(Instant::now());
        rtc.add_local_candidate(Candidate::host(local, "udp")?)
            .ok_or("bad ICE candidate")?;
        let mut change = rtc.sdp_api();
        let mid = change.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        let (offer, pending) = change.apply().ok_or("missing offer")?;
        let url = self.origin.join(&format!("/api/rooms/{room}/webrtc"))?;
        let answer: Answer = self
            .client
            .post(url.clone())
            .bearer_auth(&self.token)
            .json(&offer)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let endpoint = format!("{url}/{}", answer.id.parse::<u64>()?);
        let result: Result<()> = async {
            let answer = SdpAnswer::from_sdp_string(&answer.sdp)?;
            rtc.sdp_api().accept_answer(pending, answer)?;
            let mut decoder = opus::Decoder::new(8000, opus::Channels::Mono)?;
            let mut buf = [0; 4096];
            let mut pcm = [0; 160];
            let mut meter = Meter::new(target);
            let mut clock = 0u64;
            let mut ready = false;
            let mut tick = time::interval(Duration::from_millis(20));
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                let deadline = match rtc.poll_output()? {
                    Output::Transmit(tx) => {
                        if tx.destination.ip() != self.expected {
                            return Err("unexpected ICE destination".into());
                        }
                        socket.send_to(&tx.contents, tx.destination).await?;
                        if media_packet(&tx.contents) {
                            meter.transmitted(Instant::now());
                        }
                        continue;
                    }
                    Output::Event(event) => {
                        if let Event::MediaData(frame) = event {
                            if decoder.decode(&frame.data, &mut pcm, false)? != 160 {
                                return Err("expected 20ms Opus".into());
                            }
                            let seq = frame.seq_range.start().as_u16();
                            if meter.frame(seq, Instant::now(), &pcm) && !ready {
                                ready = true;
                                self.progress.send(None).await?;
                            }
                        }
                        continue;
                    }
                    Output::Timeout(t) => t,
                };
                tokio::select! {
                    _ = time::sleep_until(deadline.into()) => {
                        rtc.handle_input(Input::Timeout(Instant::now()))?;
                    }
                    r = socket.recv_from(&mut buf) => {
                        let (n, source) = r?;
                        if source.ip() == self.expected && let Ok(contents) = buf[..n].try_into() {
                            let at = Instant::now();
                            if media_packet(&buf[..n]) {
                                meter.wire(at);
                            }
                            let received = Receive { proto: Protocol::Udp, source, destination: local, contents };
                            rtc.handle_input(Input::Receive(at, received))?;
                        }
                    }
                    _ = tick.tick(), if rtc.is_connected() => {
                        let writer = rtc.writer(mid).ok_or("no audio sender")?;
                        let pt = writer.payload_params().next().ok_or("Opus not negotiated")?.pt();
                        let packet = clip[(clock / 20) as usize % clip.len()].clone();
                        writer.write(pt, Instant::now(), MediaTime::from_millis(clock), packet)?;
                        clock += 20;
                    }
                    changed = phase.changed() => {
                        changed?;
                        let step = *phase.borrow_and_update();
                        match step {
                            Phase::Sample(start) => {
                                meter = Meter::new(target);
                                meter.begin(start);
                            }
                            Phase::Report(end) => {
                                self.progress.send(Some(meter.snapshot(end))).await?;
                            }
                            Phase::Stop => break,
                            Phase::Warm => {}
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        let removed = self
            .client
            .delete(endpoint)
            .bearer_auth(&self.token)
            .send()
            .await?;
        result?;
        removed.error_for_status()?;
        Ok(())
    }
}

async fn command(name: &'static str) -> Result<()> {
    let line = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        io::stdin().read_line(&mut line).map(|_| line)
    })
    .await??;
    if line.trim() != name {
        return Err("load coordinator disconnected".into());
    }
    Ok(())
}

fn endpoint_exit(
    failed: Option<std::result::Result<Result<()>, tokio::task::JoinError>>,
) -> Result<()> {
    let result = failed.ok_or("no endpoints left")?;
    result??;
    Err("endpoint exited early".into())
}

#[tokio::main]
async fn main() -> Result<()> {
    if let Some(port) = env::var_os("RTP_TEST_LINK_PORT") {
        return link::serve(port.to_str().ok_or("invalid port")?.parse()?).await;
    }
    let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
    str0m::crypto::from_feature_flags().install_process_default();
    let number = |key| -> Result<usize> { Ok(env::var(key)?.parse()?) };
    let rooms = number("RTP_LOAD_COUNT")?;
    let first = number("RTP_LOAD_FIRST_ROOM")?;
    let side = number("RTP_LOAD_SIDE")?;
    let seconds = number("RTP_LOAD_SECONDS")?;
    let ramp = number("RTP_LOAD_RAMP_MS")?;
    if !(1..=256).contains(&rooms)
        || first == 0
        || first > 65536 - rooms
        || side > 1
        || !(2..=86_400).contains(&seconds)
        || ramp > 5000
    {
        return Err("invalid load settings".into());
    }
    let origin = Url::parse(&env::var("RTP_LOAD_ORIGIN")?)?;
    if origin.scheme() != "https"
        && !(origin.scheme() == "http"
            && matches!(origin.host_str(), Some("127.0.0.1" | "localhost")))
    {
        return Err("use HTTPS or a local tunnel".into());
    }
    let count = rooms * 2;
    let (tx, mut rx) = mpsc::channel(count);
    let (phase, watcher) = watch::channel(Phase::Warm);
    let profile = env::var("RTP_LOAD_REORDER").unwrap_or_else(|_| "default".into());
    let site = Arc::new(Site {
        receiver: receiver(&profile)?,
        origin,
        token: env::var("RTP_LOAD_TOKEN")?,
        bind: env::var("RTP_LOAD_BIND_IP")?.parse()?,
        expected: env::var("RTP_LOAD_EXPECT_IP")?.parse()?,
        client: Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()?,
        progress: tx,
    });
    let tones = [400, 850, 1300, 1850];
    let clips = tones.map(tone).into_iter().collect::<Result<Vec<_>>>()?;
    let mut tasks = JoinSet::new();
    let result: Result<()> = async {
        for offset in 0..rooms {
            if offset > 0 {
                time::sleep(Duration::from_millis(ramp as u64)).await;
            }
            for index in 0..2 {
                let id = side * 2 + index;
                tasks.spawn(site.clone().run(
                    (first + offset) as u16,
                    clips[id].clone(),
                    tones[id ^ 2],
                    watcher.clone(),
                ));
            }
        }
        for _ in 0..count {
            tokio::select! {
                failed = tasks.join_next() => {
                    return endpoint_exit(failed);
                }
                ready = time::timeout(Duration::from_secs(15), rx.recv()) => {
                    ready?.ok_or("no progress")?;
                }
            }
        }
        println!("{}", serde_json::json!({"ready":count, "reorder":profile,
            "reorderPackets":site.receiver.reordering_size_audio(),
            "reorderMs":site.receiver.reordering_timeout_audio().map(|t|t.as_millis())}));
        command("measure").await?;
        let start = Instant::now();
        let scheduler = measure::Scheduler::start(start)?;
        phase.send(Phase::Sample(start))?;
        // Use absolute deadlines so reporting cost never extends a soak.
        let mut samples = Vec::with_capacity(count);
        let mut next = seconds.min(60);
        loop {
            let due = start + Duration::from_secs(next as u64);
            tokio::select! {
                failed = tasks.join_next() => {
                    return endpoint_exit(failed);
                }
                _ = time::sleep_until(due.into()) => {}
            }
            let end = Instant::now();
            let clocks = scheduler.snapshot(end);
            phase.send(Phase::Report(end))?;
            samples.clear();
            time::timeout(Duration::from_secs(5), async {
                for _ in 0..count {
                    tokio::select! {
                        failed = tasks.join_next() => {
                            return endpoint_exit(failed);
                        }
                        data = rx.recv() => samples.push(data.flatten().ok_or("missing measurement")?),
                    }
                }
                Result::Ok(())
            }).await??;
            let summary = clocks.report(Summary::merge(&samples,end.duration_since(start)));
            if next == seconds {
                println!("{}", serde_json::to_string(&summary)?);
                break;
            }
            println!("{}", serde_json::json!({"progressSeconds": next, "cumulative": summary}));
            next = (next+60).min(seconds);
        }
        command("stop").await?;
        Ok(())
    }
    .await;
    phase.send_replace(Phase::Stop);
    let mut cleanup = Ok(());
    while let Some(done) = tasks.join_next().await {
        if let Err(e) = done? {
            cleanup = Err(e);
        }
    }
    result.and(cleanup)
}

#[test]
fn selecting_gateway_ordering_is_explicit_and_preserves_the_control() {
    let original = RtcConfig::new();
    let standard = receiver("default").unwrap();
    assert_eq!(
        standard.reordering_size_audio(),
        original.reordering_size_audio()
    );
    assert_eq!(
        standard.reordering_timeout_audio(),
        original.reordering_timeout_audio()
    );
    let bounded = receiver("gateway").unwrap();
    assert_eq!(bounded.reordering_size_audio(), 2);
    assert_eq!(
        bounded.reordering_timeout_audio(),
        Some(Duration::from_millis(40))
    );
    assert!(receiver("invalid").is_err());
}
