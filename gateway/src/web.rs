//! One ICE-lite transport per browser. Signaling is a single SDP offer/answer.
mod ingress;
mod packet_order;
mod transport;

use crate::{
    audio::{Codec, decode_frame},
    media::{Format, MixKind, SAMPLES, STEREO},
    rooms::{Entry, Member, Rooms},
    telemetry::CallStats,
};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use std::{
    env, io,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use str0m::{
    Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig,
    change::SdpOffer,
    media::MediaTime,
    net::{Protocol, Receive},
};
use transport::{Ports, Socket};

#[derive(Clone, Copy)]
struct Encoding {
    application: opus::Application,
    complexity: i32,
}
impl Encoding {
    fn parse(mode: &str, complexity: i32) -> io::Result<Self> {
        let application = match mode {
            "voip" => opus::Application::Voip,
            "audio" => opus::Application::Audio,
            "lowdelay" => opus::Application::LowDelay,
            _ => {
                return Err(io::Error::other(
                    "RTC_OPUS_MODE must be voip, audio or lowdelay",
                ));
            }
        };
        Ok(Self {
            application,
            complexity,
        })
    }
}

pub fn workers(value: &str) -> io::Result<Option<tokio::runtime::Runtime>> {
    let count = value
        .parse::<usize>()
        .ok()
        .filter(|&n| n <= 64)
        .ok_or_else(|| io::Error::other("RTC_WORKERS must be 0..64"))?;
    if count == 0 {
        return Ok(None);
    }
    // Both PCM and shared UDP arrive from a different runtime, through
    // the global queue. Poll it regularly even during local codec bursts.
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(count)
        .thread_name("rtp-webrtc")
        .global_queue_interval(4)
        .event_interval(8)
        .enable_all()
        .build()
        .map(Some)
}

/// One advertised address per socket, with port-preserving UDP forwarding.
#[derive(Clone)]
pub struct Network {
    peers: tokio::runtime::Handle,
    encoding: Encoding,
    bind: Ipv4Addr,
    public: Ipv4Addr,
    shared: Option<Arc<Ports>>,
}

impl Network {
    pub async fn from_env(peers: tokio::runtime::Handle) -> io::Result<Self> {
        if let Some(timer) = crate::telemetry::timing::active()
            && peers.id() != tokio::runtime::Handle::current().id()
        {
            peers.spawn(timer.watch_runtime(true));
        }
        fn address(key: &str, default: Ipv4Addr) -> io::Result<Ipv4Addr> {
            let ip = match env::var(key) {
                Err(env::VarError::NotPresent) => return Ok(default),
                Ok(value) => value.parse::<Ipv4Addr>().ok(),
                Err(_) => None,
            };
            ip.filter(|ip| !ip.is_multicast() && !ip.is_broadcast())
                .ok_or_else(|| io::Error::other(format!("invalid {key}")))
        }
        let bind = address("RTC_BIND_IP", Ipv4Addr::LOCALHOST)?;
        let public = address("RTC_PUBLIC_IP", bind)?;
        if public.is_unspecified() || (bind.is_loopback() && !public.is_loopback()) {
            return Err(io::Error::other(
                "RTC_PUBLIC_IP must be a specific IPv4 address reachable through RTC_BIND_IP",
            ));
        }
        let shared = match env::var("RTC_PORT") {
            Err(env::VarError::NotPresent) if env::var_os("RTC_PORT_COUNT").is_none() => None,
            value => {
                let port = value
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| io::Error::other("invalid RTC_PORT"))?;
                let count = env::var("RTC_PORT_COUNT")
                    .unwrap_or_else(|_| "1".into())
                    .parse()
                    .map_err(|_| io::Error::other("invalid RTC_PORT_COUNT"))?;
                Some(Ports::bind(bind, port, count).await?)
            }
        };
        let complexity = env::var("RTC_OPUS_COMPLEXITY")
            .unwrap_or_else(|_| "5".to_owned())
            .parse()
            .ok()
            .filter(|n| (0..=10).contains(n))
            .ok_or_else(|| io::Error::other("RTC_OPUS_COMPLEXITY must be 0..10"))?;
        Ok(Self {
            peers,
            encoding: Encoding::parse(
                &env::var("RTC_OPUS_MODE").unwrap_or_else(|_| "voip".into()),
                complexity,
            )?,
            bind,
            public,
            shared,
        })
    }
}

