//! HTTP authorization, shared session revocation and single-use WebSocket tickets.
use crate::store::Statement;
use crate::{
    rooms::Rooms,
    store::{Error, Store},
};
use axum::{
    Extension, Json,
    extract::{
        Query, Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{Method, StatusCode as Code},
    middleware::Next,
    response::Response,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::sync::broadcast;

#[derive(Clone)]
pub struct Access(Arc<Auth>);
struct Auth {
    db: Store,
    admin: String,
    origin: Option<String>,
    sessions: Mutex<HashMap<String, Weak<Session>>>,
}
pub fn token_hash(raw: &str) -> String {
    hex::encode(Sha256::digest(raw))
}
fn nonce() -> String {
    format!("{:032x}", rand::random::<u128>())
}

#[derive(Default, Clone)]
pub struct Identity {
    pub owner: Option<i64>,
    session: Option<Arc<Session>>,
}
struct Session {
    hash: String,
    revoked: AtomicBool,
}
impl Identity {
    pub fn active(&self) -> bool {
        self.session
            .as_ref()
            .is_none_or(|s| !s.revoked.load(Relaxed))
    }
}

impl Access {
    pub async fn new(db: Store, admin: String, origin: Option<String>) -> std::io::Result<Self> {
        let mut listener = sqlx::postgres::PgListener::connect_with(&db.pool)
            .await
            .map_err(std::io::Error::other)?;
        listener
            .listen("rtp_auth")
            .await
            .map_err(std::io::Error::other)?;
        let auth = Self(Arc::new(Auth {
            db,
            admin: token_hash(&admin),
            origin,
            sessions: Default::default(),
        }));
        let watcher = auth.clone();
        tokio::spawn(async move {
            let mut check = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _=check.tick()=>{},
                    msg=listener.recv()=>if msg.is_err(){tokio::time::sleep(Duration::from_millis(500)).await;}
                }
                watcher.refresh().await;
            }
        });
        Ok(auth)
    }
    async fn refresh(&self) {
        let db = &self.0.db;
        let keys: Vec<_> = {
            let mut map = self.0.sessions.lock().unwrap();
            map.retain(|_, s| s.strong_count() > 0);
            map.keys().cloned().collect()
        };
        if keys.is_empty() {
            return;
        }
        let query = sqlx::query_scalar::<_, String>(db.sql(Statement::AuthActive))
            .bind(&keys)
            .fetch_all(&db.pool);
        let active: HashSet<_> = tokio::time::timeout(Duration::from_secs(2), query)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let mut map = self.0.sessions.lock().unwrap();
        for key in keys {
            if !active.contains(&key)
                && let Some(s) = map.remove(&key).and_then(|w| w.upgrade())
            {
                s.revoked.store(true, Relaxed);
            }
        }
    }
    async fn verify(&self, hash: String) -> Result<Identity, Code> {
        let db = &self.0.db;
        let owner = sqlx::query_scalar::<_, i64>(db.sql(Statement::AuthIdentity))
            .bind(&hash)
            .fetch_optional(&db.pool)
            .await
            .map_err(Error::from)?
            .ok_or(Code::UNAUTHORIZED)?;
        let mut map = self.0.sessions.lock().unwrap();
        let session = map.get(&hash).and_then(Weak::upgrade).unwrap_or_else(|| {
            let s = Arc::new(Session {
                hash: hash.clone(),
                revoked: AtomicBool::new(false),
            });
            map.insert(hash, Arc::downgrade(&s));
            s
        });
        Ok(Identity {
            owner: Some(owner),
            session: Some(session),
        })
    }
}
pub async fn guard(
    State(auth): State<Access>,
    mut req: Request,
    next: Next,
) -> Result<Response, Code> {
    let host = req
        .headers()
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let allowed = match &auth.0.origin {
        Some(origin) if origin == &format!("https://{host}") => origin.clone(),
        None if matches!(host.split(':').next(), Some("127.0.0.1" | "localhost")) => {
            format!("http://{host}")
        }
        _ => return Err(Code::FORBIDDEN),
    };
    if req
        .headers()
        .get("origin")
        .is_some_and(|v| v != allowed.as_str())
    {
        return Err(Code::FORBIDDEN);
    }
    let path = req.uri().path();
    if crate::frontend::is_asset(path)
        || matches!(path, "/ws" | "/api/login" | "/health" | "/api/test")
    {
        return Ok(next.run(req).await);
    }
    let key = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    let hash = token_hash(key);
    let identity = if auth.0.admin == hash {
        Identity::default()
    } else {
        let identity = auth.verify(hash).await?;
        if !(matches!(path, "/api/ws/connect" | "/api/ice" | "/api/logout")
            || (path.starts_with("/api/rooms")
                && (*req.method() == Method::GET || path.contains("/webrtc"))))
        {
            return Err(Code::FORBIDDEN);
        }
        identity
    };
    req.extensions_mut().insert(identity);
    Ok(next.run(req).await)
}
pub async fn logout(
    Extension(identity): Extension<Identity>,
    Extension(db): Extension<Store>,
) -> Result<Code, Code> {
    if let Some(session) = identity.session {
        sqlx::query(db.sql(Statement::AuthLogout))
            .bind(&session.hash)
            .execute(&db.pool)
            .await
            .map_err(Error::from)?;
        session.revoked.store(true, Relaxed);
    }
    Ok(Code::NO_CONTENT)
}
pub async fn ticket(
    Extension(auth): Extension<Access>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<Value>, Code> {
    let key = nonce();
    let db = &auth.0.db;
    sqlx::query(db.sql(Statement::AuthTicket))
        .bind(token_hash(&key))
        .bind(identity.session.as_ref().map(|s| &s.hash))
        .execute(&db.pool)
        .await
        .map_err(Error::from)?;
    Ok(Json(json!({"ticket":key,"path":"/ws"})))
}
#[derive(serde::Deserialize)]
pub struct Ticket {
    ticket: String,
}
pub async fn upgrade(
    ws: WebSocketUpgrade,
    Extension(auth): Extension<Access>,
    State(rooms): State<Rooms>,
    Query(query): Query<Ticket>,
) -> Result<Response, Code> {
    let db = &auth.0.db;
    let session = sqlx::query_scalar::<_, Option<String>>(db.sql(Statement::AuthConsume))
        .bind(token_hash(&query.ticket))
        .fetch_optional(&db.pool)
        .await
        .map_err(Error::from)?
        .ok_or(Code::UNAUTHORIZED)?;
    let identity = match session {
        Some(hash) => auth.verify(hash).await?,
        None => Identity::default(),
    };
    Ok(ws
        .max_message_size(8192)
        .on_upgrade(move |socket| listen(socket, rooms, identity)))
}
async fn listen(mut socket: WebSocket, rooms: Rooms, identity: Identity) {
    let id = nonce();
    let mut events = rooms.events.subscribe();
    let mut check = tokio::time::interval(Duration::from_secs(1));
    if socket
        .send(Message::Text(
            json!({"type":"hello","id":id}).to_string().into(),
        ))
        .await
        .is_err()
    {
        return;
    }
    while identity.active() {
        let reply = tokio::select! {
            _ = check.tick() => continue,
            event = events.recv() => match event {
                Ok(event) if event["type"] == "private" && event["to"] != id => continue,
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => json!({"type": "refresh"}),
                Err(_) => break,
            },
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(text))) => {
                    let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                    match v["type"].as_str() {
                        Some("ping") => json!({"type": "pong"}),
                        Some(kind @ ("broadcast" | "private")) => {
                            if rooms.publish(json!({
                                "type": kind, "from": id, "to": v["to"], "data": v["data"]
                            })).await {continue}
                            json!({"type":"error","error":"event unavailable or too large"})
                        }
                        _ => json!({"type": "error"}),
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => continue,
            }
        };
        if !identity.active()
            || socket
                .send(Message::Text(reply.to_string().into()))
                .await
                .is_err()
        {
            break;
        }
    }
}
