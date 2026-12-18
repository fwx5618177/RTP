//! Room routing is serialized by the parent row lock. Only the first gateway
//! observing a failed generation chooses a new node. Others follow its choice.
use super::{
    Rooms,
    directory::{self, Tx},
};
use crate::{
    media::{Connection, Format, GroupHold, Port, Promotion, Stream},
    store::{Error, Session, Statement},
    telemetry::timing::{self, Route},
};
use axum::http::StatusCode as Code;
use std::{
    sync::{Arc, atomic::Ordering::Relaxed},
    time::Duration,
};
use tokio::time::{sleep, timeout};

/// Pace replacement replicas only. A mass disconnect wakes one retry per
/// member, including the members that share a single TLS session.
#[derive(Default)]
pub(super) struct Rearm(tokio::sync::Mutex<std::collections::VecDeque<tokio::time::Instant>>);

impl Rearm {
    async fn wait(&self) {
        const BURST: usize = 4;
        const WINDOW: Duration = Duration::from_millis(6);
        let mut recent = self.0.lock().await;
        if recent.len() == BURST {
            let due = recent[0] + WINDOW;
            if due > tokio::time::Instant::now() {
                // Cancellation retains the slot. Record actual wake times
                // so a scheduling pause cannot release the entire backlog.
                tokio::time::sleep_until(due).await;
            }
            recent.pop_front();
        }
        recent.push_back(tokio::time::Instant::now());
    }
}

pub(super) struct Failure {
    generation: i64,
    spare: Option<Spare>,
}

struct Spare {
    address: String,
    socket: Connection,
}
impl Spare {
    fn hold(&self) -> Option<GroupHold> {
        match &self.socket {
            Connection::Group(group) if group.live() && group.primed() => group.hold.clone(),
            _ => None,
        }
    }

    fn available(&self) -> bool {
        matches!(&self.socket, Connection::Group(group) if group.live() && group.primed())
    }
}

pub(super) struct Transport {
    address: String,
    spare: Option<Spare>,
    socket: Connection,
    generation: i64,
}

// A PostgreSQL notification is visible only after COMMIT. Consume
// only the next generation for this already-primed seat. Leave planned
// handoffs and stale or unrelated announcements to regular recovery.
async fn announced(port: &Port, generation: i64, target: &str) -> Option<(i64, String)> {
    port.reassigned(generation).await;
    let mut next = port.next.lock().unwrap();
    next.take_if(|a| {
        a.generation == generation + 1
            && a.generation == port.generation.load(Relaxed)
            && a.address == target
            && a.socket.is_none()
            && !port.closed.load(Relaxed)
    })
    .map(|a| (a.generation, a.address))
}

impl Rooms {
    pub(super) async fn route(
        &self,
        tx: &mut Tx<'_>,
        room: u16,
        id: i64,
        format: Format,
        failed: Option<Failure>,
    ) -> Result<Transport, Code> {
        let db = &self.db;
        let route = sqlx::query_as::<_, (String, i64, i64, bool)>(db.sql(Statement::RoomsRoute))
            .bind(i32::from(room))
            .fetch_optional(&mut **tx)
            .await
            .map_err(Error::from)?;
        let address = route.as_ref().map(|(addr, ..)| addr.as_str());
        let move_off = route.as_ref().is_some_and(|(_, generation, ..)| {
            Some(*generation) == failed.as_ref().map(|f| f.generation)
        });
        let needed = match &route {
            Some((_, _, count, _)) if move_off => *count as usize,
            // An extra join during a move must expand the hold first. A
            // recovering member already owns one of the reserved seats.
            Some((_, _, count, true)) if failed.is_none() => *count as usize + 1,
            _ => 1,
        };
        let new_member = failed.is_none();
        let warm = failed
            .and_then(|f| f.spare)
            .filter(|s| s.available() && (move_off || Some(s.address.as_str()) == address));
        let primary = async {
            if let Some(spare) = warm {
                if move_off {
                    // Both paths reserve the total, including occupied replicas.
                    if let Some(link) = spare.hold() {
                        let count = u8::try_from(needed).map_err(|_| Code::SERVICE_UNAVAILABLE)?;
                        timeout(Duration::from_millis(60), link.reserve(count))
                            .await
                            .map_err(|_| Code::SERVICE_UNAVAILABLE)?
                            .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
                    } else {
                        self.engine
                            .reserve(&spare.address, room, needed as u64)
                            .await
                            .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
                    }
                }
                return Ok((spare.socket, spare.address));
            }
            let (socket, selected) = timeout(
                Duration::from_secs(2),
                self.engine
                    .connect(room, id as u64, address, move_off, needed, format),
            )
            .await
            .map_err(|_| Code::SERVICE_UNAVAILABLE)?
            .map_err(|error| {
                eprintln!("media admission: {error}");
                Code::SERVICE_UNAVAILABLE
            })?;
            Ok::<_, Code>((socket, selected))
        };
        // Once the room has an owner, queue both admissions on the same
        // tick. Failure on either side rolls back the participant and peer seat.
        let ((socket, selected), spare) =
            if new_member && let Some(target) = address.and_then(|a| self.engine.standby(a)) {
                let (primary, spare) =
                    tokio::try_join!(primary, self.open_spare(room, id, target, format))?;
                (primary, Some(spare))
            } else {
                let primary = primary.await?;
                let spare = if new_member && let Some(target) = self.engine.standby(&primary.1) {
                    Some(self.open_spare(room, id, target, format).await?)
                } else {
                    None
                };
                (primary, spare)
            };
        let generation = match route {
            Some((current, version, ..)) if current == selected => version,
            _ => sqlx::query_scalar(db.sql(Statement::RoomsAssign))
                .bind(i32::from(room))
                .bind(&selected)
                .bind(None::<String>)
                .fetch_one(&mut **tx)
                .await
                .map_err(Error::from)?,
        };
        Ok(Transport {
            socket,
            generation,
            address: selected,
            spare,
        })
    }

