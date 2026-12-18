pub mod dtmf;
mod playout;
pub(crate) use playout::{Downlink, Playout};
pub mod security;
use crate::{
    audio::{Codec, packet},
    media::{MixKind, SAMPLES},
    rooms::Member,
    telemetry::CallStats,
};
use std::{io, time::Duration};
use tokio::{net::UdpSocket, time::Instant};

// The direction as seen from the gateway, including in the SDP answer.
#[derive(Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    #[default]
    SendRecv,
    SendOnly,
    RecvOnly,
    Inactive,
}
impl Direction {
    pub fn sends(self) -> bool {
        matches!(self, Self::SendRecv | Self::SendOnly)
    }
    pub fn receives(self) -> bool {
        matches!(self, Self::SendRecv | Self::RecvOnly)
    }
    pub fn attribute(self) -> &'static str {
        match self {
            Self::SendRecv => "sendrecv",
            Self::SendOnly => "sendonly",
            Self::RecvOnly => "recvonly",
            Self::Inactive => "inactive",
        }
    }
}

pub struct Link {
    pub events: Option<dtmf::Events>,
    pub direction: Direction,
    socket: UdpSocket,
    codec: Codec,
    security: Option<Box<security::Protection>>,
}
impl Link {
    pub fn new(
        socket: UdpSocket,
        codec: Codec,
        direction: Direction,
        events: Option<dtmf::Events>,
        keys: Option<(security::Key, security::Key)>,
    ) -> io::Result<Self> {
        let security = keys
            .map(|(local, remote)| security::Protection::new(local, remote).map(Box::new))
            .transpose()?;
        Ok(Self {
            events,
            socket,
            direction,
            codec,
            security,
        })
    }
}
pub async fn stream(
    mut link: Link,
    mut member: Member,
    keys: std::sync::Arc<dtmf::Keypad>,
    mut updates: tokio::sync::mpsc::Receiver<Link>,
    stats: &mut CallStats,
) -> io::Result<()> {
    let mut receiver = dtmf::Receiver::default();
    let mut sender = dtmf::Sender::default();
    let mut muted = keys.muted();
    let mut input = [0u8; 2048];
    let mut out = [0; 12 + SAMPLES];
    out[0] = 0x80;
    out[1] = link.codec as u8;
    out[8..12].copy_from_slice(&rand::random::<u32>().to_be_bytes());
    let mut seq = rand::random::<u16>();
    let mut timestamp = rand::random::<u32>();
    let mut window = Playout::default();
    let mut activity = Instant::now();
    let mut source = None;
    loop {
        tokio::select! {
            Some(new_link) = updates.recv() => {
                link = new_link;
                receiver=dtmf::Receiver::default();
                out[1] = link.codec as u8;
                source = None;
                member.reset_capture();
                stats.renegotiated();
                window = Playout::default();
                activity = Instant::now();
            }
            result = link.socket.recv(&mut input) => {
                let mut len = result?;
                if !link.direction.receives() {continue;}
                if let Some(crypto) = link.security.as_mut() {
                    let Some(size) = crypto.open(&mut input[..len], link.codec,link.events.map(|e|e.pt)) else { continue };
                    len = size;
                }
                if let Some(events)=link.events
                    && let Some(n)=receiver.accept(&input[..len],events,&keys) {
                    let now=Instant::now();
                    stats.received(n,u32::from_be_bytes(input[4..8].try_into().unwrap()),8000,now.into_std());
                    activity=now;
                    continue;
                }
                if let Some((n, pcm)) = packet(&input[..len], link.codec) {
                    // packet() already checked the complete fixed RTP header.
                    let timestamp = u32::from_be_bytes(input[4..8].try_into().unwrap());
                    let ssrc = u32::from_be_bytes(input[8..12].try_into().unwrap());
                    if source.replace(ssrc).is_some_and(|old| old != ssrc) {
                        stats.reset_source();
                        window = Playout::default();
                    }
                    let now = Instant::now();
                    stats.received(n, timestamp, 8000, now.into_std());
                    if window.insert(n, pcm, stats.jitter_ms()) {
                        activity = now;
                    }
                }
            }
            mixed = member.output.recv() => {
                let Some(mix) = mixed else { return Ok(()) };
                let crate::media::Pcm::Phone(frame) = mix.pcm else {return Err(io::ErrorKind::InvalidData.into())};
                if link.direction.receives() && activity.elapsed() > Duration::from_secs(60) {
                    stats.fail("rtp_timeout");
                    return Ok(());
                }
                if muted!=keys.muted(){
                    muted=keys.muted();
                    window=Playout::default();
                    member.reset_capture();
                }
                let event=link.events.filter(|_|keys.busy() && link.direction.sends());
                if mix.kind != MixKind::Playback && link.direction.receives() && !muted {
                    let silence = [0; SAMPLES];
                    member.capture(window.tick(), if link.direction.sends() && event.is_none() {&frame} else {&silence});
                }
                if mix.kind == MixKind::Capture { continue; }
                if !link.direction.sends() {
                    stats.tick();
                    timestamp = timestamp.wrapping_add(SAMPLES as u32);
                    continue;
                }
                out[2..4].copy_from_slice(&seq.to_be_bytes());
                let len=if let Some(events)=event {
                    sender.encode(&mut out,events,&keys,timestamp);
                    16
                }else {
                    out[1]=link.codec as u8;
                    out[4..8].copy_from_slice(&timestamp.to_be_bytes());
                    out[12..].copy_from_slice(&frame.map(|s| link.codec.encode(s)));
                    out.len()
                };
                if let Some(crypto) = link.security.as_mut() {
                    crypto.send(&link.socket, &out[..len]).await?;
                } else {
                    link.socket.send(&out[..len]).await?;
                }
                stats.sent();
                stats.tick();
                seq = seq.wrapping_add(1);
                timestamp = timestamp.wrapping_add(SAMPLES as u32);
            }
        }
    }
}
