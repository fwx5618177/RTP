//! Explicit administrator-initiated recording. A read-only mixer tap is
//! scoped to one live room incarnation. The media clock never waits for disk.
mod recovery;
mod wav;
use crate::{
    api::Response,
    media::{Engine, MediaSocket},
    rooms::Rooms,
    store::{Error, Statement, Store},
};
use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{StatusCode as Code, header},
    routing::{get, post},
};
use recovery::Writer;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, env, io, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::AsyncReadExt,
    sync::mpsc,
    time::{Instant, timeout},
};
use tokio_util::io::ReaderStream;

const MAX_TICKS: u64 = 4 * 3600 * 50;
#[derive(Clone)]
struct Config {
    root: PathBuf,
    key: String,
}
type Settings = Arc<Option<Config>>;
pub fn routes(db: Store, engine: Arc<Engine>) -> io::Result<Router<Rooms>> {
    let key = env::var("MEDIA_RECORD_TOKEN").unwrap_or_default();
    let config = if key.is_empty() {
        None
    } else {
        if key.trim().is_empty()
            || key.len() > 255
            || Some(&key) == env::var("MEDIA_TOKEN").ok().as_ref()
        {
            return Err(io::Error::other(
                "recording requires a separate MEDIA_RECORD_TOKEN (1..255 bytes)",
            ));
        }
        let root = PathBuf::from(
            env::var_os("RTP_RECORDING_DIR")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| io::Error::other("set RTP_RECORDING_DIR"))?,
        );
        std::fs::create_dir_all(&root)?;
        Some(Config {
            root: root.canonicalize()?,
            key,
        })
    };
    if let Some(settings) = &config {
        tokio::spawn(recovery::watch(db, engine, settings.clone()));
    }
    Ok(Router::new()
        .route("/api/recordings", get(list).post(start))
        .route("/api/recordings/{id}/stop", post(stop))
        .route("/api/recordings/{id}/{file}", get(download))
        .layer(Extension(Arc::new(config))))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    room_id: u16,
}
async fn start(
    State(rooms): State<Rooms>,
    Extension(db): Extension<Store>,
    Extension(config): Extension<Settings>,
    Json(req): Json<Request>,
) -> Result<(Code, Json<Value>), Code> {
    let config = config.as_ref().as_ref().ok_or(Code::SERVICE_UNAVAILABLE)?;
    if req.room_id == 0 {
        return Err(Code::BAD_REQUEST);
    }
    let id = hex::encode(rand::random::<[u8; 16]>());
    let dir = config.root.join(&id);
    let mut session = db.session();
    let mut tx = session.begin().await.map_err(Error::from)?;
    // Serialize the first tap with assignment and planned rebalancing.
    sqlx::query(db.sql(Statement::RoomsLock))
        .bind(i32::from(req.room_id))
        .fetch_optional(&mut *tx)
        .await
        .map_err(Error::from)?
        .ok_or(Code::CONFLICT)?;
    let address: String = sqlx::query_scalar(db.sql(Statement::RecordingBegin))
        .bind(&id)
        .bind(i32::from(req.room_id))
        .fetch_optional(&mut *tx)
        .await
        .map_err(Error::from)?
        .ok_or(Code::CONFLICT)?;
    let socket = rooms
        .engine
        .listen_room(&address, req.room_id, &config.key)
        .await
        .map_err(|_| Code::BAD_GATEWAY)?;
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(&dir)
        .await
        .map_err(|_| Code::INSUFFICIENT_STORAGE)?;
    let writer = Writer::acquire(&config.root, &id, true)
        .await
        .map_err(|_| Code::INSUFFICIENT_STORAGE)?;
    tx.commit().await.map_err(Error::from)?;
    drop(session);
    let recorder = Recorder {
        db,
        id: id.clone(),
        epoch: 0,
        room: req.room_id,
        engine: rooms.engine,
        key: config.key.clone(),
    };
    tokio::spawn(record(recorder, writer, Some(socket), 0));
    Ok((
        Code::CREATED,
        Json(json!({"id":id,"roomId":req.room_id,"state":"running"})),
    ))
}

#[derive(Deserialize)]
struct Page {
    limit: Option<u32>,
    offset: Option<u32>,
}
async fn list(Extension(db): Extension<Store>, Query(page): Query<Page>) -> Response {
    let items = sqlx::query_scalar(db.sql(Statement::RecordingList))
        .bind(i64::from(page.limit.unwrap_or(100).clamp(1, 500)))
        .bind(i64::from(page.offset.unwrap_or_default()))
        .fetch_all(&db.pool)
        .await
        .map_err(Error::from)?;
    Ok(Json(Value::Array(items)))
}