    async fn open_spare(
        &self,
        room: u16,
        id: i64,
        target: &str,
        format: Format,
    ) -> Result<Spare, Code> {
        let (socket, _) = self
            .engine
            .connect(room, id as u64, Some(target), false, 1, format)
            .await
            .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
        Ok(Spare {
            address: target.to_owned(),
            socket,
        })
    }

    // Polled beside the active stream. Cancellation leaves a primed seat
    // in the caller's hands, without a detached task or a second audio clock.
    async fn mirror(
        &self,
        port: &Arc<Port>,
        id: i64,
        active: &str,
        spare: &mut Option<Spare>,
        stream: &Stream,
    ) {
        let Some(target) = self.engine.standby(active) else {
            return std::future::pending().await;
        };
        let mut retry = 1;
        loop {
            if spare.is_none() {
                sleep(Duration::from_millis(
                    retry * 1000 + rand::random_range(0..150),
                ))
                .await;
                self.rearm.wait().await;
                *spare = self
                    .open_spare(port.room, id, target, port.format)
                    .await
                    .ok();
                retry = (retry * 2).min(15);
            }
            if let Some(Spare {
                socket: Connection::Group(group),
                ..
            }) = spare
                && let Ok(ready) = group.prime(port, Some(stream))
                && ready.await.is_ok()
            {
                retry = 1;
                port.mirrored.store(true, Relaxed);
                group.closed().await;
                port.mirrored.store(false, Relaxed);
            }
            *spare = None;
        }
    }

