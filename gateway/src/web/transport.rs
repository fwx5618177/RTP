//! ICE-lite can share a UDP port. The username only selects which RTC
//! verifies a STUN request. Only its authenticated success reply authorizes
//! routing DTLS and SRTP from that source address.
use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
};
use str0m::ice::StunMessage;
use tokio::{net::UdpSocket, sync::mpsc, task::AbortHandle};

type Packet = (Box<[u8]>, SocketAddr);
type Queue = mpsc::Sender<Packet>;

#[derive(Default)]
struct Routes {
    users: HashMap<String, Queue>,
    peers: HashMap<SocketAddr, Queue>,
}

// Assign each session once. Every port owns an independent authenticated
// address map and receive loop, even when the public IP is shared.
pub(super) struct Ports {
    sockets: Vec<Arc<Shared>>,
    next: std::sync::atomic::AtomicUsize,
}
impl Ports {
    pub async fn bind(ip: Ipv4Addr, base: u16, count: u16) -> io::Result<Arc<Self>> {
        if !(1..=64).contains(&count) || base.checked_add(count - 1).is_none() {
            return Err(io::Error::other(
                "RTC_PORT_COUNT must be 1..64 and fit the UDP port range",
            ));
        }
        let mut sockets = Vec::with_capacity(count as usize);
        for offset in 0..count {
            let port = if base == 0 { 0 } else { base + offset };
            sockets.push(Shared::bind(ip, port).await?);
        }
        Ok(Arc::new(Self {
            sockets,
            next: Default::default(),
        }))
    }

    pub fn register(&self, user: String) -> io::Result<Socket> {
        let slot =
            self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % self.sockets.len();
        self.sockets[slot].register(user)
    }
}

