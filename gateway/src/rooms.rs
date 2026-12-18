//! Admission, distributed membership events, and local media stream lifetimes.
mod admission;
pub mod cluster;
use admission::Decision;
pub use admission::Entry;
mod directory;
mod handoff;
pub mod http;
mod ports;
mod promotion;
mod routing;
pub use crate::media::Member;
use crate::store::Statement;
use crate::{
    media::{self, Engine, Port},
    store::{Error, Store},
};
use axum::http::StatusCode as Code;
use serde_json::{Value, json};
use sqlx::{Row, postgres::PgListener};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    time::Duration,
};
use tokio::sync::broadcast;

pub const MAX_MEMBERS: usize = 100;
pub const MAX_ROOMS: usize = u16::MAX as usize;

#[derive(Clone)]
pub struct Rooms {
    db: Store,
    pub(crate) engine: Arc<Engine>,
    handoffs: Arc<handoff::Handoffs>,
    promotions: Option<promotion::Promotions>,
    rearm: Arc<routing::Rearm>,
    node: String,
    ports: Arc<Mutex<ports::Ports>>,
    pub events: broadcast::Sender<Value>,
}

impl Rooms {
    pub async fn new(db: Store, node: String) -> io::Result<Self> {
        let engine = Arc::new(Engine::from_env()?);
        let promotions = engine
            .hot
            .then(|| promotion::Promotions::start(db.clone(), engine.clone(), node.clone()));
        let rooms = Self {
            db,
            engine,
            promotions,
            rearm: Default::default(),
            node,
            ports: Default::default(),
            handoffs: Default::default(),
            events: broadcast::channel(128).0,
        };
        // An admission may hold a connection while it waits for a remote
        // handshake. Keep renewals independent of the request pool.
        let leases = rooms
            .db
            .pool
            .options()
            .clone()
            .max_connections(1)
            .connect_with(rooms.db.pool.connect_options().as_ref().clone())
            .await
            .map_err(io::Error::other)?;
        let mut listener = PgListener::connect_with(&rooms.db.pool)
            .await
            .map_err(io::Error::other)?;
        listener
            .listen_all(["rtp_events", "rtp_handoffs"])
            .await
            .map_err(io::Error::other)?;
        let interval = std::env::var("MEDIA_REBALANCE_SECS")
            .unwrap_or_else(|_| "0".into())
            .parse::<u32>()
            .map_err(io::Error::other)?;
        if interval != 0 && !rooms.engine.can_rebalance() {
            return Err(io::Error::other(
                "MEDIA_REBALANCE_SECS requires grouped nodes without hot standby",
            ));
        }
        if rooms.engine.can_rebalance() {
            rooms.reload_nodes().await?;
            tokio::spawn(rooms.clone().watch_nodes());
            tokio::spawn(
                rooms
                    .clone()
                    .scheduler(Duration::from_secs(interval.into())),
            );
        }
        tokio::spawn(rooms.clone().listen(listener));
        tokio::spawn(rooms.clone().heartbeat(leases));
        tokio::spawn(rooms.clone().clean());
        Ok(rooms)
    }
    pub async fn publish(&self, event: Value) -> bool {
        let query = match event["type"].as_str() {
            Some("media_prepare" | "media_ready") => Statement::RoomsHandoff,
            _ => Statement::RoomsEvent,
        };
        let data = event.to_string();
        data.len() < 7900
            && sqlx::query(self.db.sql(query))
                .bind(data)
                .execute(&self.db.pool)
                .await
                .is_ok()
    }
    async fn listen(self, mut listener: PgListener) {
        loop {
            let v: Value = match listener.try_recv().await {
                Ok(Some(n)) => match serde_json::from_str(n.payload()) {
                    Ok(v) => v,
                    Err(_) => continue,
                },
                Ok(None) => json!({"type":"refresh"}),
                Err(err) => {
                    eprintln!("room events: {err}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            if matches!(
                v["type"].as_str(),
                Some("media_prepare" | "media_ready" | "media_route")
            ) {
                self.media_event(&v);
                continue;
            }
            if let Some(id) = v["id"].as_str().and_then(|s| s.parse::<i64>().ok())
                && let Some(port) = self.ports.lock().unwrap().get(&id)
            {
                match v["type"].as_str() {
                    Some("left") => port.closed.store(true, Relaxed),
                    Some("configured") => {
                        port.set_muted(v["muted"] == true);
                        port.level.store(0, Relaxed);
                    }
                    _ => {}
                }
            }
            let _ = self.events.send(v);
        }
    }
    async fn clean(self) {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let _ =
                tokio::time::timeout(Duration::from_secs(2), directory::cleanup(&self.db)).await;
        }
    }
    async fn heartbeat(self, leases: sqlx::PgPool) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let snapshot = self.ports.lock().unwrap().members().clone();
            if !snapshot.is_empty() {
                let records: Vec<_> = snapshot
                    .iter()
                    .map(|(id, p)| {
                        json!({"member":id,"level":p.level.swap(0,Relaxed),
                    "frames":p.frames.load(Relaxed),"drops":p.drops.load(Relaxed)})
                    })
                    .collect();
                let renewal =
                    sqlx::query_as::<_, (i64, bool, i64)>(self.db.sql(Statement::RoomsRenew))
                        .bind(Value::Array(records))
                        .bind(&self.node)
                        .fetch_all(&leases);
                let rows = tokio::time::timeout(Duration::from_secs(3), renewal).await;
                let active: HashMap<_, _> = match rows {
                    Ok(Ok(rows)) => rows
                        .into_iter()
                        .map(|(id, muted, generation)| (id, (muted, generation)))
                        .collect(),
                    Ok(Err(e)) => {
                        eprintln!("room lease renewal failed: {e}");
                        HashMap::new()
                    }
                    Err(_) => {
                        eprintln!("room lease renewal timed out");
                        HashMap::new()
                    }
                };
                for (id, port) in snapshot {
                    if let Some((muted, generation)) = active.get(&id) {
                        port.assign(*generation);
                        port.set_muted(*muted)
                    } else {
                        port.closed.store(true, Relaxed)
                    }
                }
            }
        }
    }
    pub fn local_usage(&self) -> (usize, usize) {
        let ports = self.ports.lock().unwrap();
        ports
            .members()
            .values()
            .filter(|p| !p.closed.load(Relaxed))
            .fold((0, 0), |(members, mirrored), port| {
                (
                    members + 1,
                    mirrored + usize::from(port.mirrored.load(Relaxed)),
                )
            })
    }
    pub fn web_format(&self, opus: bool) -> media::Format {
        if opus {
            self.engine.opus_format
        } else {
            media::Format::Phone
        }
    }
    pub async fn join(
        &self,
        room: u16,
        entry: Entry,
        user: String,
        mut display: String,
    ) -> Result<Member, Code> {
        if room == 0 {
            return Err(Code::BAD_REQUEST);
        }
        let db = &self.db;
        let mut session = db.session();
        let mut tx = session.begin().await.map_err(Error::from)?;
        let (capacity, audio_enabled) = directory::admission(db, &mut tx, room).await?;
        let kind = entry.kind();
        if !matches!(entry, Entry::Reservation) && !audio_enabled {
            return Err(Code::FORBIDDEN);
        }
        let id = rand::random_range(1..=i64::MAX);
        let (owner, previous, next, format) = match &entry {
            Entry::Browser {
                owner,
                previous,
                next,
                format,
            } => (*owner, previous.as_ref(), Some(next), *format),
            _ => (None, None, None, media::Format::Phone),
        };
        let mut uid = if user.is_empty() {
            id.to_string()
        } else {
            user
        };
        let muted;
        if let Entry::RecoverSip {
            member,
            call_id,
            checkpoint,
            ..
        } = &entry
        {
            (uid, display, muted) =
                directory::resume_sip(db, &mut tx, room, *member, call_id, checkpoint).await?;
        } else if let Some(hash) = previous {
            (uid, display, muted) = directory::resume(db, &mut tx, room, hash, owner).await?;
        } else {
            let active = directory::members(db, &mut tx, room).await?;
            let existing = active
                .iter()
                .find(|p| p.get::<&str, _>("user_id") == uid)
                .map(|p| (p.get("member"), p.get::<&str, _>("kind") == "reserved"));
            muted = match admission::decide(&entry, existing, active.len() >= capacity) {
                Decision::Reuse(id) => {
                    return Ok(media::channels(id as u64, false, self.engine.filters).0);
                }
                Decision::Claim(id) => directory::claim(db, &mut tx, room, id).await?,
                Decision::Conflict => return Err(Code::CONFLICT),
                Decision::Admit => false,
            };
        }
        let transport = if matches!(entry, Entry::Reservation) {
            None
        } else {
            Some(self.route(&mut tx, room, id, format, None).await?)
        };
        sqlx::query(db.sql(Statement::RoomsJoin))
            .bind(id)
            .bind(i32::from(room))
            .bind(uid)
            .bind(display)
            .bind(kind)
            .bind(owner)
            .bind(muted)
            .bind(&self.node)
            .bind(next)
            .execute(&mut *tx)
            .await
            .map_err(Error::from)?;
        if let Entry::RecoverSip { call_id, next, .. } = entry {
            // Replacing the old seat cascades to its dialog. Restore the
            // checkpoint in this transaction before advertising the new SDP.
            db.save_dialog(&mut *tx, &self.node, &call_id, id, next)
                .await?;
        }
        tx.commit().await.map_err(Error::from)?;
        let (member, stream) = media::channels(id as u64, muted, self.engine.filters);
        if let Some(transport) = transport {
            let port = Arc::new(Port::new(room, format, muted));
            self.ports.lock().unwrap().insert(id, port.clone());
            tokio::spawn(self.clone().relay(room, id, stream, port, transport));
        }
        Ok(member)
    }
    pub async fn leave(&self, room: u16, id: u64, actor: Option<i64>) -> Result<(), Error> {
        let id = i64::try_from(id).map_err(|_| Error::NotFound)?;
        directory::remove(&self.db, room, id, actor).await
    }
}