async fn stop(Extension(db): Extension<Store>, Path(id): Path<String>) -> Result<Code, Code> {
    let changed = sqlx::query(db.sql(Statement::RecordingStop))
        .bind(id)
        .execute(&db.pool)
        .await
        .map_err(Error::from)?;
    if changed.rows_affected() == 1 {
        Ok(Code::ACCEPTED)
    } else {
        Err(Code::NOT_FOUND)
    }
}

async fn download(
    Extension(config): Extension<Settings>,
    Extension(db): Extension<Store>,
    Path((id, file)): Path<(String, String)>,
) -> Result<axum::response::Response, Code> {
    let cfg = config.as_ref().as_ref().ok_or(Code::SERVICE_UNAVAILABLE)?;
    if id.len() != 32
        || !id.bytes().all(|x| x.is_ascii_hexdigit())
        || !(file == "mix.wav"
            || file
                .strip_suffix(".wav")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())))
    {
        return Err(Code::NOT_FOUND);
    }
    let allowed: bool = sqlx::query_scalar(db.sql(Statement::RecordingDownload))
        .bind(&id)
        .bind(&file)
        .fetch_one(&db.pool)
        .await
        .map_err(Error::from)?;
    if !allowed {
        return Err(Code::NOT_FOUND);
    }
    let path = cfg.root.join(&id).join(&file);
    if tokio::fs::canonicalize(&path).await.as_ref().ok() != Some(&path) {
        return Err(Code::NOT_FOUND);
    }
    let input = tokio::fs::File::open(path)
        .await
        .map_err(|_| Code::NOT_FOUND)?;
    axum::response::Response::builder()
        .header(header::CONTENT_TYPE, "audio/wav")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{id}-{file}\""),
        )
        .header(header::CACHE_CONTROL, "private, no-store")
        .body(Body::from_stream(ReaderStream::new(input)))
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)
}

