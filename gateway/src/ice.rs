//! Issue short-lived TURN REST credentials without exposing the server secret.
use axum::{Extension, Json};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha1::Sha1;
use std::{
    env, io,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
pub struct Ice {
    stun: Option<String>,
    turn: Option<(String, String)>,
}
impl Ice {
    pub fn load() -> io::Result<Self> {
        let get = |name| env::var(name).ok().filter(|s| !s.trim().is_empty());
        let stun = get("STUN_URL");
        if stun.as_ref().is_some_and(|s| !s.starts_with("stun:")) {
            return Err(io::Error::other("invalid STUN_URL"));
        }
        let turn = match (get("TURN_URL"), get("TURN_SECRET")) {
            (None, None) => None,
            (Some(url), Some(secret)) if url.starts_with("turn:") || url.starts_with("turns:") => {
                Some((url, secret))
            }
            _ => return Err(io::Error::other("set both TURN_URL and TURN_SECRET")),
        };
        Ok(Self { stun, turn })
    }
}
pub async fn config(
    Extension(ice): Extension<Ice>,
) -> ([(&'static str, &'static str); 1], Json<Value>) {
    let mut servers = Vec::new();
    if let Some(url) = ice.stun {
        servers.push(json!({"urls":url}))
    }
    if let Some((url, secret)) = ice.turn {
        let expiry = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            + 3600;
        let username = format!("{expiry}:{:016x}", rand::random::<u64>());
        let mut mac =
            Hmac::<Sha1>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
        mac.update(username.as_bytes());
        let credential = STANDARD.encode(mac.finalize().into_bytes());
        servers.push(json!({"urls":url,"username":username,"credential":credential}));
    }
    (
        [("cache-control", "no-store")],
        Json(json!({"iceServers":servers})),
    )
}