pub(super) struct Shared {
    socket: Arc<UdpSocket>,
    routes: Arc<Mutex<Routes>>,
    reader: AbortHandle,
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Shared {
    pub async fn bind(ip: Ipv4Addr, port: u16) -> io::Result<Arc<Self>> {
        let socket = Arc::new(UdpSocket::bind((ip, port)).await?);
        // One socket now absorbs a whole gateway's synchronized 20 ms
        // bursts. Respect OS limits and larger administrator defaults.
        let control = socket2::SockRef::from(&*socket);
        if let Ok(original) = control.recv_buffer_size() {
            let mut requested = 4 << 20;
            while requested > original && control.set_recv_buffer_size(requested).is_err() {
                requested /= 2;
            }
        }
        let routes = Arc::new(Mutex::new(Routes::default()));
        let reader = tokio::spawn(Self::dispatch(socket.clone(), routes.clone())).abort_handle();
        Ok(Arc::new(Self {
            socket,
            routes,
            reader,
        }))
    }

    async fn dispatch(socket: Arc<UdpSocket>, routes: Arc<Mutex<Routes>>) {
        let mut buf = [0; 4097];
        'read: loop {
            if let Err(e) = socket.readable().await {
                eprintln!("WebRTC shared UDP readiness: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                continue;
            }
            // Drain short bursts without adding a scheduler round trip.
            for _ in 0..32 {
                let (n, source) = match socket.try_recv_from(&mut buf) {
                    Ok(packet) => packet,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue 'read,
                    Err(e) => {
                        eprintln!("WebRTC shared UDP receive: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        continue 'read;
                    }
                };
                if n == 0 || n == buf.len() {
                    continue;
                }
                let data = &buf[..n];
                let queue = if data[0] < 4 {
                    let Ok(stun) = StunMessage::parse(data) else {
                        continue;
                    };
                    if !stun.is_binding_request() {
                        continue;
                    }
                    let Some((user, _)) = stun.split_username() else {
                        continue;
                    };
                    routes.lock().unwrap().users.get(user).cloned()
                } else {
                    routes.lock().unwrap().peers.get(&source).cloned()
                };
                // A slow receiver must never back up the shared socket.
                if let Some(queue) = queue
                    && let Ok(slot) = queue.try_reserve()
                {
                    slot.send((data.into(), source));
                }
            }
            // A continuously readable socket can complete readable().await
            // immediately. Give codecs and mixer tasks a turn after 32 packets.
            tokio::task::yield_now().await;
        }
    }

    pub fn register(self: &Arc<Self>, user: String) -> io::Result<Socket> {
        let (tx, rx) = mpsc::channel(32);
        let mut routes = self.routes.lock().unwrap();
        if routes.users.contains_key(&user) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        routes.users.insert(user.clone(), tx);
        Ok(Socket {
            socket: self.socket.clone(),
            route: Some(Registration {
                shared: self.clone(),
                user,
                rx,
                sources: Vec::new(),
            }),
        })
    }
}

struct Registration {
    shared: Arc<Shared>,
    user: String,
    rx: mpsc::Receiver<Packet>,
    sources: Vec<SocketAddr>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut routes = self.shared.routes.lock().unwrap();
        routes.users.remove(&self.user);
        for addr in &self.sources {
            routes.peers.remove(addr);
        }
    }
}

pub(super) struct Socket {
    socket: Arc<UdpSocket>,
    route: Option<Registration>,
}

impl Socket {
    pub async fn bind(ip: Ipv4Addr) -> io::Result<Self> {
        Ok(Self {
            socket: Arc::new(UdpSocket::bind((ip, 0)).await?),
            route: None,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    fn claim(&mut self, addr: SocketAddr) -> io::Result<()> {
        let Some(route) = &mut self.route else {
            return Ok(());
        };
        if route.sources.contains(&addr) {
            return Ok(());
        }
        let mut routes = route.shared.routes.lock().unwrap();
        if routes.peers.contains_key(&addr) || route.sources.len() >= 16 {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        let queue = routes.users[&route.user].clone();
        routes.peers.insert(addr, queue);
        route.sources.push(addr);
        Ok(())
    }

    pub async fn send_to(&mut self, data: &[u8], addr: SocketAddr) -> io::Result<()> {
        if self.route.is_some() && data.starts_with(&[1, 1]) && self.claim(addr).is_err() {
            // Never acknowledge a path owned by a different active session.
            return Ok(());
        }
        self.socket.send_to(data, addr).await?;
        Ok(())
    }

    pub async fn recv_from(&mut self, buf: &mut [u8; 4096]) -> io::Result<(usize, SocketAddr)> {
        let Some(route) = &mut self.route else {
            return self.socket.recv_from(buf).await;
        };
        let (data, source) = route.rx.recv().await.ok_or(io::ErrorKind::BrokenPipe)?;
        buf[..data.len()].copy_from_slice(&data);
        Ok((data.len(), source))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use str0m::ice::TransId;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn shared_ports_are_bounded_and_each_session_keeps_its_own_route() {
        let ip = Ipv4Addr::LOCALHOST;
        assert!(Ports::bind(ip, 65535, 2).await.is_err());
        assert!(Ports::bind(ip, 0, 0).await.is_err());
        assert!(Ports::bind(ip, 0, 65).await.is_err());
        let ports = Ports::bind(ip, 0, 2).await.unwrap();
        let a = ports.register("one".into()).unwrap();
        let b = ports.register("two".into()).unwrap();
        let c = ports.register("three".into()).unwrap();
        assert_ne!(a.local_addr().unwrap(), b.local_addr().unwrap());
        assert_eq!(a.local_addr().unwrap(), c.local_addr().unwrap());
    }

    fn request(username: &str) -> Vec<u8> {
        let mut data = vec![0; 512];
        let n = StunMessage::binding_request(username, TransId::new(), true, 7, 123, true)
            .to_bytes(Some(b"wrong password"), &mut data, |_, _| [0; 20])
            .unwrap();
        data.truncate(n);
        data
    }

    #[tokio::test]
    async fn a_ready_udp_burst_yields_between_batches_without_losing_packets() {
        let socket = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let addr = socket.local_addr().unwrap();
        let client = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        let mut routes = Routes::default();
        routes.peers.insert(client.local_addr().unwrap(), tx);
        // Queue the whole burst before the reader has been polled once.
        for seq in 0..64 {
            client.send_to(&[128, seq], addr).unwrap();
        }
        socket.readable().await.unwrap();
        let dispatch = Shared::dispatch(socket, Arc::new(Mutex::new(routes)));
        tokio::pin!(dispatch);
        tokio::select! {
            biased;
            _ = &mut dispatch => panic!("reader exited"),
            _ = std::future::ready(()) => {}
        }
        assert!(
            (1..=32).contains(&rx.len()),
            "one poll drained {} packets",
            rx.len()
        );
        let drain = async {
            for seq in 0..64 {
                let (data, _) = rx.recv().await.unwrap();
                assert_eq!(&*data, &[128, seq]);
            }
        };
        tokio::select! {
            _ = dispatch => panic!("reader exited"),
            result = timeout(Duration::from_secs(1), drain) => result.unwrap(),
        }
    }

    #[tokio::test]
    async fn shared_socket_has_burst_headroom_and_a_slow_peer_cannot_block_others() {
        let shared = Shared::bind(Ipv4Addr::LOCALHOST, 0).await.unwrap();
        let baseline = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let control = socket2::SockRef::from(&baseline);
        let original = control.recv_buffer_size().unwrap();
        let _ = control.set_recv_buffer_size(4 << 20);
        let supported = control.recv_buffer_size().unwrap();
        let actual = socket2::SockRef::from(&*shared.socket)
            .recv_buffer_size()
            .unwrap();
        assert!(actual >= supported.max(original), "{actual} < {supported}");
        let mut slow = shared.register("slow".into()).unwrap();
        let mut fast = shared.register("fast".into()).unwrap();
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        slow.claim(baseline.local_addr().unwrap()).unwrap();
        fast.claim(client.local_addr().unwrap()).unwrap();
        let dst = shared.socket.local_addr().unwrap();
        for _ in 0..64 {
            baseline.send_to(&[128, 7], dst).await.unwrap();
        }
        client.send_to(&[128, 8], dst).await.unwrap();
        let mut buf = [0; 4096];
        timeout(Duration::from_secs(1), fast.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..2], &[128, 8]);
    }

    #[tokio::test]
    async fn stun_dispatch_does_not_assign_a_media_route() {
        let shared = Shared::bind(Ipv4Addr::LOCALHOST, 0).await.unwrap();
        let mut first = shared.register("first".into()).unwrap();
        let mut second = shared.register("second".into()).unwrap();
        assert!(shared.register("first".into()).is_err());
        let client = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let source = client.local_addr().unwrap();
        let dst = shared.socket.local_addr().unwrap();
        let mut buf = [0; 4096];
        client.send_to(&request("first:remote"), dst).await.unwrap();
        let (_, addr) = timeout(Duration::from_secs(1), first.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(addr, source);
        // A leaked username alone must not route DTLS/SRTP.
        assert!(shared.routes.lock().unwrap().peers.is_empty());
        first.claim(source).unwrap();
        assert!(second.claim(source).is_err());
        client.send_to(&[128, 10, 20], dst).await.unwrap();
        let (len, _) = timeout(Duration::from_secs(1), first.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..len], &[128, 10, 20]);
        drop(first);
        assert!(shared.routes.lock().unwrap().peers.is_empty());
        assert!(shared.register("first".into()).is_ok());
        second.claim(source).unwrap();
    }
}
