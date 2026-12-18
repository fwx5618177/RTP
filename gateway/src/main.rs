mod access;
mod account;
mod api;
mod audio;
mod frontend;
mod ice;
mod media;
mod recording;
mod rooms;
mod rtp;
mod sip;
mod store;
mod telemetry;
mod tls;
mod web;

use crate::store::Statement;
use axum::{
    Router,
    routing::{delete, get, post},
};
use rooms::{Rooms, http as room_api};
use std::{env, io, net::Ipv4Addr};
use tokio::net::TcpListener;

fn port(name: &str, default: u16) -> io::Result<u16> {
    match env::var(name) {
        Ok(value) => value
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, name.to_owned())),
        Err(_) => Ok(default),
    }
}

enum Exit {
    Stop,
    Restart,
}

fn main() -> io::Result<()> {
    match run_process()? {
        Exit::Stop => Ok(()),
        Exit::Restart => {
            // Both runtimes have stopped. Replace the process rather than
            // carrying sockets, room handles or advisory locks across epochs.
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                eprintln!("database lease lost, restarting writer discovery");
                Err(std::process::Command::new(env::current_exe()?).exec())
            }
            #[cfg(not(unix))]
            unreachable!()
        }
    }
}

fn run_process() -> io::Result<Exit> {
    let args: Vec<_> = env::args().skip(1).collect();
    let gateway = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // Keep both runtimes outside async code. Stop the peer tasks before
    // tearing down the shared UDP and mixer reactors they communicate with.
    let peers = if args.is_empty() {
        web::workers(&env::var("RTC_WORKERS").unwrap_or_else(|_| "0".into()))?
    } else {
        None
    };
    let handle = peers.as_ref().unwrap_or(&gateway).handle().clone();
    gateway.block_on(run(args, handle))
}

