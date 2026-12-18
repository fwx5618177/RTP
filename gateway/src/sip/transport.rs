//! One signaling transport per gateway. TLS replies and subsequent in-dialog
//! requests stay on the registered connection, including server-initiated calls.
use std::{
    collections::HashMap,
    env, io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{Semaphore, mpsc},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{self, ServerConfig, server::WebPkiClientVerifier},
};

const MAX_PACKET: usize = 16_384;
const HANDSHAKE: Duration = Duration::from_secs(5);
type Queue = mpsc::Sender<String>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Peer {
    pub address: SocketAddr,
    connection: u64,
    pub certificate: Option<[u8; 32]>,
}
impl Peer {
    pub fn ip(self) -> IpAddr {
        self.address.ip()
    }
}

pub(super) enum Event {
    Open(Peer, Queue),
    Message(Peer, String),
    Closed(Peer),
}
enum Listener {
    Udp(UdpSocket, Vec<IpAddr>),
    Tls(mpsc::Receiver<Event>, HashMap<Peer, Queue>),
}
pub struct Transport {
    local: SocketAddr,
    listener: Listener,
}

impl Transport {
    pub async fn bind(address: SocketAddr, peers: Vec<IpAddr>, secure: bool) -> io::Result<Self> {
        if !secure {
            if ["SIP_TLS_CERT", "SIP_TLS_KEY", "SIP_TLS_CLIENT_CA"]
                .iter()
                .any(|k| env::var_os(k).is_some())
            {
                return Err(io::Error::other(
                    "TLS credentials require SIP_TRANSPORT=tls",
                ));
            }
            let socket = UdpSocket::bind(address).await?;
            return Ok(Self {
                local: socket.local_addr()?,
                listener: Listener::Udp(socket, peers),
            });
        }
        let acceptor = tls_config()?;
        let tcp = TcpListener::bind(address).await?;
        let local = tcp.local_addr()?;
        let (tx, rx) = mpsc::channel(256);
        tokio::spawn(accept(tcp, peers, acceptor, tx));
        Ok(Self {
            local,
            listener: Listener::Tls(rx, HashMap::new()),
        })
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }
    pub fn secure(&self) -> bool {
        matches!(self.listener, Listener::Tls(..))
    }
    pub(super) async fn receive(&mut self) -> io::Result<Event> {
        match &mut self.listener {
            Listener::Udp(socket, allowed) => {
                let mut bytes = [0; MAX_PACKET + 1];
                loop {
                    let (n, addr) = socket.recv_from(&mut bytes).await?;
                    if n <= MAX_PACKET
                        && allowed.contains(&addr.ip())
                        && let Ok(msg) = std::str::from_utf8(&bytes[..n])
                    {
                        return Ok(Event::Message(
                            Peer {
                                address: addr,
                                connection: 0,
                                certificate: None,
                            },
                            msg.to_owned(),
                        ));
                    }
                }
            }
            Listener::Tls(inbox, flows) => loop {
                match inbox.recv().await {
                    Some(Event::Open(peer, writer)) => {
                        flows.insert(peer, writer);
                    }
                    Some(Event::Closed(peer)) => {
                        flows.remove(&peer);
                        return Ok(Event::Closed(peer));
                    }
                    Some(event) => return Ok(event),
                    None => return Err(io::Error::other("SIP TLS listener stopped")),
                }
            },
        }
    }
    pub(super) async fn send(&self, peer: Peer, msg: &str) -> io::Result<()> {
        match &self.listener {
            Listener::Udp(socket, _) => {
                socket.send_to(msg.as_bytes(), peer.address).await?;
            }
            Listener::Tls(_, flows) => {
                let flow = flows.get(&peer).ok_or(io::ErrorKind::NotConnected)?;
                flow.try_send(msg.to_owned())
                    .map_err(|_| io::Error::other("SIP TLS flow unavailable"))?;
            }
        }
        Ok(())
    }
}

