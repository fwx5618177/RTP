//! SDES material is carried only over TLS. Each direction has its own SRTP
//! context, rollover counter and replay window. Never log keys or raw SDP.
use super::{Codec, SAMPLES};
use std::io;
use webrtc_srtp::{
    context::Context, option::srtp_replay_protection, protection_profile::ProtectionProfile,
};

pub type Key = [u8; 30];

fn context(material: &Key) -> io::Result<Context> {
    Context::new(
        &material[..16],
        &material[16..],
        ProtectionProfile::Aes128CmHmacSha1_80,
        Some(srtp_replay_protection(128)),
        None,
    )
    .map_err(|_| io::Error::other("SRTP initialization failed"))
}

pub(super) struct Protection {
    send: Context,
    receive: Context,
    source: Option<[u8; 4]>,
    remote: Key,
}

impl Protection {
    pub fn new(local: Key, remote: Key) -> io::Result<Self> {
        if local == remote {
            return Err(io::Error::other("SRTP direction keys must differ"));
        }
        Ok(Self {
            send: context(&local)?,
            receive: context(&remote)?,
            source: None,
            remote,
        })
    }
    // This profile has one G.711 source per negotiated audio stream. Reject
    // unrelated SSRCs before they can allocate persistent per-source state.
    pub fn open(&mut self, buf: &mut [u8], codec: Codec, event: Option<u8>) -> Option<usize> {
        let pt = buf.get(1)? & 127;
        let min = if pt == codec as u8 {
            SAMPLES
        } else if Some(pt) == event {
            4
        } else {
            return None;
        };
        if buf.len() < 12 + min + 10 || buf[0] >> 6 != 2 {
            return None;
        }
        let ssrc = buf[8..12].try_into().ok()?;
        if self.source.is_some_and(|v| v != ssrc) {
            return None;
        }
        match self.receive.decrypt_rtp(buf) {
            Ok(plain) => {
                self.source = Some(ssrc);
                buf[..plain.len()].copy_from_slice(&plain);
                Some(plain.len())
            }
            Err(_) => {
                if self.source.is_none() {
                    self.receive = context(&self.remote).ok()?;
                }
                None
            }
        }
    }
    pub async fn send(&mut self, socket: &tokio::net::UdpSocket, packet: &[u8]) -> io::Result<()> {
        let encrypted = self
            .send
            .encrypt_rtp(packet)
            .map_err(|_| io::Error::other("SRTP packet protection failed"))?;
        socket.send(&encrypted).await?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn authenticate_before_playout_and_reject_replays_across_wrap() {
        let (local, peer) = ([1; 30], [2; 30]);
        let mut rx = Protection::new(local, peer).unwrap();
        let mut tx = context(&peer).unwrap();
        for seq in [65534u16, 65535, 0, 1] {
            let mut plain = [0x77; 172];
            plain[0] = 0x80;
            plain[1] = 0;
            plain[2..4].copy_from_slice(&seq.to_be_bytes());
            let mut sealed = tx.encrypt_rtp(&plain).unwrap().to_vec();
            assert_ne!(&sealed[12..172], &plain[12..]);
            let mut tampered = sealed.clone();
            tampered[12] ^= 1;
            assert!(rx.open(&mut tampered, Codec::Pcmu, None).is_none());
            let mut duplicate = sealed.clone();
            assert_eq!(rx.open(&mut sealed, Codec::Pcmu, None), Some(172));
            assert_eq!(&sealed[..172], plain);
            assert!(rx.open(&mut duplicate, Codec::Pcmu, None).is_none());
        }
    }
}