struct Tick {
    sequence: u64,
    tracks: Vec<(u64, Vec<u8>)>,
}
async fn read_tick(socket: &mut MediaSocket) -> io::Result<Option<Tick>> {
    let mut seq = [0; 8];
    if socket.read(&mut seq[..1]).await? == 0 {
        return Ok(None);
    }
    socket.read_exact(&mut seq[1..]).await?;
    let sequence = u64::from_be_bytes(seq);
    if sequence >= MAX_TICKS {
        return Ok(None);
    }
    let count = socket.read_u8().await? as usize;
    if !(1..=crate::rooms::MAX_MEMBERS).contains(&count) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut tracks = Vec::with_capacity(count + 1);
    let mut mix = vec![0; 3840];
    socket.read_exact(&mut mix).await?;
    tracks.push((0, mix));
    for _ in 0..count {
        let id = socket.read_u64().await?;
        if id == 0 || id > i64::MAX as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let size = match socket.read_u8().await? {
            1 => 320,
            2 => 3840,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        let mut pcm = vec![0; size];
        socket.read_exact(&mut pcm).await?;
        tracks.push((id, pcm));
    }
    Ok(Some(Tick { sequence, tracks }))
}

struct Recorder {
    db: Store,
    id: String,
    epoch: i64,
    room: u16,
    engine: Arc<Engine>,
    key: String,
}

impl Recorder {
    // Never reopen a tap merely because a socket closed. The database
    // must first confirm a newer committed route for this same live call.
    async fn follow(&self, participants: &HashSet<i64>) -> io::Result<Option<MediaSocket>> {
        if participants.is_empty() {
            return Ok(None);
        }
        let previous: Vec<_> = participants.iter().copied().collect();
        let mut target = None;
        loop {
            let row =
                sqlx::query_scalar::<_, Option<String>>(self.db.sql(Statement::RecordingFollow))
                    .bind(&self.id)
                    .bind(&previous)
                    .bind(self.epoch)
                    .fetch_optional(&self.db.pool)
                    .await
                    .map_err(io::Error::other)?;
            let Some(address) = row else { return Ok(None) };
            if address.is_some() {
                target = address;
            }
            if let Some(address) = &target
                && let Ok(socket) = self.engine.listen_room(address, self.room, &self.key).await
            {
                return Ok(Some(socket));
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }

    async fn pump(
        &self,
        mut socket: MediaSocket,
        tx: mpsc::Sender<Tick>,
        offset: u64,
    ) -> io::Result<()> {
        let mut participants = HashSet::new();
        let mut last = offset.checked_sub(1).map(|tick| (tick, Instant::now()));
        loop {
            let result = self
                .segment(socket, &tx, &mut participants, &mut last)
                .await;
            if matches!(result, Ok(false)) {
                return Ok(());
            }
            if let Err(ref e) = result
                && !matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                )
            {
                return result.map(drop);
            }
            match timeout(Duration::from_millis(2500), self.follow(&participants)).await {
                Ok(Ok(Some(next))) => socket = next,
                Ok(Ok(None)) => return result.map(drop),
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(io::Error::other("recording route did not recover")),
            }
        }
    }

    // Return true on transport EOF or a route change, false at the
    // recording duration limit or when the room has emptied.
    async fn segment(
        &self,
        mut socket: MediaSocket,
        tx: &mpsc::Sender<Tick>,
        participants: &mut HashSet<i64>,
        last: &mut Option<(u64, Instant)>,
    ) -> io::Result<bool> {
        let mut pulse = Instant::now();
        let mut offset = None;
        loop {
            let Some(mut tick) = timeout(Duration::from_secs(1), read_tick(&mut socket)).await??
            else {
                return Ok(true);
            };
            let now = Instant::now();
            // Engines use independent clocks. Keep gaps on the common WAV
            // timeline as silence and account for them in droppedFrames.
            let base = *offset.get_or_insert_with(|| {
                last.map_or(0, |(seq, at)| {
                    let elapsed = (now.duration_since(at).as_millis() as u64 + 10) / 20;
                    seq + elapsed.max(1)
                })
            });
            tick.sequence += base;
            if tick.sequence >= MAX_TICKS {
                return Ok(false);
            }
            let authorized = |seats: &HashSet<i64>| {
                tick.tracks[1..]
                    .iter()
                    .all(|(id, _)| seats.contains(&(*id as i64)))
            };
            if now >= pulse || !authorized(participants) {
                let renew =
                    sqlx::query_scalar::<_, Vec<i64>>(self.db.sql(Statement::RecordingPulse))
                        .bind(&self.id)
                        .bind(self.epoch)
                        .fetch_optional(&self.db.pool);
                let Some(ids) = timeout(Duration::from_secs(1), renew)
                    .await?
                    .map_err(io::Error::other)?
                else {
                    return Ok(true);
                };
                if ids.is_empty() {
                    return Ok(false);
                }
                participants.clear();
                participants.extend(ids);
                pulse = Instant::now() + Duration::from_millis(300);
                if !authorized(participants) {
                    continue;
                }
            }
            *last = Some((tick.sequence, now));
            if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(tick) {
                return Err(io::Error::other("recording writer stopped"));
            }
            if last.is_some_and(|(seq, _)| seq + 1 >= MAX_TICKS) {
                return Ok(false);
            }
        }
    }
}

async fn record(recorder: Recorder, files: Arc<Writer>, socket: Option<MediaSocket>, offset: u64) {
    let (tx, rx) = mpsc::channel(16);
    let resume = recorder.epoch != 0;
    let guard = files.clone();
    let writer = tokio::task::spawn_blocking(move || wav::save(&guard.dir, rx, resume));
    let result = match socket {
        Some(socket) => recorder.pump(socket, tx, offset).await,
        None => {
            drop(tx);
            Ok(())
        }
    };
    let Recorder { db, id, epoch, .. } = recorder;
    let saved = writer.await.map_err(io::Error::other).and_then(|v| v);
    let (state, manifest, dropped) = match result.and(saved) {
        Ok((files, gaps)) => ("ready", files, gaps),
        Err(e) => {
            eprintln!("recording {id} failed: {e}");
            ("failed", json!([]), 0)
        }
    };
    match sqlx::query(db.sql(Statement::RecordingFinish))
        .bind(&id)
        .bind(state)
        .bind(manifest)
        .bind(dropped)
        .bind(epoch)
        .execute(&db.pool)
        .await
    {
        Err(e) => eprintln!("recording {id} finalization: {e}"),
        Ok(done) if done.rows_affected() == 1 => {
            for name in [".cursor", ".writer"] {
                let _ = tokio::fs::remove_file(files.dir.join(name)).await;
            }
        }
        _ => {}
    }
}