fn peer_allowed(advertised: SocketAddr, peer: SocketAddr) -> bool {
    peer.is_ipv4() && (!advertised.ip().is_loopback() || peer.ip().is_loopback())
}

#[derive(serde::Serialize)]
pub struct Answer {
    id: String,
    sdp: String,
    resume: String,
    muted: bool,
}

use crate::access::{Identity, token_hash};
use axum::{Extension, extract::Query};
#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Participant {
    user_id: String,
    display: String,
}
#[cfg(test)]
mod reordering;

fn audio_config(opus: bool) -> RtcConfig {
    let config = RtcConfig::new()
        .clear_codecs()
        .enable_opus(opus, false)
        .enable_pcmu(!opus, false);
    packet_order::bounded(config)
        .set_stats_interval(Some(Duration::from_secs(1)))
        .set_ice_lite(true)
}

pub async fn join(
    Extension(network): Extension<Network>,
    Extension(identity): Extension<Identity>,
    Query(info): Query<Participant>,
    State(rooms): State<Rooms>,
    Path(room): Path<u16>,
    headers: axum::http::HeaderMap,
    Json(offer): Json<SdpOffer>,
) -> Result<Json<Answer>, StatusCode> {
    let mut proofs = headers.get_all("x-rtp-resume").iter();
    let previous = proofs
        .next()
        .map(|header| {
            let proof = header.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
            if proof.len() != 64 || !proof.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(StatusCode::BAD_REQUEST);
            }
            Ok(token_hash(proof))
        })
        .transpose()?;
    if proofs.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let bad = StatusCode::UNPROCESSABLE_ENTITY;
    let text = offer.to_sdp_string();
    if text.lines().filter(|l| l.starts_with("m=")).count() != 1 || !text.contains("m=audio ") {
        return Err(bad);
    }
    let opus = text
        .lines()
        .any(|line| line.to_ascii_lowercase().contains(" opus/48000/2"));
    let format = rooms.web_format(opus);
    let full = format != Format::Phone;
    let mut config = audio_config(opus);
    let mut stereo = false;
    if full {
        let codecs = config.codec_config();
        let params = codecs.params()[0];
        let spec = params.spec();
        // Only the chosen Opus payload may opt into a stereo downlink.
        stereo = text
            .lines()
            .filter_map(|line| line.strip_prefix("a=rtpmap:"))
            .filter_map(|line| line.split_once(' '))
            .filter(|(_, name)| name.eq_ignore_ascii_case("opus/48000/2"))
            .any(|(pt, _)| {
                let prefix = format!("a=fmtp:{pt} ");
                text.lines()
                    .filter_map(|line| line.strip_prefix(&prefix))
                    .any(|params| params.split(';').any(|item| item.trim() == "stereo=1"))
            });
        let mut fmt = spec.format;
        fmt.stereo = Some(true);
        fmt.sprop_stereo = Some(stereo);
        codecs.enable_opus(false, false);
        codecs.add_config(
            params.pt(),
            None,
            spec.codec,
            spec.clock_rate,
            spec.channels,
            fmt,
        );
    }
    let mut rtc = config.build(Instant::now());
    let socket = match network.shared {
        Some(shared) => shared.register(rtc.direct_api().local_ice_credentials().ufrag),
        None => Socket::bind(network.bind).await,
    }
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let local = socket
        .local_addr()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    // Use the same logical destination for SDP and ICE checks behind NAT.
    let advertised = SocketAddr::new(network.public.into(), local.port());
    rtc.add_local_candidate(Candidate::host(advertised, "udp").map_err(|_| bad)?)
        .ok_or(bad)?;
    let sdp = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|_| bad)?
        .to_sdp_string();
    if !sdp
        .to_lowercase()
        .contains(if opus { "opus/48000" } else { "pcmu/8000" })
        || sdp.contains("m=audio 0 ")
    {
        return Err(bad);
    }
    if info.display.len() > 128 || info.user_id.len() > 128 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let owner = identity.owner;
    let uid = owner.map(|id| id.to_string()).unwrap_or(info.user_id);
    let resume = hex::encode(rand::random::<[u8; 32]>());
    let entry = Entry::Browser {
        format,
        owner,
        previous,
        next: token_hash(&resume),
    };
    let member = rooms.join(room, entry, uid, info.display).await?;
    let muted = member.initially_muted;
    let id = member.id.to_string();
    let mut stats = CallStats::new(&id, room, "webrtc", "inbound", "connecting");
    network.peers.spawn(async move {
        let result = if full {
            run::<STEREO>(
                rtc,
                socket,
                advertised,
                member,
                Some((stereo, network.encoding)),
                identity,
                &mut stats,
            )
            .await
        } else {
            run::<SAMPLES>(
                rtc,
                socket,
                advertised,
                member,
                opus.then_some((false, network.encoding)),
                identity,
                &mut stats,
            )
            .await
        };
        if let Err(e) = result {
            stats.fail("webrtc_error");
            eprintln!("WebRTC ended: {e}");
        }
    });
    Ok(Json(Answer {
        id,
        sdp,
        resume,
        muted,
    }))
}