    async fn lock_recovery<'a>(
        &self,
        session: &'a mut Session<'_>,
        room: u16,
        id: i64,
    ) -> Result<(Tx<'a>, bool), Code> {
        let mut tx = session.begin().await.map_err(Error::from)?;
        let muted: bool = sqlx::query_scalar(self.db.sql(Statement::RoomsRecover))
            .bind(i32::from(room))
            .bind(id)
            .bind(&self.node)
            .fetch_one(&mut *tx)
            .await
            .map_err(Error::from)?;
        Ok((tx, muted))
    }

    async fn recover(
        &self,
        locked: (Tx<'_>, bool),
        id: i64,
        failed: Failure,
        port: &Port,
    ) -> Result<Transport, Code> {
        let (mut tx, muted) = locked;
        let transport = self
            .route(&mut tx, port.room, id, port.format, Some(failed))
            .await?;
        tx.commit().await.map_err(Error::from)?;
        port.set_muted(muted);
        Ok(transport)
    }

    async fn promote(
        &self,
        promotion: &Promotion,
        port: &Port,
        id: i64,
        generation: i64,
        spare: Spare,
    ) -> Result<Transport, Code> {
        let target = spare.address.clone();
        let mirror = spare.hold();
        let mut own = Some(spare);
        let mut leader = None;
        let (version, address) = promotion
            .get_or_try_init(|| async {
                if let Some(queue) = &self.promotions {
                    tokio::select! {
                        biased;
                        Some(route) = announced(port, generation, &target) => return Ok(route),
                        committed = queue.promote(port.room,id,generation,&target,mirror) => {
                            if committed {return Ok((generation+1,target.clone()));}
                        }
                    }
                }
                // Keep the warm socket outside the cancellable database
                // future. Another gateway may already own the room lock.
                let mut session = self.db.session();
                let locked = tokio::select! {
                    biased;
                    Some(route) = announced(port, generation, &target) => return Ok(route),
                    result = self.lock_recovery(&mut session, port.room, id) => result?,
                };
                let failed = Failure {
                    generation,
                    spare: own.take(),
                };
                let next = self.recover(locked, id, failed, port).await?;
                // Only publish after COMMIT. A cancelled or failed transaction
                // leaves the cell empty so another live seat can take over.
                let route = (next.generation, next.address.clone());
                leader = Some(next);
                Ok::<_, Code>(route)
            })
            .await?;
        if let Some(next) = leader {
            return Ok(next);
        }
        if let Some(spare) = own
            && *version == generation + 1
            && *version >= port.generation.load(Relaxed)
            && spare.address == *address
            && spare.available()
            && !port.closed.load(Relaxed)
        {
            return Ok(Transport {
                generation: *version,
                address: spare.address,
                socket: spare.socket,
                spare: None,
            });
        }
        Err(Code::SERVICE_UNAVAILABLE)
    }

    pub(super) async fn relay(
        self,
        room: u16,
        id: i64,
        stream: Stream,
        port: Arc<Port>,
        mut transport: Transport,
    ) {
        loop {
            let generation = transport.generation;
            port.generation.fetch_max(generation, Relaxed);
            let promotion = match &transport.socket {
                Connection::Group(group) if self.engine.standby(&transport.address).is_some() => {
                    Some(group.promotion.clone())
                }
                _ => None,
            };
            let mut spare = transport.spare.take();
            let finished = tokio::select! {
                result = stream.run(transport.socket, &port, generation) => result.is_ok(),
                _ = port.reassigned(generation) => false,
                _ = self.mirror(&port,id,&transport.address,&mut spare,&stream) => unreachable!(),
            };
            let ready = port.mirrored.swap(false, Relaxed);
            if finished || stream.closed() || port.closed.load(Relaxed) {
                break;
            }
            let failure = timing::active().map(|timer| (timer, timer.now()));
            let assigned = |route| {
                if let Some((timer, failed)) = failure {
                    port.recovery.get_or_init(Default::default).assigned(
                        route,
                        failed,
                        timer.now(),
                    );
                }
            };
            if !ready {
                spare = None;
            }
            let next = port.next.lock().unwrap().take();
            if let Some(assignment) = next
                && assignment.generation > generation
                && assignment.generation == port.generation.load(Relaxed)
                && let Some((socket, route)) = assignment
                    .socket
                    .map(|socket| (socket, Route::Staged))
                    .or_else(|| {
                        spare
                            .take()
                            .filter(|s| s.address == assignment.address && s.available())
                            .map(|s| (s.socket, Route::Mirror))
                    })
            {
                transport = Transport {
                    generation: assignment.generation,
                    address: assignment.address,
                    spare: None,
                    socket,
                };
                assigned(route);
                continue;
            }
            if let (Some(promotion), Some(warm)) = (promotion, spare.take())
                && warm.available()
            {
                match timeout(
                    Duration::from_secs(2),
                    self.promote(&promotion, &port, id, generation, warm),
                )
                .await
                {
                    Ok(Ok(next)) => {
                        transport = next;
                        assigned(Route::Mirror);
                        continue;
                    }
                    Ok(Err(Code::NOT_FOUND)) => break,
                    _ => {}
                }
            }
            let reconnect = async {
                for delay in [0, 150, 400, 900, 1500] {
                    if stream.closed() || port.closed.load(Relaxed) {
                        break;
                    }
                    if delay != 0 {
                        sleep(Duration::from_millis(delay)).await;
                    }
                    let failed = Failure {
                        generation,
                        spare: None,
                    };
                    let result = async {
                        let mut session = self.db.session();
                        let locked = self.lock_recovery(&mut session, room, id).await?;
                        self.recover(locked, id, failed, &port).await
                    }
                    .await;
                    match result {
                        Ok(next) => return Some(next),
                        Err(Code::NOT_FOUND) => break,
                        Err(_) => continue,
                    }
                }
                None
            };
            let Ok(Some(next)) = timeout(Duration::from_secs(5), reconnect).await else {
                break;
            };
            transport = next;
            assigned(Route::Reconnect);
        }
        self.ports.lock().unwrap().remove(&id);
        let _ = directory::remove(&self.db, room, id, None).await;
    }
}

