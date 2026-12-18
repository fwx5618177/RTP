//! HTTP requests may arrive on any node. Only the socket owner executes a
//! command. Do not retry an unacknowledged INVITE, as it may have been sent.
use super::{Dial, Status, Switch, UNAVAILABLE};
use crate::store::Statement;
use crate::store::Store;
use axum::{Extension, Json, extract::Path, http::StatusCode as Code};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::postgres::PgListener;
use std::{io, time::Duration};
use tokio::sync::broadcast;

#[derive(Serialize, Deserialize)]
enum Action {
    Invite(Dial),
    Hangup(String),
    Tone(String, u8),
    Unregister(String),
    Result(u16, Value),
}
#[derive(Serialize, Deserialize)]
struct Envelope {
    to: String,
    from: String,
    request: String,
    action: Action,
}
type Response = Result<Value, Code>;

#[derive(Clone)]
pub struct Control {
    pub(super) auto_resume: bool,
    pub(super) db: Store,
    pub(super) node: String,
    replies: broadcast::Sender<(String, Response)>,
}
impl Control {
    pub async fn open(
        db: Store,
        node: String,
    ) -> io::Result<(Self, PgListener, sqlx::PgConnection)> {
        let mut listener = PgListener::connect_with(&db.pool)
            .await
            .map_err(io::Error::other)?;
        listener.listen("rtp_pbx").await.map_err(io::Error::other)?;
        let auto_resume = match std::env::var("SIP_AUTO_RESUME").as_deref() {
            Ok("0") | Err(std::env::VarError::NotPresent) => false,
            Ok("1") if std::env::var_os("SIP_TLS_CLIENT_CA").is_some() => true,
            _ => {
                return Err(io::Error::other(
                    "SIP_AUTO_RESUME must be 0 or 1 and requires SIP mutual TLS when enabled",
                ));
            }
        };
        let ctrl = Self {
            auto_resume,
            db,
            node,
            replies: broadcast::channel(256).0,
        };
        // This connection is never reused by the pool. Dropping it releases
        // the process's session lock, even when shutdown cannot run SQL.
        let mut lease = ctrl
            .db
            .pool
            .acquire()
            .await
            .map_err(io::Error::other)?
            .detach();
        let attached = sqlx::query(ctrl.db.sql(Statement::SipAttach))
            .bind(&ctrl.node)
            .execute(&mut lease)
            .await
            .map_err(io::Error::other)?;
        if attached.rows_affected() != 1 {
            return Err(io::Error::other("SIP owner lock unavailable"));
        }
        Ok((ctrl, listener, lease))
    }
    // Heartbeats must not wait behind a slow INVITE or a room lock.
    pub async fn maintain(&self, mut lease: sqlx::PgConnection) -> sqlx::Error {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let renewal = async {
                self.db.verify_lease(&mut lease).await?;
                sqlx::query(self.db.sql(Statement::SipHeartbeat))
                    .bind(&self.node)
                    .execute(&mut lease)
                    .await
            };
            match tokio::time::timeout(Duration::from_secs(3), renewal).await {
                Ok(Ok(result)) if result.rows_affected() == 1 => {}
                Ok(Ok(_)) => return sqlx::Error::Protocol("SIP node lease expired".into()),
                Ok(Err(err)) => return err,
                Err(_) => return sqlx::Error::Io(io::ErrorKind::TimedOut.into()),
            }
        }
    }
    pub async fn close(&self) {
        let _ = sqlx::query(self.db.sql(Statement::SipDisconnect))
            .bind(&self.node)
            .execute(&self.db.pool)
            .await;
    }
    pub async fn register(&self, id: &str, ttl: i32) -> Result<(), Code> {
        if ttl == 0 {
            self.remove("extension", id).await
        } else {
            self.set("extension", id, Some(ttl), None).await
        }
    }
    async fn set(
        &self,
        kind: &str,
        id: &str,
        ttl: Option<i32>,
        status: Option<Value>,
    ) -> Result<(), Code> {
        let result = sqlx::query(self.db.sql(Statement::SipUpsert))
            .bind(kind)
            .bind(id)
            .bind(&self.node)
            .bind(ttl)
            .bind(status)
            .execute(&self.db.pool)
            .await
            .map_err(|_| UNAVAILABLE)?;
        if result.rows_affected() == 0 {
            return Err(Code::CONFLICT);
        }
        Ok(())
    }
    async fn remove(&self, kind: &str, id: &str) -> Result<(), Code> {
        sqlx::query(self.db.sql(Statement::SipRemove))
            .bind(kind)
            .bind(id)
            .bind(&self.node)
            .execute(&self.db.pool)
            .await
            .map_err(|_| UNAVAILABLE)?;
        Ok(())
    }
    async fn owner(&self, kind: &str, id: &str) -> Result<String, Code> {
        sqlx::query_scalar(self.db.sql(Statement::SipOwner))
            .bind(kind)
            .bind(id)
            .fetch_optional(&self.db.pool)
            .await
            .map_err(|_| UNAVAILABLE)?
            .ok_or(Code::NOT_FOUND)
    }
    async fn send(&self, to: String, request: String, action: Action) -> Result<(), Code> {
        let text = serde_json::to_string(&Envelope {
            to,
            from: self.node.clone(),
            request,
            action,
        })
        .map_err(|_| UNAVAILABLE)?;
        if text.len() >= 7900 {
            return Err(Code::PAYLOAD_TOO_LARGE);
        }
        sqlx::query(self.db.sql(Statement::SipEvent))
            .bind(text)
            .execute(&self.db.pool)
            .await
            .map_err(|_| UNAVAILABLE)?;
        Ok(())
    }
    async fn request(&self, to: String, action: Action) -> Response {
        let request = format!("{:032x}", rand::random::<u128>());
        let mut replies = self.replies.subscribe();
        self.send(to, request.clone(), action).await?;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (id, result) = replies.recv().await.map_err(|_| UNAVAILABLE)?;
                if id == request {
                    return result;
                }
            }
        })
        .await
        .map_err(|_| Code::GATEWAY_TIMEOUT)?
    }
    async fn list(&self, id: Option<String>, ext: Option<String>) -> Result<Vec<Value>, Code> {
        sqlx::query_scalar(self.db.sql(Statement::SipChannels))
            .bind(id)
            .bind(ext)
            .fetch_all(&self.db.pool)
            .await
            .map_err(|_| UNAVAILABLE)
    }
}
impl Switch {
    pub(super) fn status(&self, id: &str) -> Option<Status> {
        self.calls
            .get(id)
            .filter(|c| !c.expired())
            .map(|c| c.status(id))
    }
    pub(super) async fn sync_call(&self, id: &str) -> Result<(), Code> {
        if let Some(status) = self.status(id) {
            if let Some(call) = self.calls.get(id) {
                self.control
                    .checkpoint(id, call, self.digest.enabled(), None)
                    .await?;
            }
            self.control
                .set("call", id, None, Some(serde_json::json!(status)))
                .await
        } else {
            self.control.remove("call", id).await
        }
    }
    async fn invite(&mut self, dial: Dial) -> Response {
        if self.control.owner("extension", &dial.extension).await? != self.control.node {
            return Err(Code::CONFLICT);
        }
        let receipt = self.outgoing(dial).await?;
        if let Err(error) = self.sync_call(&receipt.call_id).await {
            self.finish(&receipt.call_id).await;
            return Err(error);
        }
        Ok(serde_json::json!(receipt))
    }
    pub(super) async fn command(&mut self, text: &str) {
        let Ok(msg) = serde_json::from_str::<Envelope>(text) else {
            return;
        };
        if msg.to != self.control.node {
            return;
        }
        let result = match msg.action {
            Action::Result(status, body) => {
                let code = Code::from_u16(status).unwrap_or(UNAVAILABLE);
                let result = if code.is_success() {
                    Ok(body)
                } else {
                    Err(code)
                };
                let _ = self.control.replies.send((msg.request, result));
                return;
            }
            Action::Invite(dial) => self.invite(dial).await,
            Action::Tone(id, key) => match self.calls.get(&id) {
                None => Err(Code::NOT_FOUND),
                Some(c)
                    if matches!(c.phase, super::Phase::Active(..))
                        && c.media_direction.sends()
                        && c.events.is_some_and(|e| e.supports(key))
                        && c.keys.queue(key) =>
                {
                    Ok(Value::Null)
                }
                _ => Err(Code::CONFLICT),
            },
            Action::Unregister(ext) => {
                if self.registrations.contains_key(&ext) {
                    self.control.register(&ext, 0).await.map(|()| {
                        self.registrations.remove(&ext);
                        Value::Null
                    })
                } else {
                    Err(Code::NOT_FOUND)
                }
            }
            Action::Hangup(id) => {
                if self.finish(&id).await {
                    self.sync_call(&id).await.map(|()| Value::Null)
                } else {
                    Err(Code::NOT_FOUND)
                }
            }
        };
        let action = match result {
            Ok(value) => Action::Result(200, value),
            Err(e) => Action::Result(e.as_u16(), Value::Null),
        };
        let _ = self.control.send(msg.from, msg.request, action).await;
    }
}
pub async fn dial(
    Extension(ctrl): Extension<Control>,
    Json(dial): Json<Dial>,
) -> Result<(Code, Json<Value>), Code> {
    let node = ctrl.owner("extension", &dial.extension).await?;
    Ok((
        Code::ACCEPTED,
        Json(ctrl.request(node, Action::Invite(dial)).await?),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tone {
    digit: String,
}

pub async fn dtmf(
    Extension(ctrl): Extension<Control>,
    Path(id): Path<String>,
    Json(body): Json<Tone>,
) -> Result<Code, Code> {
    let key = crate::rtp::dtmf::digit(&body.digit).ok_or(Code::BAD_REQUEST)?;
    let node = ctrl.owner("call", &id).await?;
    ctrl.request(node, Action::Tone(id, key)).await?;
    Ok(Code::ACCEPTED)
}

pub async fn hangup(
    Extension(ctrl): Extension<Control>,
    Path(id): Path<String>,
) -> Result<Code, Code> {
    let node = ctrl.owner("call", &id).await?;
    ctrl.request(node, Action::Hangup(id)).await?;
    Ok(Code::NO_CONTENT)
}
pub async fn unregister(
    Extension(ctrl): Extension<Control>,
    Path(ext): Path<String>,
) -> Result<Code, Code> {
    let node = ctrl.owner("extension", &ext).await?;
    ctrl.request(node, Action::Unregister(ext)).await?;
    Ok(Code::NO_CONTENT)
}
pub async fn channels(Extension(ctrl): Extension<Control>) -> Result<Json<Vec<Value>>, Code> {
    ctrl.list(None, None).await.map(Json)
}
pub async fn by_extension(
    Extension(ctrl): Extension<Control>,
    Path(ext): Path<String>,
) -> Result<Json<Vec<Value>>, Code> {
    ctrl.list(None, Some(ext)).await.map(Json)
}
pub async fn status(
    Extension(ctrl): Extension<Control>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Code> {
    ctrl.list(Some(id), None)
        .await?
        .pop()
        .map(Json)
        .ok_or(Code::NOT_FOUND)
}
