//! Recover an established, authenticated dialog from an in-dialog re-INVITE.
//! Never persist SDP, traffic keys, TLS sessions or retransmittable INVITEs.
use super::{Call, Control, Entry, Message, Peer, Phase, StatusCode, user};
use crate::store::Statement;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const UNKNOWN: &str = "481 Call Does Not Exist";

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    #[serde(default)]
    self_muted: bool,
    #[serde(default)]
    info_seq: Option<u32>,
    #[serde(default)]
    media_direction: super::Direction,
    identity: [u8; 32],
    outbound: bool,
    sequence: Option<u32>,
    keys: HashSet<[u8; 32]>,
    #[serde(default = "initial_seq")]
    local_seq: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<Target>,
}
fn initial_seq() -> u32 {
    1
}

#[derive(Serialize, Deserialize)]
struct Target {
    extension: String,
    local: String,
    remote: String,
}

// Retain only a numeric SIP address and its tag. Display names, URI
// credentials, additional header parameters and arbitrary text stay local.
fn dialog_address(value: &str) -> Option<String> {
    let tag = tag(value)?;
    if !tag
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-.!%*_+`'~".contains(&b))
    {
        return None;
    }
    let uri = value
        .rsplit_once('<')
        .map_or(value, |(_, v)| v)
        .split(['>', ';'])
        .next()?
        .trim();
    let (scheme, body) = uri.split_once(':')?;
    let (extension, host) = body.split_once('@')?;
    if !matches!(scheme, "sip" | "sips")
        || user(uri) != Some(extension)
        || host.is_empty()
        || host.len() > 255
        || !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".:-".contains(&c))
    {
        return None;
    }
    Some(format!("<{uri}>;tag={tag}"))
}

impl Target {
    fn for_call(call: &Call) -> Option<Self> {
        if !call.dialog.secure || call.peer.certificate.is_none() {
            return None;
        }
        Some(Self {
            extension: call.extension.clone(),
            local: dialog_address(&call.dialog.from)?,
            remote: dialog_address(&call.dialog.to)?,
        })
    }
}

pub(super) struct Recovery {
    pub self_muted: bool,
    pub room: u16,
    pub local_seq: u32,
    pub outbound: bool,
    pub keys: HashSet<[u8; 32]>,
    pub entry: Entry,
}

pub(super) fn tag(value: &str) -> Option<&str> {
    let params = value.rsplit_once('>').map_or(value, |(_, tail)| tail);
    let mut tags = params.split(';').skip(1).filter_map(|p| {
        let (name, value) = p.trim().split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("tag")
            .then_some(value.trim())
    });
    let tag = tags.next()?;
    (!tag.is_empty() && tag.len() <= 256 && tags.next().is_none()).then_some(tag)
}

fn identity(
    peer: Peer,
    secure: bool,
    digest: bool,
    local: &str,
    remote: &str,
    ext: &str,
) -> Option<[u8; 32]> {
    if (!digest && peer.certificate.is_none()) || user(remote)? != ext {
        return None;
    }
    let fields = (
        peer.ip(),
        peer.certificate,
        secure,
        digest,
        tag(local)?,
        tag(remote)?,
        ext,
    );
    Some(Sha256::digest(serde_json::to_vec(&fields).ok()?).into())
}

impl Control {
    async fn retire_disconnected(&self, id: Option<&str>) -> Result<Vec<String>, sqlx::Error> {
        sqlx::query_scalar(self.db.sql(Statement::SipRetire))
            .bind(&self.node)
            .bind(id)
            .fetch_all(&self.db.pool)
            .await
    }

    // One query for all owners behind local standby registrations. The
    // regular directory scan replaces this future every 250 ms. Do not
    // queue behind database work or treat a query error as a dead peer.
    pub(super) async fn watch_owners(&self, owners: Vec<String>) {
        if !owners.is_empty() {
            // Stop even if the last phone unregisters and scans go idle.
            for _ in 0..6 {
                tokio::time::sleep(super::Duration::from_millis(40)).await;
                let Some(mut conn) = self.db.pool.try_acquire() else {
                    continue;
                };
                match sqlx::query_scalar(self.db.sql(Statement::SipOwnerReleased))
                    .bind(&owners)
                    .fetch_one(&mut *conn)
                    .await
                {
                    Ok(true) => return,
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
        }
        std::future::pending().await
    }

    pub(super) async fn checkpoint(
        &self,
        id: &str,
        call: &Call,
        digest: bool,
        update: Option<(u32, Option<[u8; 32]>, super::Direction)>,
    ) -> Result<(), StatusCode> {
        let member = match &call.phase {
            Phase::Active(_, _, member) => *member,
            Phase::Ringing(_, _, Some(member)) => member.id,
            _ => return Ok(()),
        };
        let leg = &call.dialog;
        let Some(identity) = identity(
            call.peer,
            leg.secure,
            digest,
            &leg.from,
            &leg.to,
            &call.extension,
        ) else {
            return Ok(());
        };
        let mut checkpoint = Checkpoint {
            identity,
            media_direction: call.media_direction,
            self_muted: call.keys.muted(),
            info_seq: call.info_seq,
            local_seq: leg.local_seq,
            target: if self.auto_resume {
                Target::for_call(call)
            } else {
                None
            },
            outbound: call.outbound,
            sequence: call.invite_seq,
            keys: call.remote_keys.clone(),
        };
        if let Some((seq, key, direction)) = update {
            checkpoint.media_direction = direction;
            checkpoint.sequence = Some(seq);
            checkpoint.keys.extend(key);
        }
        self.db
            .save_dialog(
                &self.db.pool,
                &self.node,
                id,
                member as i64,
                serde_json::json!(checkpoint),
            )
            .await?;
        Ok(())
    }

    pub(super) async fn recover_dialog(
        &self,
        id: &str,
        msg: &Message<'_>,
        peer: Peer,
        digest: bool,
        seq: u32,
        key: Option<[u8; 32]>,
    ) -> Result<Recovery, &'static str> {
        let remote = msg.get("From").ok_or(UNKNOWN)?;
        let expected = identity(
            peer,
            msg.secure,
            digest,
            msg.get("To").ok_or(UNKNOWN)?,
            remote,
            user(remote).ok_or(UNKNOWN)?,
        )
        .ok_or(UNKNOWN)?;
        self.retire_disconnected(Some(id))
            .await
            .map_err(|_| "503 Service Unavailable")?;
        let (member, room, checkpoint, live) = sqlx::query_as::<
            _,
            (i64, i32, serde_json::Value, bool),
        >(self.db.sql(Statement::SipLoadDialog))
        .bind(id)
        .fetch_optional(&self.db.pool)
        .await
        .map_err(|_| "503 Service Unavailable")?
        .ok_or(UNKNOWN)?;
        let mut saved: Checkpoint =
            serde_json::from_value(checkpoint.clone()).map_err(|_| UNKNOWN)?;
        if expected != saved.identity {
            return Err(UNKNOWN);
        }
        if live {
            return Err("491 Request Pending");
        }
        if saved.info_seq.is_some_and(|n| seq <= n) || saved.sequence.is_some_and(|n| seq <= n) {
            return Err("500 Invalid CSeq");
        }
        if key.is_some_and(|v| saved.keys.len() >= 128 || saved.keys.contains(&v)) {
            return Err("488 Not Acceptable Here");
        }
        saved.sequence = Some(seq);
        saved.keys.extend(key);
        let next = serde_json::json!(saved);
        Ok(Recovery {
            self_muted: saved.self_muted,
            local_seq: saved.local_seq,
            room: room as u16,
            outbound: saved.outbound,
            keys: saved.keys,
            entry: Entry::RecoverSip {
                member,
                call_id: id.to_owned(),
                checkpoint,
                next,
            },
        })
    }
}

pub(super) fn in_dialog(value: &str) -> bool {
    let params = value.rsplit_once('>').map_or(value, |(_, tail)| tail);
    params.split(';').skip(1).any(|v| {
        v.trim()
            .split_once('=')
            .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("tag"))
    })
}

// RFC 3261 §14.1. Only a final 491 on an authenticated takeover
// re-INVITE permits one new transaction, never a timed-out initial INVITE.
pub(super) enum Glare {
    Eligible,
    Waiting(super::Instant),
}
impl Glare {
    pub(super) fn backoff(owns_id: bool) -> Self {
        let units = if owns_id {
            rand::random_range(210..=400)
        } else {
            rand::random_range(0..=200)
        };
        Self::Waiting(super::Instant::now() + super::Duration::from_millis(units * 10))
    }
}

impl super::Switch {
    pub(super) async fn retry_takeover(&mut self, id: &str) -> Result<(), StatusCode> {
        let call = self.calls.get_mut(id).ok_or(StatusCode::NOT_FOUND)?;
        let Phase::Ringing(offer, _, Some(_)) = &mut call.phase else {
            return Err(StatusCode::CONFLICT);
        };
        // BYE, registration expiry, or a different TLS flow ends this attempt.
        let now = super::Instant::now();
        if now >= call.deadline
            || !self
                .registrations
                .get(&call.extension)
                .is_some_and(|(peer, expires)| *peer == call.peer && *expires > now)
        {
            return Err(StatusCode::CONFLICT);
        }
        let (new_offer, body) =
            super::sdp::Offer::create(self.local.ip(), true, call.media_direction)
                .await
                .map_err(|_| super::UNAVAILABLE)?;
        *offer = new_offer;
        call.glare = None;
        call.dialog.local_seq += 1;
        call.dialog.branch = rand::random();
        // Commit the new CSeq before sending. A second crash must never
        // leave a later owner reusing this transaction number.
        self.control
            .checkpoint(id, call, self.digest.enabled(), None)
            .await?;
        let request = call.dialog.request(self.local, id, "INVITE", &body);
        self.socket
            .send(call.peer, &request)
            .await
            .map_err(|_| super::UNAVAILABLE)
    }

    /// A new authenticated REGISTER can precede expiry of the dead node's
    /// lease. Check during the seat window, and fence contenders in join().
    pub(super) async fn resume_registered(&mut self) -> Vec<String> {
        use super::{CallStats, Dialog, Duration, Instant, sdp};
        let owners = match self.control.retire_disconnected(None).await {
            Ok(nodes) => nodes,
            Err(error) => {
                eprintln!("SIP owner check failed: {error}");
                return vec![];
            }
        };
        let db = &self.control.db;
        let rows = sqlx::query_as::<_, (String, i64, i32, serde_json::Value)>(
            db.sql(Statement::SipResumable),
        )
        .bind(&self.control.node)
        .fetch_all(&db.pool)
        .await;
        let Ok(rows) = rows else {
            eprintln!("SIP recovery lookup failed");
            return vec![];
        };
        for (id, member, room, checkpoint) in rows {
            if self.calls.len() >= 256 {
                break;
            }
            if self.calls.contains_key(&id) {
                continue;
            }
            let Ok(mut saved) = serde_json::from_value::<Checkpoint>(checkpoint.clone()) else {
                continue;
            };
            let Some(target) = &saved.target else {
                continue;
            };
            let Some(&(peer, expires)) = self.registrations.get(&target.extension) else {
                continue;
            };
            if dialog_address(&target.local).as_ref() != Some(&target.local)
                || dialog_address(&target.remote).as_ref() != Some(&target.remote)
                || expires <= Instant::now()
                || peer.certificate.is_none()
                || saved.keys.len() >= 128
                || saved.local_seq >= i32::MAX as u32 - 1
                || identity(
                    peer,
                    true,
                    self.digest.enabled(),
                    &target.local,
                    &target.remote,
                    &target.extension,
                ) != Some(saved.identity)
            {
                continue;
            }
            saved.local_seq += 1;
            let room = room as u16;
            let entry = Entry::RecoverSip {
                member,
                call_id: id.clone(),
                checkpoint,
                next: serde_json::json!(saved),
            };
            let Ok((offer, body)) =
                sdp::Offer::create(self.local.ip(), true, saved.media_direction).await
            else {
                continue;
            };
            let Ok(seat) = self
                .rooms
                .join(room, entry, format!("sip:{id}"), target.extension.clone())
                .await
            else {
                continue;
            };
            let dialog = Dialog {
                secure: true,
                local_seq: saved.local_seq,
                branch: rand::random(),
                from: target.local.clone(),
                to: target.remote.clone(),
                uri: format!("sips:{}@{}", target.extension, peer.address),
            };
            let request = dialog.request(self.local, &id, "INVITE", &body);
            let stats = CallStats::new(
                &id,
                room,
                "sip",
                if saved.outbound {
                    "outbound"
                } else {
                    "inbound"
                },
                "recovering",
            );
            self.calls.insert(
                id.clone(),
                Call {
                    peer,
                    media_direction: saved.media_direction,
                    published_mute: saved.self_muted,
                    keys: super::Keypad::new(saved.self_muted),
                    info_seq: saved.info_seq,
                    events: None,
                    room,
                    dialog,
                    remote_keys: saved.keys,
                    extension: target.extension.clone(),
                    answer: String::new(),
                    invite_seq: saved.sequence,
                    outbound: saved.outbound,
                    phase: Phase::Ringing(offer, stats, Some(seat)),
                    deadline: Instant::now() + Duration::from_secs(8),
                    retry: None,
                    glare: Some(Glare::Eligible),
                },
            );
            if self.sync_call(&id).await.is_err() || self.socket.send(peer, &request).await.is_err()
            {
                if let Some(call) = self.calls.remove(&id) {
                    call.stop(&self.rooms).await;
                }
                let _ = self.sync_call(&id).await;
            }
        }
        owners
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database"]
    async fn standby_checks_multiple_owners_without_taking_over_on_a_hint() {
        use tokio::time::{Duration, timeout};
        let db = crate::store::Store::open(&std::env::var("RTP_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        let node = || format!("{:032x}", rand::random::<u128>());
        let (a, _listener_a, _lease_a) = Control::open(db.clone(), node()).await.unwrap();
        let (b, _listener_b, lease_b) = Control::open(db.clone(), node()).await.unwrap();
        b.register("6107", 60).await.unwrap();
        let owner = || async {
            sqlx::query_scalar::<_, String>(db.sql(Statement::SipOwner))
                .bind("extension")
                .bind("6107")
                .fetch_one(&db.pool)
                .await
                .unwrap()
        };
        assert_eq!(owner().await, b.node);
        let probe = a.watch_owners(vec![a.node.clone(), b.node.clone()]);
        tokio::pin!(probe);
        assert!(
            timeout(Duration::from_millis(100), &mut probe)
                .await
                .is_err()
        );
        drop(lease_b);
        timeout(Duration::from_secs(1), probe).await.unwrap();
        // The lease and registration survive until an authoritative scan
        // finds a matching dialog and rechecks the exclusive session lock.
        assert_eq!(owner().await, b.node);
        a.close().await;
        b.close().await;
    }

    #[test]
    fn never_reinterpret_ambiguous_tags_as_new_calls() {
        let value = "<sips:9123@localhost>;tag=x;tag=y";
        assert!(in_dialog(value));
        assert!(tag(value).is_none());
        assert_eq!(tag("<sips:1@test;tag=uri>;TAG=dialog"), Some("dialog"));
    }
}
