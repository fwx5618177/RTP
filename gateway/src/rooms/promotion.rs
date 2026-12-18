//! Batch simultaneous hot failovers. The first task for each group keeps
//! ownership of the primed socket. Only the route change is batched.
use crate::{
    media::{Engine, GroupHold, HOLD_BATCH, HOLD_PIPELINES, PROMOTION_LANES},
    store::{Statement, Store},
    telemetry::timing,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};

const ROOM_BATCH: usize = HOLD_BATCH * HOLD_PIPELINES;
const COMMIT_LIMIT: Duration = Duration::from_millis(50);
// The room locks, reservations and SQL commit share one transaction.
// Leave time to publish already-confirmed rooms even if a sibling stalls.
const COMMIT_MARGIN: Duration = Duration::from_millis(15);

enum Outcome {
    Committed,
    Contended,
}

struct Request {
    room: i32,
    member: i64,
    generation: i64,
    target: String,
    mirror: Option<GroupHold>,
    reply: oneshot::Sender<Outcome>,
}

impl Request {
    fn plan(&self) -> Value {
        json!({"room":self.room,"member":self.member,"generation":self.generation,"target":self.target})
    }
}

#[derive(Clone)]
pub(super) struct Promotions(mpsc::Sender<Request>);
impl Promotions {
    pub fn start(db: Store, engine: Arc<Engine>, node: String) -> Self {
        Self::dispatch(move |lane, batch| {
            let db = db.clone();
            let engine = engine.clone();
            let node = node.clone();
            async move {
                // A slow standby cannot hold unrelated room locks indefinitely.
                if let Ok(Err(e)) =
                    timeout(COMMIT_LIMIT, commit(&db, &engine, &node, lane, batch)).await
                {
                    eprintln!("media promotion: {e}");
                }
            }
        })
    }

    fn dispatch<F>(
        apply: impl Fn(usize, BTreeMap<i32, Request>) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<Request>(512);
        let queue = Arc::new(tokio::sync::Mutex::new(rx));
        let apply = Arc::new(apply);
        for lane in 0..PROMOTION_LANES {
            let queue = queue.clone();
            let apply = apply.clone();
            tokio::spawn(async move {
                let mut requests = Vec::with_capacity(ROOM_BATCH);
                loop {
                    // Only dequeue under the mutex. Reservations, row locks
                    // and commits on other lanes must progress independently.
                    if queue
                        .lock()
                        .await
                        .recv_many(&mut requests, ROOM_BATCH)
                        .await
                        == 0
                    {
                        break;
                    }
                    let mut batch = BTreeMap::new();
                    for request in requests.drain(..) {
                        if !request.reply.is_closed() {
                            batch.entry(request.room).or_insert(request);
                        }
                    }
                    if !batch.is_empty() {
                        apply(lane, batch).await;
                    }
                }
            });
        }
        Self(tx)
    }

    pub async fn promote(
        &self,
        room: u16,
        member: i64,
        generation: i64,
        target: &str,
        mirror: Option<GroupHold>,
    ) -> bool {
        // The caller races this entire future against the post-commit
        // notification. Never occupy a pool connection waiting for a
        // competing promotion, or extend the original caller deadline.
        let until = Instant::now() + COMMIT_LIMIT + Duration::from_millis(5);
        let mut delay = Duration::from_millis(5);
        while Instant::now() < until {
            let (reply, done) = oneshot::channel();
            if self
                .0
                .try_send(Request {
                    room: i32::from(room),
                    member,
                    generation,
                    target: target.to_owned(),
                    mirror: mirror.clone(),
                    reply,
                })
                .is_err()
            {
                return false;
            }
            match timeout_at(until, done).await {
                Ok(Ok(Outcome::Committed)) => return true,
                Ok(Ok(Outcome::Contended)) => {
                    // The lock can also belong to a join or a transaction
                    // that rolls back. Rejoin the batch if no event arrives.
                    tokio::time::sleep_until((Instant::now() + delay).min(until)).await;
                    delay *= 2;
                }
                _ => return false,
            }
        }
        false
    }
}