async fn run(args: Vec<String>, rtc_handle: tokio::runtime::Handle) -> io::Result<Exit> {
    let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
    let url = env::var("DATABASE_URL")
        .map_err(|_| io::Error::other("set DATABASE_URL to a PostgreSQL database"))?;
    if !url.starts_with("postgres://") && !url.starts_with("postgresql://") {
        return Err(io::Error::other("expected a PostgreSQL URL"));
    }
    match args.as_slice() {
        [cmd] if cmd == "migrate" => return store::migrate(&url).await.map(|()| Exit::Stop),
        [cmd] if cmd == "import" => {
            let db = store::Store::open(&url).await?;
            let map = db.import(io::stdin().lock()).await?;
            println!("{map}");
            return Ok(Exit::Stop);
        }
        [] => {}
        _ => return Err(io::Error::other("usage: rtp-bridge [migrate|import]")),
    }
    let restart = match env::var("RTP_DATABASE_AUTO_RESTART").as_deref() {
        Ok("0") | Err(env::VarError::NotPresent) => false,
        Ok("1") if cfg!(unix) => true,
        _ => {
            return Err(io::Error::other(
                "RTP_DATABASE_AUTO_RESTART must be 0 or 1 (Unix only)",
            ));
        }
    };
    let db = tokio::select! {
        db = store::Store::open_gateway(&url, restart) => db?,
        res = shutdown() => return res.map(|()| Exit::Stop),
    };
    sqlx::query(db.sql(Statement::Check))
        .execute(&db.pool)
        .await
        .map_err(|e| io::Error::other(format!("check database schema and run migrate: {e}")))?;
    str0m::crypto::from_feature_flags().install_process_default();
    let http_ip = env::var("HTTP_BIND_IP")
        .unwrap_or_else(|_| "127.0.0.1".into())
        .parse::<Ipv4Addr>()
        .map_err(io::Error::other)?;
    let origin = env::var("PUBLIC_ORIGIN").ok().filter(|s| !s.is_empty());
    let token = env::var("RTP_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| io::Error::other("set RTP_TOKEN"))?;
    if !http_ip.is_loopback() && origin.is_none()
        || origin.as_ref().is_some_and(|s| {
            !s.starts_with("https://") || s[8..].is_empty() || s[8..].contains('/')
        })
    {
        return Err(io::Error::other(
            "external HTTP requires RTP_TOKEN and PUBLIC_ORIGIN=https://host[:port]",
        ));
    }
    let http = TcpListener::bind((http_ip, port("HTTP_PORT", 9501)?)).await?;
    let bind = env::var("SIP_BIND_IP").unwrap_or_else(|_| "127.0.0.1".to_owned());
    let address = |s: &str| {
        s.trim()
            .parse::<Ipv4Addr>()
            .ok()
            .filter(|ip| ip.is_loopback() || ip.is_private())
            .ok_or_else(|| {
                io::Error::other(
                    "SIP addresses must be explicit IPv4 loopback or private addresses",
                )
            })
    };
    let ip = address(&bind)?;
    let allow = env::var("SIP_PEERS").unwrap_or_else(|_| {
        if ip.is_loopback() {
            bind
        } else {
            String::new()
        }
    });
    let peers = allow
        .split(',')
        .map(|s| address(s).map(std::net::IpAddr::V4))
        .collect::<io::Result<_>>()?;
    let digest = sip::digest::Authenticator::load()?;
    let secure = match env::var("SIP_TRANSPORT").as_deref() {
        Ok("tls") => true,
        Ok("udp") | Err(env::VarError::NotPresent) => false,
        _ => return Err(io::Error::other("SIP_TRANSPORT must be udp or tls")),
    };
    let signaling = sip::transport::Transport::bind(
        (ip, port("SIP_PORT", if secure { 5061 } else { 5060 })?).into(),
        peers,
        secure,
    )
    .await?;
    let node =
        env::var("RTP_NODE_ID").unwrap_or_else(|_| format!("{:032x}", rand::random::<u128>()));
    let instance = format!("{node}-{:016x}", rand::random::<u64>());
    let rooms = Rooms::new(db.clone(), instance.clone()).await?;
    let auth = access::Access::new(db.clone(), token, origin).await?;
    telemetry::init(db.clone(), node)?;
    let (commands, rx, lease) = sip::control::Control::open(db.clone(), instance.clone()).await?;
    let app = Router::new()
        .merge(frontend::routes())
        .route("/api/ice", get(ice::config))
        .layer(axum::Extension(ice::Ice::load()?))
        .route("/api/rooms/{room}/webrtc", axum::routing::post(web::join))
        .route(
            "/api/rooms/{room}/webrtc/{member}",
            delete(web::leave).patch(room_api::set_mute),
        )
        .route("/api/pbx/call", axum::routing::post(sip::control::dial))
        .route(
            "/api/pbx/call/{id}",
            get(sip::control::status).delete(sip::control::hangup),
        )
        .route("/api/pbx/call/{id}/dtmf",post(sip::control::dtmf))
        .route("/api/pbx/channels", get(sip::control::channels))
        .route("/api/pbx/extensions/{id}",delete(sip::control::unregister))
        .route(
            "/api/pbx/call/status/{extension}",
            get(sip::control::by_extension),
        )
        .route("/api/rooms/sip", post(sip::control::dial))
        .layer(axum::Extension(commands.clone()))
        .layer(axum::Extension(web::Network::from_env(rtc_handle).await?))
        .merge(telemetry::routes())
        .merge(recording::routes(db.clone(),rooms.engine.clone())?)
        .route("/api/cluster",get(rooms::cluster::inspect))
        .route("/api/cluster/drain",post(rooms::cluster::set_drain))
        .route("/health", get(async || "ok"))
        .route("/api/test",get(async ||axum::Json(serde_json::json!({
            "message":"Welcome to RTP Bridge API","version":env!("CARGO_PKG_VERSION"),"status":"running"
        }))))
        .route("/api/login", post(api::login))
        .route("/api/logout",post(access::logout))
        .route("/api/users", get(api::list).post(api::create))
        .route(
            "/api/users/{id}",
            get(api::get).put(api::update).delete(api::delete),
        )
        .route("/api/redis/set", post(api::set))
        .route("/api/redis/get/{key}", get(api::read))
        .route("/api/redis/exists/{key}", get(api::exists))
        .route("/api/redis/delete/{key}", delete(api::remove))
        .route("/api/rooms", get(room_api::list).post(room_api::create))
        .route("/api/rooms/join", post(room_api::reserve))
        .route("/api/rooms/leave", post(room_api::leave))
        .route(
            "/api/rooms/{room}",
            get(room_api::get).delete(room_api::delete),
        )
        .route(
            "/api/rooms/{room}/participants",
            get(room_api::participants),
        )
        .route("/api/rooms/{room}/configure", post(room_api::configure))
        .route("/api/ws/connect", get(access::ticket))
        .route("/ws", get(access::upgrade))
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            access::guard,
        ))
        .layer(axum::Extension(auth))
        .layer(axum::Extension(db.clone()))
        .layer(axum::extract::DefaultBodyLimit::max(32768))
        .with_state(rooms.clone());
    println!(
        "listening {} {}",
        http.local_addr()?,
        signaling.local_addr()
    );
    // The notification connection may notice the outage before the lease.
    // Neither failure may run normal shutdown SQL on a replacement writer.
    let database_failure = |err| {
        if restart && session_disconnected(&err) {
            Ok(Exit::Restart)
        } else {
            Err(io::Error::other(err))
        }
    };
    let result = tokio::select! {
        res = axum::serve(http, app) => res,
        // Losing the dedicated session fences this process. Leave the
        // checkpoints for a standby, just as after a process crash.
        err = commands.maintain(lease) => return database_failure(err),
        res = db.watch_writers() => return res.map(|()| Exit::Stop),
        res = sip::serve(signaling, rooms, commands.clone(), rx, digest) => match res {
            Err(sip::ServeError::Database(err)) => return database_failure(err),
            Err(sip::ServeError::Transport(err)) => Err(err),
            Ok(()) => Ok(()),
        },
        res = shutdown() => res,
    };
    commands.close().await;
    telemetry::shutdown().await;
    let _ = sqlx::query(db.sql(Statement::RoomsDisconnect))
        .bind(instance)
        .execute(&db.pool)
        .await;
    result.map(|()| Exit::Stop)
}

// Only session loss can trigger re-discovery. Identity, ownership and
// permission errors require an operator, even with automatic restart enabled.
fn session_disconnected(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Io(_) => true,
        sqlx::Error::Database(db) => matches!(
            db.code().as_deref(),
            Some("57P01" | "57P02" | "57P03" | "08003" | "08006")
        ),
        _ => false,
    }
}

async fn shutdown() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            res=tokio::signal::ctrl_c()=>res,
            _=term.recv()=>Ok(())
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
