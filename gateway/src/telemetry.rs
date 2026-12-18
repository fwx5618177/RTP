//! Per-call counters live on the media task. Only snapshots enter the bounded
//! queue. Database round trips, JSON, logging and notifications happen off it.
mod api;
mod logs;
mod metrics;
mod notify;
mod quality;
pub(crate) mod timing;

use crate::store::Statement;
use crate::store::Store;
pub use api::routes;
use quality::{Issue, Packets, Quality, Receiver, Thresholds};
use serde_json::{Value, json};
use std::{
    env, io,
    ops::RangeInclusive,
    str::FromStr,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};

struct Monitor {
    timing: Option<timing::Timing>,
    tx: mpsc::Sender<Message>,
    interval: Duration,
    retention: i32,
    thresholds: Thresholds,
    logs: Option<logs::Log>,
    dropped: AtomicU64,
}

static MONITOR: OnceLock<Monitor> = OnceLock::new();

fn setting<T: FromStr + PartialOrd>(
    key: &str,
    default: T,
    bounds: RangeInclusive<T>,
) -> io::Result<T> {
    match env::var(key) {
        Err(env::VarError::NotPresent) => Ok(default),
        value => value
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| bounds.contains(n))
            .ok_or_else(|| io::Error::other(format!("invalid {key}"))),
    }
}

pub fn init(db: Store, node: String) -> io::Result<()> {
    let notify = notify::Notifier::load()?;
    let (tx, rx) = mpsc::channel(8192);
    MONITOR
        .set(Monitor {
            timing: (setting("MEDIA_WORKER_TIMING", 0u8, 0..=1)? == 1).then(timing::Timing::new),
            tx,
            interval: Duration::from_secs(setting("RTP_STATS_INTERVAL_SECS", 5, 1..=60)?),
            retention: setting("RTP_STATS_RETENTION_DAYS", 30, 1..=3650)?,
            thresholds: Thresholds::load()?,
            logs: logs::Log::load()?,
            dropped: AtomicU64::new(0),
        })
        .map_err(|_| io::Error::other("telemetry already started"))?;
    tokio::spawn(worker(db, node, rx, notify));
    if let Some(timer) = timing::active() {
        tokio::spawn(timer.watch_runtime(false));
    }
    Ok(())
}