impl Rooms {
    pub(super) async fn scheduler(self, interval: Duration) {
        let mut next = tokio::time::Instant::now() + interval;
        loop {
            sleep(Duration::from_secs(1)).await;
            let balance = !interval.is_zero() && tokio::time::Instant::now() >= next;
            if balance {
                next = tokio::time::Instant::now() + interval;
            }
            if !balance && !self.engine.draining() {
                continue;
            }
            match timeout(Duration::from_secs(2), self.rebalance(interval, balance)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!("media rebalance: {e}"),
                Err(_) => eprintln!("media rebalance timed out"),
            }
        }
    }

    async fn rebalance(&self, interval: Duration, balance: bool) -> Result<(), sqlx::Error> {
        let db = &self.db;
        let mut session = db.session();
        let mut tx = session.begin().await?;
        let leader: bool = sqlx::query_scalar(db.sql(Statement::RoomsScheduler))
            .fetch_one(&mut *tx)
            .await?;
        if !leader {
            return Ok(());
        }
        let candidates = self.engine.placements(balance).await;
        if candidates.is_empty() {
            return Ok(());
        }
        let candidate =
            sqlx::query_as::<_, (i32, String, String, i64)>(db.sql(Statement::RoomsRebalance))
                .bind(serde_json::Value::Array(candidates))
                .bind(interval.as_secs_f64().max(5.0))
                .fetch_optional(&mut *tx)
                .await?;
        let Some((room, source, target, maximum)) = candidate else {
            return Ok(());
        };
        let route = sqlx::query_as::<_, (String, i64, i64, bool)>(db.sql(Statement::RoomsRoute))
            .bind(room)
            .fetch_optional(&mut *tx)
            .await?;
        let Some((address, _, count, _)) = route else {
            return Ok(());
        };
        if address != source || count > maximum {
            return Ok(());
        }
        self.engine
            .reserve(&target, room as u16, count as u64)
            .await?;
        let Some(token) = self.prepare_move(&mut tx, room, &target).await? else {
            eprintln!("media rebalance: standby not ready for room {room}");
            return Ok(());
        };
        sqlx::query(db.sql(Statement::RoomsAssign))
            .bind(room)
            .bind(&target)
            .bind(token)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        eprintln!("media rebalance: room {room}, {count} members, {source} -> {target}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::Assignment;

    #[tokio::test]
    async fn simultaneous_rearms_are_smoothed_even_after_a_scheduler_pause() {
        let gate = Arc::new(Rearm::default());
        let mut tasks = tokio::task::JoinSet::new();
        let start = tokio::time::Instant::now();
        for _ in 0..12 {
            let gate = gate.clone();
            tasks.spawn(async move {
                gate.wait().await;
            });
        }
        while let Some(task) = tasks.join_next().await {
            task.unwrap();
        }
        assert!(start.elapsed() >= Duration::from_millis(12));
    }

    #[tokio::test]
    async fn a_committed_mirror_can_win_while_the_room_lock_is_pending() {
        let port = Port::default();
        port.assign(5);
        let publish = async {
            tokio::task::yield_now().await;
            *port.next.lock().unwrap() = Some(Assignment {
                generation: 6,
                address: "standby".into(),
                socket: None,
            });
            port.assign(6);
        };
        let (result, _) = tokio::join!(
            timeout(Duration::from_millis(100), announced(&port, 5, "standby")),
            publish
        );
        assert_eq!(result.unwrap(), Some((6, "standby".to_string())));
        assert!(port.next.lock().unwrap().is_none());
        for (generation, address) in [(4, "standby"), (5, "unrelated")] {
            *port.next.lock().unwrap() = Some(Assignment {
                generation: 6,
                address: "standby".into(),
                socket: None,
            });
            assert_eq!(announced(&port, generation, address).await, None);
            assert!(port.next.lock().unwrap().is_some());
        }
    }
}