fn tls_config() -> io::Result<TlsAcceptor> {
    use crate::tls;
    let chain = tls::certificates("SIP_TLS_CERT")?;
    let key = tls::key("SIP_TLS_KEY")?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?;
    let builder = if env::var_os("SIP_TLS_CLIENT_CA").is_some() {
        let roots = tls::roots("SIP_TLS_CLIENT_CA")?;
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .map_err(io::Error::other)?;
        builder.with_client_cert_verifier(verifier)
    } else {
        if env::var_os("SIP_DIGEST_FILE").is_none() {
            return Err(io::Error::other(
                "SIP TLS requires SIP_TLS_CLIENT_CA or SIP_DIGEST_FILE",
            ));
        }
        builder.with_no_client_auth()
    };
    let config = builder
        .with_single_cert(chain, key)
        .map_err(io::Error::other)?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

async fn accept(
    listener: TcpListener,
    peers: Vec<IpAddr>,
    tls: TlsAcceptor,
    events: mpsc::Sender<Event>,
) {
    let slots = Arc::new(Semaphore::new(256));
    let mut connection = 0u64;
    loop {
        let (socket, address) = tokio::select! {
            _ = events.closed() => break,
            ready = listener.accept() => match ready {
                Ok(v) => v,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            }
        };
        if !peers.contains(&address.ip()) {
            continue;
        }
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        connection += 1;
        let mut peer = Peer {
            address,
            connection,
            certificate: None,
        };
        let events = events.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let Ok(Ok(stream)) = timeout(HANDSHAKE, tls.accept(socket)).await else {
                return;
            };
            use sha2::{Digest, Sha256};
            peer.certificate = stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|chain| chain.first())
                .map(|cert| Sha256::digest(cert.as_ref()).into());
            let (tx, rx) = mpsc::channel(32);
            if events.send(Event::Open(peer, tx)).await.is_err() {
                return;
            }
            let _ = serve_flow(stream, peer, rx, &events).await;
            let _ = events.send(Event::Closed(peer)).await;
        });
    }
}

async fn serve_flow(
    mut stream: tokio_rustls::server::TlsStream<TcpStream>,
    peer: Peer,
    mut rx: mpsc::Receiver<String>,
    events: &mpsc::Sender<Event>,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let idle = Duration::from_secs(3700);
    let mut deadline = tokio::time::Instant::now() + idle;
    let mut keepalive = false;
    loop {
        let n = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return Ok(()),
            msg = rx.recv() => {
                let Some(msg) = msg else { return Ok(()) };
                timeout(HANDSHAKE, stream.write_all(msg.as_bytes())).await??;
                continue;
            }
            n = stream.read(&mut chunk) => n?,
        };
        if n == 0 {
            return Ok(());
        }
        if buf.is_empty() {
            deadline = tokio::time::Instant::now() + HANDSHAKE;
        }
        buf.extend_from_slice(&chunk[..n]);
        while !buf.is_empty() {
            // A double CRLF ping can span TLS records.
            if buf.starts_with(b"\r\n") {
                buf.drain(..2);
                if keepalive {
                    timeout(HANDSHAKE, stream.write_all(b"\r\n")).await??;
                }
                keepalive = !keepalive;
                continue;
            }
            let Some(size) = frame_size(&buf)? else { break };
            keepalive = false;
            let data = std::str::from_utf8(&buf[..size])
                .map_err(io::Error::other)?
                .to_owned();
            buf.drain(..size);
            if events.send(Event::Message(peer, data)).await.is_err() {
                return Ok(());
            }
            deadline = tokio::time::Instant::now() + HANDSHAKE;
        }
        if buf.is_empty() {
            deadline = tokio::time::Instant::now() + idle;
        }
    }
}

// TCP reads do not preserve SIP message boundaries. Reject ambiguous lengths
// before delivering any bytes to the dialog state machine.
fn frame_size(buf: &[u8]) -> io::Result<Option<usize>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid SIP frame");
    let Some(end) = buf.windows(4).position(|p| p == b"\r\n\r\n") else {
        return if buf.len() >= MAX_PACKET {
            Err(invalid())
        } else {
            Ok(None)
        };
    };
    let headers = std::str::from_utf8(&buf[..end]).map_err(|_| invalid())?;
    let (_, fields) = headers.split_once("\r\n").ok_or_else(invalid)?;
    let length = super::message::content_length(fields).map_err(|_| invalid())?;
    let size = (end + 4)
        .checked_add(length.ok_or_else(invalid)?)
        .filter(|n| *n <= MAX_PACKET)
        .ok_or_else(invalid)?;
    Ok((buf.len() >= size).then_some(size))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_coalesced_and_ambiguous_frames() {
        let first = b"INVITE x SIP/2.0\r\nContent-Length: 3\r\n\r\nabc";
        for n in 0..first.len() {
            assert_eq!(frame_size(&first[..n]).unwrap(), None)
        }
        assert_eq!(frame_size(&first.repeat(2)).unwrap(), Some(first.len()));
        for headers in [
            "Via: x",
            "l: 9\r\nContent-Length: 9",
            "Content-Length: 65536",
            "l: -1",
        ] {
            assert!(
                frame_size(format!("INVITE x SIP/2.0\r\n{headers}\r\n\r\n").as_bytes()).is_err()
            )
        }
    }
}