pub async fn shutdown() {
    if let Some(timing) = timing::active() {
        timing.report();
    }
    let Some(monitor) = MONITOR.get() else { return };
    let (tx, rx) = oneshot::channel();
    let flush = async {
        if monitor.tx.send(Message::Stop(tx)).await.is_ok() {
            let _ = rx.await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(5), flush)
        .await
        .is_err()
    {
        eprintln!("telemetry shutdown timed out");
    }
}

struct Session {
    id: String,
    call_id: String,
    room: u16,
    protocol: &'static str,
    direction: &'static str,
    started_ms: u64,
}

struct Observation {
    session: Arc<Session>,
    elapsed_ms: u64,
    state: &'static str,
    event: &'static str,
    reason: Option<&'static str>,
    packets: Packets,
    quality: Option<Quality>,
    issues: Vec<Issue>,
    alert: bool,
}

impl Observation {
    fn record(&self, node: &str) -> Value {
        let s = &self.session;
        json!({
            "sessionId": s.id, "callId": s.call_id, "roomId": s.room.to_string(),
            "nodeId":node, "protocol":s.protocol, "direction":s.direction,
            "startedMs":s.started_ms, "durationMs":self.elapsed_ms,
            "timestampMs":s.started_ms + self.elapsed_ms, "state":self.state,
            "event":self.event, "reason":self.reason, "packets":self.packets,
            "quality":self.quality, "issues":self.issues,
            "level":if self.alert || self.reason.is_some() { "warning" } else { "info" },
        })
    }
}

enum Message {
    Record(Observation),
    Stop(oneshot::Sender<()>),
}

pub struct CallStats {
    session: Arc<Session>,
    start: Instant,
    last: Instant,
    state: &'static str,
    failure: Option<&'static str>,
    receiver: Receiver,
    packets: Packets,
    previous: Packets,
    rtt: Option<Duration>,
    issues: Vec<&'static str>,
    // Reserve the last event on admission. Samples may be shed under load
    // but BYE, timeout, transport error and task cancellation must finalize.
    final_slot: Option<mpsc::OwnedPermit<Message>>,
}

impl CallStats {
    pub fn new(
        call_id: &str,
        room: u16,
        protocol: &'static str,
        direction: &'static str,
        state: &'static str,
    ) -> Self {
        let now = Instant::now();
        let mut stats = Self {
            session: Arc::new(Session {
                id: format!("{:032x}", rand::random::<u128>()),
                call_id: call_id.to_owned(),
                room,
                protocol,
                direction,
                started_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
            }),
            start: now,
            last: now,
            state,
            failure: None,
            receiver: Receiver::default(),
            packets: Packets::default(),
            previous: Packets::default(),
            rtt: None,
            issues: Vec::new(),
            final_slot: MONITOR
                .get()
                .and_then(|m| m.tx.clone().try_reserve_owned().ok()),
        };
        stats.emit(state, false);
        stats
    }

    pub fn state(&mut self, state: &'static str) {
        if self.state != state {
            self.state = state;
            self.emit(state, false);
        }
    }

    pub fn fail(&mut self, reason: &'static str) {
        self.failure = Some(reason);
    }

    pub fn received(&mut self, seq: u16, ts: u32, hz: u32, at: Instant) {
        self.receiver.record(&mut self.packets, seq, ts, hz, at);
    }

    pub fn jitter_ms(&self) -> f64 {
        self.receiver.jitter_ms
    }

    pub fn sent(&mut self) {
        self.packets.sent += 1;
    }

    pub fn rtt(&mut self, rtt: Option<Duration>) {
        if rtt.is_some() {
            self.rtt = rtt;
        }
    }

    pub fn reset_source(&mut self) {
        self.receiver = Receiver::default();
    }

    pub fn renegotiated(&mut self) {
        self.emit("renegotiated", false);
        self.reset_source();
    }

    pub fn tick(&mut self) {
        if let Some(m) = MONITOR.get()
            && self.last.elapsed() >= m.interval
        {
            self.emit("sample", false);
        }
    }

    fn emit(&mut self, event: &'static str, terminal: bool) {
        let Some(m) = MONITOR.get() else { return };
        self.last = Instant::now();
        let slot = if terminal {
            self.final_slot.take()
        } else if self.final_slot.is_some() {
            m.tx.clone().try_reserve_owned().ok()
        } else {
            None
        };
        let Some(slot) = slot else {
            m.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let quality = self
            .receiver
            .sample(self.packets, self.previous, self.rtt.take());
        self.previous = self.packets;
        let issues = quality
            .as_ref()
            .map(|q| m.thresholds.issues(q))
            .unwrap_or_default();
        // Alert on a new breach, and re-arm after a good measurement.
        let alert = issues.iter().any(|i| !self.issues.contains(&i.metric));
        if quality.is_some() {
            self.issues = issues.iter().map(|i| i.metric).collect();
        }
        slot.send(Message::Record(Observation {
            session: self.session.clone(),
            elapsed_ms: self.start.elapsed().as_millis() as u64,
            state: self.state,
            event,
            reason: self.failure,
            packets: self.packets,
            quality,
            issues,
            alert,
        }));
    }
}

impl Drop for CallStats {
    fn drop(&mut self) {
        if self.state != "connected" && self.failure.is_none() {
            self.failure = Some("setup_failed");
        }
        self.state = if self.failure.is_some() {
            "failed"
        } else {
            "completed"
        };
        self.emit(self.state, true);
    }
}

async fn expire(db: &Store, instance: Option<&str>) {
    if let Err(e) = sqlx::query(db.sql(Statement::TelemetryExpire))
        .bind(instance)
        .execute(&db.pool)
        .await
    {
        eprintln!("telemetry expiry: {e}");
    }
}

async fn worker(
    db: Store,
    node: String,
    mut rx: mpsc::Receiver<Message>,
    notify: notify::Notifier,
) {
    let m = MONITOR.get().unwrap();
    let instance = format!("{:032x}", rand::random::<u128>());
    let (notices, notifier) = notify.start();
    let log = m.logs.clone().map(logs::Log::start);
    let mut cleanup = tokio::time::interval(Duration::from_secs(60));
    cleanup.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut batch = Vec::with_capacity(128);
    let mut stopping = None;
    while stopping.is_none() {
        tokio::select! {
            _ = cleanup.tick() => {
                expire(&db, None).await;
                if let Err(e) = sqlx::query(db.sql(Statement::TelemetryPurge)).bind(m.retention).execute(&db.pool).await {
                    eprintln!("telemetry purge: {e}");
                }
                continue;
            }
            _ = rx.recv_many(&mut batch, 128) => {}
        }
        let mut records = Vec::with_capacity(batch.len());
        for msg in batch.drain(..) {
            let obs = match msg {
                Message::Record(obs) => obs,
                Message::Stop(done) => {
                    stopping = Some(done);
                    continue;
                }
            };
            let record = obs.record(&node);
            if obs.event != "sample" || obs.alert {
                eprintln!("{record}");
            }
            if let Some((tx, _)) = &log
                && tx.try_send(record.to_string()).is_err()
            {
                m.dropped.fetch_add(1, Ordering::Relaxed);
            }
            if obs.alert && notices.try_send(record.to_string()).is_err() {
                m.dropped.fetch_add(1, Ordering::Relaxed);
            }
            records.push(record);
        }
        if !records.is_empty()
            && let Err(e) = sqlx::query(db.sql(Statement::TelemetryRecord))
                .bind(sqlx::types::Json(&records))
                .bind(&instance)
                .execute(&db.pool)
                .await
        {
            m.dropped.fetch_add(records.len() as u64, Ordering::Relaxed);
            eprintln!("telemetry persistence: {e}");
        }
    }
    expire(&db, Some(&instance)).await;
    drop(notices);
    if let Some((tx, task)) = log {
        drop(tx);
        let _ = task.await;
    }
    let _ = notifier.await;
    if let Some(done) = stopping {
        let _ = done.send(());
    }
}
