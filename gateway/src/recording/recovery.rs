//! PostgreSQL fences a previous writer's control messages. The shared
//! filesystem lock also covers draining buffered PCM and finalizing headers.
use super::{Config, Engine, Recorder, Statement, Store, record};
use std::{fs::File, io, path::Path, sync::Arc, time::Duration};
use tokio::time::{MissedTickBehavior, interval, timeout};

pub(super) struct Writer {
    pub dir: std::path::PathBuf,
    _lock: File,
}

impl Writer {
    pub async fn acquire(root: &Path, id: &str, create: bool) -> io::Result<Arc<Self>> {
        let dir = root.join(id);
        tokio::task::spawn_blocking(move || {
            if dir.canonicalize()? != dir {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let lock = dir.join(".writer");
            if !create && !lock.symlink_metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let file = File::options()
                .read(true)
                .write(true)
                .create_new(create)
                .open(lock)?;
            file.try_lock().map_err(io::Error::from)?;
            if create {
                super::wav::initialize(&dir)?;
            }
            Ok(Arc::new(Self { dir, _lock: file }))
        })
        .await
        .map_err(io::Error::other)?
    }
}

pub(super) async fn watch(db: Store, engine: Arc<Engine>, config: Config) {
    let mut timer = interval(Duration::from_millis(400));
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        let candidates = sqlx::query_as::<_, (String, i32, i64)>(db.sql(Statement::RecordingStale))
            .fetch_all(&db.pool)
            .await;
        let Ok(candidates) = candidates else { continue };
        for (id, room, epoch) in candidates {
            let Ok(room) = u16::try_from(room) else {
                continue;
            };
            let recorder = Recorder {
                db: db.clone(),
                id,
                room,
                epoch: epoch + 1,
                engine: engine.clone(),
                key: config.key.clone(),
            };
            // A live writer can be waiting on the mixer or flushing
            // files. An expired heartbeat alone never transfers ownership.
            let Ok(writer) = Writer::acquire(&config.root, &recorder.id, false).await else {
                continue;
            };
            tokio::spawn(async move {
                match timeout(Duration::from_secs(3), claim(&recorder)).await {
                    Ok(Ok(Some((socket, offset)))) => {
                        record(recorder, writer, socket, offset).await
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(e)) => eprintln!("recording {} recovery: {e}", recorder.id),
                    Err(_) => eprintln!("recording {} recovery timed out", recorder.id),
                }
            });
        }
    }
}

async fn claim(recorder: &Recorder) -> io::Result<Option<(Option<super::MediaSocket>, u64)>> {
    let mut session = recorder.db.session();
    let mut tx = session.begin().await.map_err(io::Error::other)?;
    let row =
        sqlx::query_as::<_, (Option<String>, i64)>(recorder.db.sql(Statement::RecordingRecover))
            .bind(&recorder.id)
            .bind(recorder.epoch - 1)
            .fetch_optional(&mut *tx)
            .await
            .map_err(io::Error::other)?;
    let Some((address, ticks)) = row else {
        return Ok(None);
    };
    let socket = if let Some(address) = address {
        Some(
            recorder
                .engine
                .listen_room(&address, recorder.room, &recorder.key)
                .await?,
        )
    } else {
        // A stop requested after the crash may seal the prior checkpoint,
        // but must never open an additional recording tap.
        None
    };
    tx.commit().await.map_err(io::Error::other)?;
    Ok(Some((socket, ticks as u64)))
}