pub async fn leave(
    Extension(identity): Extension<Identity>,
    State(rooms): State<Rooms>,
    Path((room, id)): Path<(u16, u64)>,
) -> StatusCode {
    if let Err(e) = rooms.leave(room, id, identity.owner).await {
        return e.into();
    }
    StatusCode::NO_CONTENT
}

struct DownlinkEncoder<const N: usize> {
    inner: opus::Encoder,
    downmix: bool,
}
impl<const N: usize> DownlinkEncoder<N> {
    fn encode(&mut self, frame: &[i16; N]) -> Result<Vec<u8>, opus::Error> {
        if !self.downmix {
            return self.inner.encode_vec(frame, 1275);
        }
        // Mono was negotiated for this listener only. Keep both channels
        // on the mixer, for the echo reference and for stereo recordings.
        let mut mono = [0; STEREO / 2];
        for (dst, pair) in mono.iter_mut().zip(frame.chunks_exact(2)) {
            *dst = ((i32::from(pair[0]) + i32::from(pair[1])) / 2) as i16;
        }
        self.inner.encode_vec(&mono, 1275)
    }
}

fn encoder<const N: usize>(
    stereo: bool,
    options: Encoding,
) -> Result<DownlinkEncoder<N>, opus::Error> {
    let (rate, channels) = ingress::Opus::<N>::settings();
    let downmix = N == STEREO && !stereo;
    let mut encoder = opus::Encoder::new(
        rate,
        if downmix {
            opus::Channels::Mono
        } else {
            channels
        },
        options.application,
    )?;
    encoder.set_complexity(options.complexity)?;
    if N == STEREO {
        if stereo {
            encoder.set_force_channels(Some(opus::Channels::Stereo))?;
        }
        encoder.set_bitrate(opus::Bitrate::Bits(if stereo { 96000 } else { 48000 }))?;
    }
    Ok(DownlinkEncoder {
        inner: encoder,
        downmix,
    })
}

