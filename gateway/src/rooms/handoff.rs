//! Prepare destination transports while the current generation is still live.
//! Only the committing route notification can activate a prepared connection.
use super::{Rooms, directory::Tx};
use crate::{
    media::{Assignment, Connection},
    store::Statement,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    time::Duration,
};
use tokio::{
    sync::broadcast,
    task::JoinSet,
    time::{sleep, timeout},
};

type Batch = HashMap<i64, Connection>;

pub(super) struct Handoffs {
    batches: Mutex<HashMap<String, Batch>>,
    ready: broadcast::Sender<(String, Vec<i64>)>,
}

impl Default for Handoffs {
    fn default() -> Self {
        Self {
            batches: Mutex::default(),
            ready: broadcast::channel(128).0,
        }
    }
}

impl Rooms {
    pub(super) async fn prepare_move(
        &self,
        tx: &mut Tx<'_>,
        room: i32,
        target: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let mut waiting: HashSet<i64> =
            sqlx::query_scalar::<_, i64>(self.db.sql(Statement::RoomsMoveMembers))
                .bind(room)
                .fetch_all(&mut **tx)
                .await?
                .into_iter()
                .collect();
        let token = format!("{:032x}", rand::random::<u128>());
        let mut ready = self.handoffs.ready.subscribe();
        // publish uses a separate database session. The scheduler keeps
        // the parent row locked so that no one can join mid-transfer.
        let prepare = json!({
            "type": "media_prepare",
            "token": token,
            "room": room,
            "target": target,
            "ids": waiting,
        });
        if waiting.is_empty() || !self.publish(prepare).await {
            return Ok(None);
        }
        let all_ready = async {
            while let Ok((key, ids)) = ready.recv().await {
                if key == token {
                    for id in ids {
                        waiting.remove(&id);
                    }
                    if waiting.is_empty() {
                        return true;
                    }
                }
            }
            false
        };
        Ok(timeout(Duration::from_millis(850), all_ready)
            .await
            .unwrap_or(false)
            .then_some(token))
    }

    pub(super) fn media_event(&self, event: &Value) {
        let token = event["token"].as_str().unwrap_or_default().to_owned();
        if event["type"] == "media_ready" {
            if let Ok(ids) = serde_json::from_value(event["ids"].clone()) {
                let _ = self.handoffs.ready.send((token, ids));
            }
            return;
        }
        let Some(room) = event["room"].as_u64().and_then(|n| u16::try_from(n).ok()) else {
            return;
        };
        if event["type"] == "media_route" {
            let Some(version) = event["generation"].as_i64() else {
                return;
            };
            let mut batch = self
                .handoffs
                .batches
                .lock()
                .unwrap()
                .remove(&token)
                .unwrap_or_default();
            for (id, port) in self.ports.lock().unwrap().in_room(room) {
                let mut next = port.next.lock().unwrap();
                if version > port.generation.load(Relaxed) {
                    if let Some(address) = event["address"].as_str() {
                        *next = Some(Assignment {
                            generation: version,
                            address: address.to_owned(),
                            socket: batch.remove(id),
                        });
                    }
                    port.assign(version);
                }
            }
            return;
        }
        let Some(target) = event["target"].as_str() else {
            return;
        };
        let Ok(mut ids) = serde_json::from_value::<Vec<i64>>(event["ids"].clone()) else {
            return;
        };
        {
            let ports = self.ports.lock().unwrap();
            ids.retain(|id| {
                ports
                    .get(id)
                    .is_some_and(|p| p.room == room && !p.closed.load(Relaxed))
            });
        }
        if !ids.is_empty() {
            let rooms = self.clone();
            let target = target.to_owned();
            tokio::spawn(async move {
                let _ = timeout(
                    Duration::from_millis(800),
                    rooms.stage(room, token, target, ids),
                )
                .await;
            });
        }
    }

    async fn stage(self, room: u16, token: String, target: String, ids: Vec<i64>) {
        // The first handshake creates a room socket. Queue the rest together
        // so their admissions can share a single RTM2 snapshot.
        let open = |id: i64| {
            let engine = Arc::clone(&self.engine);
            let format = self.ports.lock().unwrap().get(&id).map(|port| port.format);
            let target = target.clone();
            async move {
                engine
                    .connect(
                        room,
                        id as u64,
                        Some(&target),
                        false,
                        1,
                        format.ok_or(std::io::ErrorKind::NotConnected)?,
                    )
                    .await
                    .map(|(socket, _)| (id, socket))
            }
        };
        let Ok(first) = open(ids[0]).await else {
            return;
        };
        let mut batch = HashMap::from([first]);
        let mut joining = JoinSet::new();
        for &id in &ids[1..] {
            joining.spawn(open(id));
        }
        while let Some(result) = joining.join_next().await {
            let Ok(Ok((id, socket))) = result else {
                return;
            };
            batch.insert(id, socket);
        }
        // Wait for all local members to exchange a real tick on the new
        // mixer before voting ready. The old output remains authoritative.
        let mut confirmations = Vec::with_capacity(ids.len());
        {
            let ports = self.ports.lock().unwrap();
            for (id, connection) in &mut batch {
                let (Some(port), Connection::Group(reservation)) = (ports.get(id), connection)
                else {
                    return;
                };
                let Ok(ready) = reservation.prime(port, None) else {
                    return;
                };
                confirmations.push(ready);
            }
        }
        for ready in confirmations {
            if ready.await.is_err() {
                return;
            }
        }
        self.handoffs
            .batches
            .lock()
            .unwrap()
            .insert(token.clone(), batch);
        // Expiry runs independently of the signaling query and its timeout.
        let holds = self.handoffs.clone();
        let key = token.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(1500)).await;
            holds.batches.lock().unwrap().remove(&key);
        });
        self.publish(json!({"type":"media_ready","token":token,"ids":ids}))
            .await;
    }
}
