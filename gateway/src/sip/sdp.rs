//! Single-stream SIP audio. The listener determines the transport profile.
//! Never negotiate SAVP on plaintext signaling or accept AVP over TLS.
use crate::{
    audio::Codec,
    rtp::{Direction, Link, dtmf::Events, security::Key},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::net::IpAddr;
use tokio::net::UdpSocket;

const SUITE: &str = "AES_CM_128_HMAC_SHA1_80";
const UNSUPPORTED: &str = "488 Not Acceptable Here";
const UNAVAILABLE: &str = "503 Service Unavailable";

pub(super) struct Description {
    events: Option<Events>,
    pub direction: Direction,
    port: u16,
    codec: Codec,
    crypto: Option<(u32, Key)>,
}

impl Description {
    pub fn parse(body: &str, peer: IpAddr, secure: bool) -> Option<Self> {
        let mut lines = body.lines().filter_map(|l| l.strip_prefix("m="));
        let mut fields = lines
            .next()?
            .strip_prefix("audio ")?
            .split_ascii_whitespace();
        let port = fields.next()?.parse::<u16>().ok()?;
        if port == 0
            || fields.next()? != if secure { "RTP/SAVP" } else { "RTP/AVP" }
            || lines.next().is_some()
        {
            return None;
        }
        let formats = fields.clone().collect::<Vec<_>>();
        let events = super::events::negotiate(body, &formats);
        let codec = fields.find_map(|v| match v {
            "0" => Some(Codec::Pcmu),
            "8" => Some(Codec::Pcma),
            _ => None,
        })?;
        let connection = format!("c=IN IP4 {peer}");
        let mut directions = [None; 2];
        let mut in_media = false;
        let mut crypto = None;
        for line in body.lines() {
            if line.starts_with("m=") {
                in_media = true
            }
            let direction = match line {
                "a=sendrecv" => Some(Direction::SendRecv),
                "a=sendonly" => Some(Direction::RecvOnly),
                "a=recvonly" => Some(Direction::SendOnly),
                "a=inactive" => Some(Direction::Inactive),
                _ => None,
            };
            if let Some(value) = direction
                && directions[usize::from(in_media)].replace(value).is_some()
            {
                return None;
            }
            if (line.starts_with("a=ptime:") && line != "a=ptime:20")
                || (line.starts_with("c=") && line != connection)
            {
                return None;
            }
            if let Some(value) = line.strip_prefix("a=crypto:") {
                if !secure || !in_media || crypto.is_some() {
                    return None;
                }
                let mut attr = value.split_ascii_whitespace();
                let tag = attr.next()?;
                if tag.starts_with('0')
                    || tag.len() > 9
                    || !tag.bytes().all(|b| b.is_ascii_digit())
                    || attr.next()? != SUITE
                {
                    return None;
                }
                let key = attr.next()?.strip_prefix("inline:")?;
                if key.len() != 40 || attr.next().is_some() {
                    return None;
                }
                let material: Key = STANDARD.decode(key).ok()?.try_into().ok()?;
                crypto = Some((tag.parse().ok()?, material));
            }
        }
        if crypto.is_some() != secure {
            return None;
        }
        Some(Self {
            events,
            direction: directions[1].or(directions[0]).unwrap_or_default(),
            port,
            codec,
            crypto,
        })
    }
    pub fn key_id(&self) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        self.crypto.map(|(_, key)| Sha256::digest(key).into())
    }
    pub async fn answer(self, local: IpAddr, peer: IpAddr) -> Result<(Link, String), &'static str> {
        let socket = UdpSocket::bind((local, 0)).await.map_err(|_| UNAVAILABLE)?;
        let port = socket.local_addr().map_err(|_| UNAVAILABLE)?.port();
        let key = self.crypto.map(|(tag, _)| (tag, rand::random::<Key>()));
        let body = render(
            local,
            port,
            Some(self.codec),
            key,
            self.direction,
            self.events,
        );
        let link = self.connect(socket, peer, key).await?;
        Ok((link, body))
    }
    async fn connect(
        self,
        socket: UdpSocket,
        peer: IpAddr,
        local: Option<(u32, Key)>,
    ) -> Result<Link, &'static str> {
        let keys = match (local, self.crypto) {
            (Some((sent, a)), Some((received, b))) if sent == received && a != b => Some((a, b)),
            (None, None) => None,
            _ => return Err(UNSUPPORTED),
        };
        socket
            .connect((peer, self.port))
            .await
            .map_err(|_| UNAVAILABLE)?;
        Link::new(socket, self.codec, self.direction, self.events, keys).map_err(|_| UNAVAILABLE)
    }
}