async fn run<const N: usize>(
    mut rtc: Rtc,
    mut socket: Socket,
    advertised: SocketAddr,
    mut member: Member,
    encoding: Option<(bool, Encoding)>,
    identity: Identity,
    stats: &mut CallStats,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut buf = [0; 4096];
    let mut opus = if let Some((stereo, options)) = encoding {
        let encoder = encoder::<N>(stereo, options)?;
        Some((ingress::Opus::<N>::new()?, encoder))
    } else {
        None
    };
    let mut playout = Box::<crate::rtp::Playout<N>>::default();
    let mut downlink = crate::rtp::Downlink::<N>::default();
    let mut mid = None;
    let mut clock = 0;
    let timing = crate::telemetry::timing::active();
    let mut peer_timing = crate::telemetry::timing::Peer::default();
    let (mut stun, mut dtls) = (0_u64, 0_u64);
    let start = Instant::now();
    while identity.active() {
        let deadline = match rtc.poll_output()? {
            Output::Timeout(t) => t,
            Output::Transmit(tx) => {
                if peer_allowed(advertised, tx.destination) {
                    let before = timing.map(|timer| timer.now());
                    socket.send_to(&tx.contents, tx.destination).await?;
                    // SRTP leaves the RTP header clear. Exclude STUN, DTLS and RTCP.
                    let bytes = &tx.contents;
                    if bytes.len() >= 12 && bytes[0] >> 6 == 2 && !(192..=223).contains(&bytes[1]) {
                        if let (Some(timing), Some(before)) = (timing, before) {
                            let timestamp = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
                            timing.sent(&mut peer_timing, timestamp, before);
                        }
                        stats.sent();
                    }
                }
                continue;
            }
            Output::Event(event) => {
                match event {
                    Event::Connected => stats.state("connected"),
                    Event::MediaAdded(m) => mid = Some(m.mid),
                    Event::PeerStats(peer) => stats.rtt(peer.rtt.or_else(|| {
                        peer.selected_candidate_pair
                            .and_then(|pair| pair.current_round_trip_time)
                    })),
                    Event::MediaIngressStats(media) => stats.rtt(media.rtt),
                    Event::MediaEgressStats(media) => stats.rtt(media.rtt),
                    Event::MediaData(data) => {
                        // Each negotiated Opus or PCMU audio frame occupies one RTP packet.
                        stats.received(
                            data.seq_range.start().as_u16(),
                            data.time.numer() as u32,
                            data.time.denom(),
                            data.network_time,
                        );
                        let seq = data.seq_range.start().as_u16();
                        let jitter = stats.jitter_ms();
                        if let Some((decoder, _)) = &mut opus {
                            decoder.receive(
                                &mut playout,
                                seq,
                                data.time.numer() as u32,
                                &data.data,
                                jitter,
                            );
                        } else if let Some(frame) = decode_frame(&data.data, Codec::Pcmu) {
                            playout.insert(
                                seq,
                                frame.as_slice().try_into().expect("PCMU frame"),
                                jitter,
                            );
                        }
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        stats.fail("ice_disconnected");
                        break;
                    }
                    _ => {}
                }
                continue;
            }
        };
        tokio::select! {
            _ = tokio::time::sleep_until(deadline.into()) => {
                rtc.handle_input(Input::Timeout(Instant::now()))?;
            }
            packet = socket.recv_from(&mut buf) => {
                let (n, source) = packet?;
                if peer_allowed(advertised, source) && let Ok(contents) = buf[..n].try_into() {
                    if !rtc.is_connected() && n > 0 {
                        match buf[0] {
                            0..=3 => stun += 1,
                            20..=63 => dtls += 1,
                            _ => {}
                        }
                    }
                    let receive = Receive { proto: Protocol::Udp, source, destination: advertised, contents };
                    rtc.handle_input(Input::Receive(Instant::now(), receive))?;
                }
            }
            frame = downlink.receive(&mut member.output) => {
                let Some(mix) = frame else { break };
                let frame = mix.pcm;
                if !rtc.is_connected() {
                    if start.elapsed() > Duration::from_secs(15) {
                        eprintln!("WebRTC timeout call={} stun={stun} dtls={dtls}", member.id);
                        stats.fail("ice_timeout");
                        break
                    }
                    continue;
                }
                if mix.kind == MixKind::Capture {
                    member.capture(playout.tick(), &frame);
                    continue;
                }
                if let Some(timing) = timing {
                    timing.playing(&mut peer_timing, mix.queued_at);
                }
                stats.tick();
                if mix.kind == MixKind::Duplex {
                    member.capture(playout.tick(), &frame);
                }
                let Some(writer) = mid.and_then(|id| rtc.writer(id)) else { continue };
                let pt = writer.payload_params().next().map(|p| p.pt());
                if let Some(pt) = pt {
                    let encoding = timing.map(|t| t.now());
                    let data = if let Some((_, encoder)) = &mut opus {
                        encoder.encode(&frame)?
                    } else {
                        frame.map(|s| Codec::Pcmu.encode(s)).to_vec()
                    };
                    let encoded = timing.map(|t| t.now());
                    writer.write(pt, Instant::now(), MediaTime::from_millis(clock), data)?;
                    if let (Some(timer), Some(start), Some(end)) = (timing, encoding, encoded) {
                        // Opus always uses a 48 kHz RTP clock, including narrowband input.
                        let timestamp = (clock as u32).wrapping_mul(if opus.is_some() { 48 } else { 8 });
                        timer.submitted(&mut peer_timing, timestamp, mix.queued_at, start, end);
                    }
                    clock += 20;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_ice_never_uses_a_non_loopback_peer() {
        let local = "127.0.0.1:1000".parse().unwrap();
        let remote = "192.0.2.4:8080".parse().unwrap();
        assert!(peer_allowed(local, local));
        assert!(!peer_allowed(local, remote));
        assert!(peer_allowed(remote, "192.0.2.6:9100".parse().unwrap()));
    }
}

#[cfg(test)]
mod encoder_tests {
    use super::*;
    #[test]
    fn mono_listener_gets_one_fullband_20ms_downmix_without_overflow() {
        let options = Encoding::parse("lowdelay", 0).unwrap();
        let mut enc = encoder::<STEREO>(false, options).unwrap();
        assert_eq!(
            enc.inner.get_force_channels().unwrap(),
            None,
            "use a one-channel encoder"
        );
        let mut reference =
            opus::Encoder::new(48000, opus::Channels::Mono, options.application).unwrap();
        reference.set_complexity(0).unwrap();
        reference.set_bitrate(opus::Bitrate::Bits(48000)).unwrap();
        let frame: [i16; STEREO] = std::array::from_fn(|i| {
            [
                32767, 32767, -32768, -32768, 31, -30, 24, 4000, -194, 37, 0, 7777,
            ][i % 12]
        });
        let mono: [i16; STEREO / 2] = std::array::from_fn(|i| {
            ((i32::from(frame[2 * i]) + i32::from(frame[2 * i + 1])) / 2) as i16
        });
        let packet = enc.encode(&frame).unwrap();
        assert_eq!(opus::packet::get_nb_samples(&packet, 48000).unwrap(), 960);
        assert_eq!(packet, reference.encode_vec(&mono, 1275).unwrap());
    }

    #[test]
    fn opus_encoders_reject_unknown_modes_and_honor_low_delay() {
        assert!(Encoding::parse("automatic", 5).is_err());
        let options = Encoding::parse("lowdelay", 3).unwrap();
        let mut enc = encoder::<STEREO>(false, options).unwrap();
        assert_eq!(
            enc.inner.get_application().unwrap(),
            opus::Application::LowDelay
        );
    }

    #[test]
    fn bounded_encoder_effort_and_stereo_output() {
        for complexity in [0, 4, 10] {
            let mut encoder =
                encoder::<STEREO>(true, Encoding::parse("voip", complexity).unwrap()).unwrap();
            assert_eq!(encoder.inner.get_complexity().unwrap(), complexity);
            let frame: [i16; STEREO] = std::array::from_fn(|i| {
                let period = if i % 2 == 0 { 32. } else { 16. };
                (12000. * (std::f32::consts::TAU * (i / 2) as f32 / period).sin()) as i16
            });
            let bytes = encoder.encode(&frame).unwrap();
            let mut receiver = opus::Decoder::new(48000, opus::Channels::Stereo).unwrap();
            let mut decoded = [0; STEREO];
            assert_eq!(receiver.decode(&bytes, &mut decoded, false).unwrap(), 960);
            assert!(
                decoded
                    .chunks_exact(2)
                    .any(|pair| pair[0].abs_diff(pair[1]) > 5000)
            );
        }
        assert!(encoder::<SAMPLES>(false, Encoding::parse("voip", 11).unwrap()).is_err());
    }
}

#[cfg(test)]
mod workers_tests {
    #[test]
    fn dedicated_workers_are_optional_bounded_and_separate() {
        assert!(super::workers("0").unwrap().is_none());
        assert!(super::workers("65").is_err());
        assert!(super::workers("bad").is_err());
        let workers = super::workers("2").unwrap().unwrap();
        let result = workers
            .block_on(workers.spawn(async { std::thread::current().name().unwrap().to_owned() }));
        assert_eq!(result.unwrap(), "rtp-webrtc");
    }
}
