//! Test-only loopback link. TLS remains end-to-end. The parent can
//! blackhole one direction on established sockets and subsequent retries.
//! Each half of a connection has one fixed buffer and awaits backpressure.
use super::Result;
use std::{
    io::{self, BufRead, Write},
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpStream,
        tcp::{ReadHalf, WriteHalf},
    },
};

const UP: u8 = 1;
const DOWN: u8 = 2;
const NEW_CONNECTIONS: u8 = 3;

#[derive(Default)]
struct State {
    live: AtomicUsize,
    total: AtomicU64,
    blocked: AtomicU8,
    up: AtomicU64,
    down: AtomicU64,
}

async fn forward(
    mut src: ReadHalf<'_>,
    mut dst: WriteHalf<'_>,
    bytes: &AtomicU64,
    blocked: &AtomicU8,
    direction: u8,
) -> io::Result<()> {
    let mut buffer = vec![0; 16 * 1024];
    loop {
        let n = src.read(&mut buffer).await?;
        if n == 0 {
            return Ok(());
        }
        // Decide before publishing the count. A heal must not replay
        // bytes already consumed while the link was cut.
        let drop_chunk = blocked.load(Relaxed) == direction;
        bytes.fetch_add(n as u64, Relaxed);
        if !drop_chunk {
            dst.write_all(&buffer[..n]).await?;
        }
    }
}

async fn connection(
    mut client: TcpStream,
    port: u16,
    state: &State,
    isolated: bool,
) -> io::Result<()> {
    client.set_nodelay(true)?;
    let mut server = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    server.set_nodelay(true)?;
    let (from_client, to_client) = client.split();
    let (from_server, to_server) = server.split();
    // Pin this decision at accept. Healing permits fresh handshakes, but
    // never delivers the tail of a handshake that lost its first bytes.
    let mute = AtomicU8::new(UP);
    let blocked = if isolated { &mute } else { &state.blocked };
    // EOF on either side tears down the complete link, including a
    // potentially blocked write on the opposite half.
    tokio::select! {
        r = forward(from_client, to_server, &state.up, blocked, UP) => r,
        r = forward(from_server, to_client, &state.down, &state.blocked, DOWN) => r,
    }
}

async fn accept_links(listener: TcpListener, port: u16, incoming: Arc<State>) -> io::Result<()> {
    loop {
        let (client, _) = listener.accept().await?;
        let state = incoming.clone();
        if state.live.load(Relaxed) >= 4096 {
            continue;
        }
        let isolated = state.blocked.load(Relaxed) == NEW_CONNECTIONS;
        state.total.fetch_add(1, Relaxed);
        state.live.fetch_add(1, Relaxed);
        tokio::spawn(async move {
            let _ = connection(client, port, &state, isolated).await;
            state.live.fetch_sub(1, Relaxed);
        });
    }
}

pub(super) async fn serve(port: u16) -> Result<()> {
    if port == 0 {
        return Err("expected a loopback mixer port".into());
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let state = Arc::new(State::default());
    let mut accept = tokio::spawn(accept_links(listener, port, state.clone()));
    let control = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut out = io::stdout().lock();
        writeln!(out, "{address}")?;
        out.flush()?;
        for line in io::stdin().lock().lines() {
            let command = line?;
            let live = state.live.load(Relaxed);
            let mut accepted = true;
            match command.as_str() {
                "stats" => {}
                "heal" => state.blocked.store(0, Relaxed),
                _ => {
                    let (action, count) = command.split_once(' ').ok_or("expected flow count")?;
                    let direction = match action {
                        "up" => UP,
                        "down" => DOWN,
                        "new" => NEW_CONNECTIONS,
                        _ => return Err("invalid cut".into()),
                    };
                    accepted = live == count.parse::<usize>()?;
                    if accepted {
                        state.blocked.store(direction, Relaxed);
                    }
                }
            }
            let report = serde_json::json!({"live":live, "accepted":accepted,
                "total":state.total.load(Relaxed),
                "up":state.up.load(Relaxed), "down":state.down.load(Relaxed)});
            writeln!(out, "{report}")?;
            out.flush()?;
        }
        Ok(())
    });
    tokio::select! {
        result = control => result??,
        result = &mut accept => result??,
    }
    accept.abort();
    Ok(())
}