pub(super) struct Offer {
    direction: Direction,
    socket: UdpSocket,
    local: Option<(u32, Key)>,
}
impl Offer {
    pub async fn create(
        ip: IpAddr,
        secure: bool,
        direction: Direction,
    ) -> std::io::Result<(Self, String)> {
        let socket = UdpSocket::bind((ip, 0)).await?;
        let local = secure.then(|| (1, rand::random::<Key>()));
        let body = render(
            ip,
            socket.local_addr()?.port(),
            None,
            local,
            direction,
            Some(Events::OFFER),
        );
        Ok((
            Self {
                socket,
                local,
                direction,
            },
            body,
        ))
    }

    pub async fn accept(
        self,
        body: &str,
        peer: IpAddr,
    ) -> Result<(Link, Option<[u8; 32]>), &'static str> {
        let description =
            Description::parse(body, peer, self.local.is_some()).ok_or(UNSUPPORTED)?;
        if description.events.is_some_and(|e| e.pt != Events::OFFER.pt)
            || (description.direction.sends() && !self.direction.sends())
            || (description.direction.receives() && !self.direction.receives())
        {
            return Err(UNSUPPORTED);
        }
        let key = description.key_id();
        Ok((
            description.connect(self.socket, peer, self.local).await?,
            key,
        ))
    }
}

fn render(
    ip: IpAddr,
    port: u16,
    codec: Option<Codec>,
    key: Option<(u32, Key)>,
    direction: Direction,
    events: Option<Events>,
) -> String {
    let (event_pt, event_map) = super::events::render(events);
    let direction = direction.attribute();
    let (pts, maps) = match codec {
        Some(Codec::Pcmu) => ("0", "a=rtpmap:0 PCMU/8000"),
        Some(Codec::Pcma) => ("8", "a=rtpmap:8 PCMA/8000"),
        None => ("0 8", "a=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000"),
    };
    let (profile, attr) = match key {
        Some((tag, key)) => (
            "RTP/SAVP",
            format!("a=crypto:{tag} {SUITE} inline:{}\r\n", STANDARD.encode(key)),
        ),
        None => ("RTP/AVP", String::new()),
    };
    format!(
        "v=0\r\no=- {} 1 IN IP4 {ip}\r\ns=RTP\r\nc=IN IP4 {ip}\r\nt=0 0\r\nm=audio {port} {profile} {pts}{event_pt}\r\n{maps}\r\n{event_map}{attr}a=ptime:20\r\na={direction}\r\n",
        rand::random::<u32>()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_downgrades_cleartext_keys_and_unsupported_parameters() {
        let ip = IpAddr::from([127, 0, 0, 1]);
        let secure = render(
            ip,
            1234,
            None,
            Some((7, [1; 30])),
            Direction::SendRecv,
            None,
        );
        let plain = render(ip, 1234, None, None, Direction::SendRecv, None);
        assert!(Description::parse(&plain, ip, true).is_none());
        assert!(Description::parse(&secure, ip, true).is_some());
        assert!(Description::parse(&secure.replace("SAVP", "AVP"), ip, false).is_none());
        for invalid in [
            secure.replace(SUITE, "UNKNOWN"),
            secure.replace("inline:", "inline:1"),
            secure.replace("\r\na=ptime", " UNENCRYPTED_SRTP\r\na=ptime"),
            secure.replace("crypto:7", "crypto:0"),
        ] {
            assert!(Description::parse(&invalid, ip, true).is_none())
        }
    }
}