// A complete RTMH response is authoritative, including partial or total
// refusal. Only retry transport failures on the authenticated mirror links.
// Both paths reserve an idempotent total, never an additional seat count.
async fn confirm_chunk(
    pipeline: impl Future<Output = io::Result<Vec<u16>>>,
    mirrors: Option<Vec<impl Future<Output = Option<u16>> + Send + 'static>>,
    until: Instant,
) -> Vec<u16> {
    if Instant::now() >= until {
        return Vec::new();
    }
    let Some(mirrors) = mirrors else {
        return timeout_at(until, pipeline)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
    };
    let fast = (Instant::now() + Duration::from_millis(6)).min(until);
    match timeout_at(fast, pipeline).await {
        Ok(Ok(held)) => return held,
        Ok(Err(error))
            if !matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::HostUnreachable
            ) =>
        {
            return Vec::new();
        }
        _ => {}
    }
    if Instant::now() >= until {
        return Vec::new();
    }
    let mut pending = JoinSet::new();
    for mirror in mirrors {
        pending.spawn(mirror);
    }
    let mut held = Vec::new();
    // Once the shared deadline expires, dropping the set cancels only
    // outstanding holds. Late replies are drained by the room socket.
    while let Ok(Some(result)) = timeout_at(until, pending.join_next()).await {
        if let Ok(Some(room)) = result {
            held.push(room);
        }
    }
    held
}

async fn commit(
    db: &Store,
    engine: &Arc<Engine>,
    node: &str,
    lane: usize,
    mut batch: BTreeMap<i32, Request>,
) -> sqlx::Result<()> {
    let until = Instant::now() + (COMMIT_LIMIT - COMMIT_MARGIN);
    let timer = timing::active();
    let stamp = || timer.map_or(0, timing::Timing::now);
    let started = stamp();
    let mut session = db.session();
    let mut tx = session.begin().await?;
    let requested: Vec<_> = batch.keys().copied().collect();
    let locked = sqlx::query_scalar::<_, i32>(db.sql(Statement::RoomsLockHot))
        .bind(&requested)
        .fetch_all(&mut *tx)
        .await?;
    let acquired = stamp();
    if locked.len() != requested.len() {
        for room in requested {
            if locked.binary_search(&room).is_err()
                && let Some(request) = batch.remove(&room)
            {
                let _ = request.reply.send(Outcome::Contended);
            }
        }
    }
    batch.retain(|_, r| !r.reply.is_closed());
    if batch.is_empty() {
        return Ok(());
    }
    let counts = sqlx::query_as::<_, (i32, i64)>(db.sql(Statement::RoomsHotSeats))
        .bind(Value::Array(batch.values().map(Request::plan).collect()))
        .bind(node)
        .fetch_all(&mut *tx)
        .await?;
    let counted = stamp();
    let mut targets = BTreeMap::<&str, Vec<(u16, u8)>>::new();
    for (room, seats) in counts {
        if let Ok(seats) = u8::try_from(seats)
            && !batch[&room].reply.is_closed()
        {
            targets
                .entry(&batch[&room].target)
                .or_default()
                .push((room as u16, seats));
        }
    }
    let mut reservations = JoinSet::new();
    for (target, rooms) in targets {
        for (index, chunk) in rooms.chunks(HOLD_BATCH).enumerate() {
            let engine = engine.clone();
            let target = target.to_owned();
            let requests = chunk.to_vec();
            let index = lane * HOLD_PIPELINES + index;
            let mirrors = chunk
                .iter()
                .map(|&(room, count)| {
                    let link = batch[&i32::from(room)].mirror.clone()?;
                    Some(async move { link.reserve(count).await.ok().map(|()| room) })
                })
                .collect();
            reservations.spawn(async move {
                let pipeline = engine.reserve_batch(&target, index, &requests);
                confirm_chunk(pipeline, mirrors, until).await
            });
        }
    }
    let mut eligible = Vec::new();
    while let Some(result) = reservations.join_next().await {
        if let Ok(rooms) = result {
            for room in rooms {
                let request = &batch[&i32::from(room)];
                if !request.reply.is_closed() {
                    eligible.push(request.plan());
                }
            }
        }
    }
    if eligible.is_empty() {
        return Ok(());
    }
    let reserved = stamp();
    let changed = sqlx::query_scalar::<_, i32>(db.sql(Statement::RoomsPromote))
        .bind(Value::Array(eligible))
        .bind(node)
        .fetch_all(&mut *tx)
        .await?;
    let updated = stamp();
    tx.commit().await?;
    if let Some(timer) = timer {
        timer.promotion(
            changed.len(),
            [started, acquired, counted, reserved, updated, stamp()],
        );
    }
    for room in changed {
        if let Some(request) = batch.remove(&room) {
            let _ = request.reply.send(Outcome::Committed);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::store::{Statement, Store};
    use serde_json::json;
    use sqlx::query;

    #[tokio::test]
    async fn contention_retries_the_same_generation_only_until_a_definitive_reply() {
        use super::{Outcome, Promotions};
        use tokio::sync::mpsc;
        for success in [true, false] {
            let (tx, mut queue) = mpsc::channel(1);
            let client =
                tokio::spawn(
                    async move { Promotions(tx).promote(42, 123, 7, "backup", None).await },
                );
            let first = queue.recv().await.unwrap();
            let plan = first.plan();
            assert!(first.reply.send(Outcome::Contended).is_ok());
            let retry = queue.recv().await.unwrap();
            assert_eq!(retry.plan(), plan);
            if success {
                assert!(retry.reply.send(Outcome::Committed).is_ok());
            } else {
                // Rejection or a cancelled transaction closes the reply.
                drop(retry);
            }
            assert_eq!(client.await.unwrap(), success);
            assert!(queue.recv().await.is_none());
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database and MEDIA_TOKEN"]
    async fn a_locked_room_retries_in_batches_without_claiming_a_commit() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };
        use tokio::time::{Duration, timeout};
        let room = 63005_i32;
        let db = Store::open(&std::env::var("RTP_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        let engine = Arc::new(crate::media::Engine::from_env().unwrap());
        query(db.sql(Statement::RoomsInsert))
            .bind(room)
            .bind("locked")
            .bind("gate")
            .bind(2_i32)
            .bind(false)
            .bind(json!({}))
            .execute(&db.pool)
            .await
            .unwrap();
        let mut owner = db.pool.begin().await.unwrap();
        query(db.sql(Statement::RoomsLockHot))
            .bind(vec![room])
            .fetch_one(&mut *owner)
            .await
            .unwrap();
        let tries = Arc::new(AtomicUsize::new(0));
        let attempts = tries.clone();
        let reader = db.clone();
        let queue = super::Promotions::dispatch(move |lane, batch| {
            let (reader, engine, attempts) = (reader.clone(), engine.clone(), attempts.clone());
            async move {
                super::commit(&reader, &engine, "peer", lane, batch)
                    .await
                    .unwrap();
                attempts.fetch_add(1, Relaxed);
            }
        });
        let result = timeout(
            Duration::from_millis(500),
            queue.promote(room as u16, 1, 1, "backup", None),
        )
        .await;
        query(db.sql(Statement::RoomsDelete))
            .bind(room)
            .execute(&mut *owner)
            .await
            .unwrap();
        owner.commit().await.unwrap();
        assert!(!result.expect("contention must not renew the caller's deadline"));
        assert!(
            (2..=5).contains(&tries.load(Relaxed)),
            "expected bounded batch retries"
        );
    }

    async fn mirror(room: u16, accepted: Option<bool>) -> Option<u16> {
        match accepted {
            Some(allow) => allow.then_some(room),
            None => std::future::pending().await,
        }
    }

    #[tokio::test]
    async fn a_stalled_mirror_cannot_cancel_other_confirmations_in_its_chunk() {
        use tokio::time::{Duration, Instant, timeout};
        let mirrors = vec![
            mirror(1, Some(true)),
            mirror(2, None),
            mirror(3, Some(false)),
        ];
        let reservation = super::confirm_chunk(
            std::future::pending(),
            Some(mirrors),
            Instant::now() + Duration::from_millis(35),
        );
        let held = timeout(Duration::from_millis(150), reservation)
            .await
            .expect("one missing reply stalled the whole batch");
        assert_eq!(held, [1]);
    }

    #[tokio::test]
    async fn unresponsive_legacy_pipeline_does_not_block_the_other_chunks() {
        use tokio::time::{Duration, Instant, timeout};
        let mirrors = None::<Vec<std::future::Pending<Option<u16>>>>;
        let reservation = super::confirm_chunk(
            std::future::pending(),
            mirrors,
            Instant::now() + Duration::from_millis(35),
        );
        let held = timeout(Duration::from_millis(150), reservation)
            .await
            .expect("stalled pipeline outlived the reservation phase");
        assert!(held.is_empty());
    }

    #[tokio::test]
    async fn only_a_transport_failure_may_retry_the_pipeline_on_the_mirror() {
        use tokio::time::{Duration, Instant};
        for (reply, expected) in [
            (Ok(vec![2]), vec![2]),
            (Ok(vec![]), vec![]),
            (Err(std::io::ErrorKind::PermissionDenied.into()), vec![]),
            (Err(std::io::ErrorKind::InvalidData.into()), vec![]),
            (Err(std::io::ErrorKind::ConnectionReset.into()), vec![1]),
        ] {
            let held = super::confirm_chunk(
                async { reply },
                Some(vec![mirror(1, Some(true)), mirror(2, Some(false))]),
                Instant::now() + Duration::from_millis(35),
            )
            .await;
            assert_eq!(held, expected);
        }
    }

    #[tokio::test]
    async fn blocked_reservations_do_not_serialize_independent_rooms() {
        use tokio::{
            sync::{mpsc, oneshot},
            time::{Duration, timeout},
        };
        let (entered, mut progress) = mpsc::unbounded_channel();
        let queue = super::Promotions::dispatch(move |lane, batch| {
            let entered = entered.clone();
            async move {
                let (release, wait) = oneshot::channel();
                entered.send((lane, release)).unwrap();
                let _ = wait.await;
                for r in batch.into_values() {
                    let _ = r.reply.send(super::Outcome::Committed);
                }
            }
        });
        let enqueue = |room| {
            let (reply, done) = oneshot::channel();
            queue
                .0
                .try_send(super::Request {
                    room,
                    member: 1,
                    generation: 1,
                    target: "backup".into(),
                    mirror: None,
                    reply,
                })
                .unwrap();
            done
        };
        let mut first = enqueue(1);
        let (a, blocked) = progress.recv().await.unwrap();
        let second = enqueue(2);
        let (b, release) = timeout(Duration::from_millis(200), progress.recv())
            .await
            .expect("unrelated room waited for a stalled hold")
            .unwrap();
        assert_ne!(a, b);
        let third = enqueue(3);
        tokio::task::yield_now().await;
        assert!(progress.try_recv().is_err());
        release.send(()).unwrap();
        second.await.unwrap();
        assert!(matches!(
            first.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let (c, finish) = progress.recv().await.unwrap();
        assert_eq!(b, c);
        finish.send(()).unwrap();
        third.await.unwrap();
        blocked.send(()).unwrap();
        first.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database"]
    async fn hot_routes_exclude_wrong_owners_and_stale_generations() {
        let db = Store::open(&std::env::var("RTP_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        let mut tx = db.pool.begin().await.unwrap();
        for room in [63001_i32, 63002, 63003] {
            query(db.sql(Statement::RoomsInsert))
                .bind(room)
                .bind("test")
                .bind("gate")
                .bind(4_i32)
                .bind(false)
                .bind(json!({}))
                .execute(&mut *tx)
                .await
                .unwrap();
            query(db.sql(Statement::RoomsAssign))
                .bind(room)
                .bind("a")
                .bind(None::<String>)
                .execute(&mut *tx)
                .await
                .unwrap();
            for id in 1..=2 {
                query(db.sql(Statement::RoomsJoin))
                    .bind(i64::from(room) * 10 + id)
                    .bind(room)
                    .bind(id.to_string())
                    .bind("test")
                    .bind("sip")
                    .bind(None::<i64>)
                    .bind(false)
                    .bind("gateway")
                    .bind(None::<String>)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
        }
        let rooms = vec![63001_i32, 63002, 63003];
        let locked = sqlx::query_scalar::<_, i32>(db.sql(Statement::RoomsLockHot))
            .bind(&rooms)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(locked, rooms);
        let plans = json!([
          {"room":63001,"member":630011,"generation":1,"target":"b"},
          {"room":63002,"member":630021,"generation":3,"target":"b"},
          {"room":63003,"member":630012,"generation":1,"target":"b"}
        ]);
        let seats = sqlx::query_as::<_, (i32, i64)>(db.sql(Statement::RoomsHotSeats))
            .bind(&plans)
            .bind("gateway")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(seats, [(63001, 2)]);
        let recording = "123456789abcdef0123456789abcdef0";
        query(db.sql(Statement::RecordingBegin))
            .bind(recording)
            .bind(63001_i32)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        // A different writer generation cannot renew or finalize the file.
        assert!(
            query(db.sql(Statement::RecordingPulse))
                .bind(recording)
                .bind(1_i64)
                .fetch_optional(&mut *tx)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            query(db.sql(Statement::RecordingFinish))
                .bind(recording)
                .bind("failed")
                .bind(json!([]))
                .bind(0_i64)
                .bind(1_i64)
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected(),
            0
        );
        for expected in [vec![63001_i32], vec![]] {
            let changed = sqlx::query_scalar::<_, i32>(db.sql(Statement::RoomsPromote))
                .bind(json!([plans[0]]))
                .bind("gateway")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
            assert_eq!(changed, expected);
        }
        // Reuse of a room number or a lease belonging to a different
        // room must not authorize a recording after the route changes.
        for (member, expected) in [
            (630021_i64, None),
            (630011, Some(Some("b".to_owned()))),
            (630011, Some(None)),
        ] {
            let next = sqlx::query_scalar::<_, Option<String>>(db.sql(Statement::RecordingFollow))
                .bind(recording)
                .bind(vec![member])
                .bind(0_i64)
                .fetch_optional(&mut *tx)
                .await
                .unwrap();
            assert_eq!(next, expected);
        }
        // Even with the same room UUID, turnover during tap setup cannot
        // extend the old recording to an entirely different conversation.
        for id in [630011_i64, 630012] {
            query(db.sql(Statement::RoomsLeave))
                .bind(63001_i32)
                .bind(id)
                .bind(None::<i64>)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        query(db.sql(Statement::RoomsJoin))
            .bind(630013_i64)
            .bind(63001_i32)
            .bind("new")
            .bind("new")
            .bind("sip")
            .bind(None::<i64>)
            .bind(false)
            .bind("gateway")
            .bind(None::<String>)
            .execute(&mut *tx)
            .await
            .unwrap();
        let roster = sqlx::query_scalar::<_, Vec<i64>>(db.sql(Statement::RecordingPulse))
            .bind(recording)
            .bind(0_i64)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert!(roster.is_empty());
        query(db.sql(Statement::RecordingStop))
            .bind(recording)
            .execute(&mut *tx)
            .await
            .unwrap();
        let stopped = query(db.sql(Statement::RecordingFollow))
            .bind(recording)
            .bind(vec![630011_i64])
            .bind(0_i64)
            .fetch_optional(&mut *tx)
            .await
            .unwrap();
        assert!(stopped.is_none());
        tx.rollback().await.unwrap();
    }
}
