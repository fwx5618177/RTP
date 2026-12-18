//! SIP dialog state machine. One owner serializes signaling and dialog teardown.
use crate::{
    rooms::{Entry, Member, Rooms},
    rtp,
    rtp::{
        Direction, Link,
        dtmf::{Events, Keypad},
    },
    telemetry::CallStats,
};
pub mod control;
pub mod digest;
mod events;
mod message;
mod recovery;
use message::{Dialog, Message, user};
mod sdp;
pub mod transport;
use axum::http::StatusCode;
use control::Control;
use std::{
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{self, Instant},
};
use transport::{Event, Peer, Transport};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dial {
    extension: String,
    room_id: String,
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    call_id: String,
}

#[derive(PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    call_id: String,
    room_id: String,
    extension: String,
    direction: &'static str,
    state: &'static str,
    self_muted: bool,
    telephone_event: bool,
    media_direction: Direction,
}

const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

enum Phase {
    WaitingAck(Link, Member, CallStats),
    Ringing(sdp::Offer, CallStats, Option<Member>),
    Cancelling,
    Active(JoinHandle<()>, mpsc::Sender<Link>, u64),
}
struct Call {
    keys: std::sync::Arc<Keypad>,
    events: Option<Events>,
    published_mute: bool,
    info_seq: Option<u32>,
    media_direction: Direction,
    remote_keys: HashSet<[u8; 32]>,
    invite_seq: Option<u32>,
    room: u16,
    extension: String,
    retry: Option<(Instant, Duration, String)>,
    glare: Option<recovery::Glare>,
    peer: Peer,
    deadline: Instant,
    phase: Phase,
    answer: String,
    outbound: bool,
    dialog: Dialog,
}
impl Call {
    fn status(&self, id: &str) -> Status {
        Status {
            call_id: id.to_owned(),
            room_id: self.room.to_string(),
            extension: self.extension.clone(),
            direction: if self.outbound { "outbound" } else { "inbound" },
            media_direction: self.media_direction,
            self_muted: self.keys.muted(),
            telephone_event: self.events.is_some(),
            state: match self.phase {
                Phase::WaitingAck(..) => "waiting_ack",
                Phase::Ringing(_, _, Some(_)) => "recovering",
                Phase::Ringing(..) if self.retry.is_none() => "ringing",
                Phase::Ringing(..) => "inviting",
                Phase::Cancelling => "cancelling",
                Phase::Active(..) if self.media_direction != Direction::SendRecv => "held",
                Phase::Active(..) => "answered",
            },
        }
    }
    async fn stop(self, rooms: &Rooms) {
        // Finalize membership before confirming BYE to the peer or operator.
        let id = match self.phase {
            Phase::Active(handle, _, id) => {
                handle.abort();
                let _ = handle.await;
                id
            }
            Phase::WaitingAck(_, member, _) | Phase::Ringing(_, _, Some(member)) => member.id,
            _ => return,
        };
        let _ = rooms.leave(self.room, id, None).await;
    }
    fn expired(&self) -> bool {
        match &self.phase {
            Phase::Active(handle, _, _) => handle.is_finished(),
            _ => Instant::now() >= self.deadline,
        }
    }
}

fn start(link: Link, member: Member, mut stats: CallStats, keys: std::sync::Arc<Keypad>) -> Phase {
    stats.state("connected");
    let (tx, rx) = mpsc::channel(1);
    let id = member.id;
    Phase::Active(
        tokio::spawn(async move {
            if let Err(err) = rtp::stream(link, member, keys, rx, &mut stats).await {
                stats.fail("rtp_error");
                eprintln!("RTP stream ended: {err}");
            }
        }),
        tx,
        id,
    )
}

fn retry(message: String) -> (Instant, Duration, String) {
    let interval = Duration::from_millis(500);
    (Instant::now() + interval, interval, message)
}

struct Switch {
    digest: digest::Authenticator,
    control: Control,
    socket: Transport,
    local: SocketAddr,
    rooms: Rooms,
    registrations: HashMap<String, (Peer, Instant)>,
    check_registrations: bool,
    calls: HashMap<String, Call>,
}

impl Switch {
    async fn transmit(&self, peer: Peer, msg: &str) {
        if let Err(e) = self.socket.send(peer, msg).await {
            eprintln!("SIP send: {e}");
        }
    }

    async fn outgoing(&mut self, dial: Dial) -> Result<Receipt, StatusCode> {
        let room = dial
            .room_id
            .parse::<u16>()
            .ok()
            .filter(|&r| r > 0)
            .ok_or(StatusCode::BAD_REQUEST)?;
        let ext = dial.extension;
        let &(peer, _) = self
            .registrations
            .get(&ext)
            .filter(|(_, expires)| *expires > Instant::now())
            .ok_or(StatusCode::NOT_FOUND)?;
        if self.calls.len() >= 256 {
            return Err(UNAVAILABLE);
        }
        let call_id = format!("{:032x}", rand::random::<u128>());
        let stats = CallStats::new(&call_id, room, "sip", "outbound", "inviting");
        let secure = self.socket.secure();
        let scheme = if secure { "sips" } else { "sip" };
        let (media, body) = sdp::Offer::create(self.local.ip(), secure, Direction::SendRecv)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let uri = format!("{scheme}:{ext}@{}", peer.address);
        let leg = Dialog {
            local_seq: 1,
            secure,
            branch: rand::random(),
            from: format!("<{scheme}:9{room}@{}>;tag={call_id}", self.local),
            to: format!("<{uri}>"),
            uri,
        };
        let invite = leg.request(self.local, &call_id, "INVITE", &body);
        self.socket
            .send(peer, &invite)
            .await
            .map_err(|_| UNAVAILABLE)?;
        self.calls.insert(
            call_id.clone(),
            Call {
                media_direction: Direction::SendRecv,
                invite_seq: None,
                published_mute: false,
                keys: Keypad::new(false),
                info_seq: None,
                events: None,
                remote_keys: HashSet::new(),
                peer,
                deadline: Instant::now() + Duration::from_secs(30),
                room,
                extension: ext,
                glare: None,
                retry: Some(retry(invite)),
                phase: Phase::Ringing(media, stats, None),
                answer: String::new(),
                outbound: true,
                dialog: leg,
            },
        );
        Ok(Receipt { call_id })
    }

    async fn incoming(
        &mut self,
        msg: &Message<'_>,
        peer: Peer,
        id: &str,
    ) -> Result<String, &'static str> {
        let seq = msg.sequence("INVITE").ok_or("400 Invalid CSeq")?;
        if let Some(call) = self.calls.get_mut(id) {
            if call.invite_seq == Some(seq) {
                return if call.answer.is_empty() {
                    Err("500 Invalid CSeq")
                } else {
                    Ok(call.answer.clone())
                };
            }
            if call.info_seq.is_some_and(|last| seq <= last)
                || call.invite_seq.is_some_and(|previous| previous > seq)
            {
                return Err("500 Invalid CSeq");
            }
            let Phase::Active(_, tx, _) = &call.phase else {
                return Err("491 Request Pending");
            };
            let description = sdp::Description::parse(msg.body, peer.ip(), msg.secure)
                .ok_or("488 Not Acceptable Here")?;
            let key = description.key_id();
            if key.is_some_and(|k| call.remote_keys.contains(&k) || call.remote_keys.len() >= 128) {
                return Err("488 Not Acceptable Here");
            }
            let (link, body) = description.answer(self.local.ip(), peer.ip()).await?;
            // Reserve the channel, persist the candidate state, then switch
            // transports. A failed checkpoint leaves the current call intact.
            if call.keys.busy() {
                return Err("491 Request Pending");
            }
            let permit = tx.try_reserve().map_err(|_| "491 Request Pending")?;
            self.control
                .checkpoint(
                    id,
                    call,
                    self.digest.enabled(),
                    Some((seq, key, link.direction)),
                )
                .await
                .map_err(|_| "503 Service Unavailable")?;
            call.media_direction = link.direction;
            call.events = link.events;
            permit.send(link);
            call.remote_keys.extend(key);
            call.answer = msg.answer_in_dialog(self.local, &body, &call.dialog);
            call.invite_seq = Some(seq);
            return Ok(call.answer.clone());
        }
        if self.calls.len() >= 256 {
            return Err("503 Service Unavailable");
        }
        let recovered = recovery::in_dialog(msg.get("To").unwrap());
        let description = sdp::Description::parse(msg.body, peer.ip(), msg.secure);
        let (room, entry, outbound, mut remote_keys, local_seq, self_muted) = if recovered {
            let key = description
                .as_ref()
                .ok_or("488 Not Acceptable Here")?
                .key_id();
            let resume = self
                .control
                .recover_dialog(id, msg, peer, self.digest.enabled(), seq, key)
                .await?;
            (
                resume.room,
                resume.entry,
                resume.outbound,
                resume.keys,
                resume.local_seq,
                resume.self_muted,
            )
        } else {
            let room = user(msg.first)
                .and_then(|s| s.strip_prefix('9'))
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|&n| n > 0)
                .ok_or("404 Not Found")?;
            (room, Entry::Sip, false, HashSet::new(), 1, false)
        };
        let mut stats = CallStats::new(
            id,
            room,
            "sip",
            if outbound { "outbound" } else { "inbound" },
            "inviting",
        );
        let description = description.ok_or_else(|| {
            stats.fail("invalid_sdp");
            "488 Not Acceptable Here"
        })?;
        remote_keys.extend(description.key_id());
        let (link, body) = description.answer(self.local.ip(), peer.ip()).await?;
        let member = self
            .rooms
            .join(
                room,
                entry,
                format!("sip:{id}"),
                user(msg.get("From").unwrap()).unwrap_or("SIP").to_string(),
            )
            .await
            .map_err(|code| {
                stats.fail("room_unavailable");
                if recovered && code == StatusCode::NOT_FOUND {
                    "481 Call Does Not Exist"
                } else {
                    "486 Busy Here"
                }
            })?;
        let answer = msg.respond("200 OK", self.local, &body);
        let remote = msg.get("From").unwrap();
        let ext = user(remote).unwrap_or("SIP");
        let scheme = if msg.secure { "sips" } else { "sip" };
        let dialog = Dialog {
            local_seq,
            secure: msg.secure,
            branch: rand::random(),
            uri: format!(
                "{scheme}:{}@{}",
                msg.get("Contact").and_then(user).unwrap_or(ext),
                peer.address
            ),
            from: Message::parse(&answer, msg.secure)
                .unwrap()
                .get("To")
                .unwrap()
                .to_string(),
            to: remote.to_string(),
        };
        stats.state("waiting_ack");
        self.calls.insert(
            id.to_string(),
            Call {
                media_direction: link.direction,
                invite_seq: Some(seq),
                published_mute: self_muted,
                keys: Keypad::new(self_muted),
                info_seq: None,
                events: link.events,
                remote_keys,
                peer,
                deadline: Instant::now() + Duration::from_secs(10),
                room,
                extension: user(msg.get("From").unwrap()).unwrap_or("SIP").to_owned(),
                glare: None,
                retry: Some(retry(answer.clone())),
                phase: Phase::WaitingAck(link, member, stats),
                answer: answer.clone(),
                outbound,
                dialog,
            },
        );
        // Publish the route before returning the SDP answer. In particular,
        // two different gateways must never acknowledge the same Call-ID.
        if let Err(code) = self.sync_call(id).await {
            if let Some(call) = self.calls.remove(id) {
                call.stop(&self.rooms).await;
            }
            return Err(if code == StatusCode::CONFLICT {
                "482 Loop Detected"
            } else {
                "503 Service Unavailable"
            });
        }
        Ok(answer)
    }

    async fn reply(&mut self, msg: &Message<'_>, id: &str) {
        let Some(status) = msg
            .first
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
        else {
            return;
        };
        let Some(call) = self.calls.get_mut(id) else {
            return;
        };
        let leg = &mut call.dialog;
        if (!call.outbound && leg.local_seq == 1)
            || msg.sequence("INVITE") != Some(leg.local_seq)
            || !msg.matches_branch(leg.branch)
            || recovery::tag(msg.get("From").unwrap()) != recovery::tag(&leg.from)
            || (leg.local_seq > 1
                && status >= 200
                && recovery::tag(msg.get("To").unwrap()) != recovery::tag(&leg.to))
        {
            return;
        }
        if !matches!(call.phase, Phase::Ringing(..) | Phase::Cancelling) {
            // ACK a retransmitted answer without mutating the established dialog.
            if (200..300).contains(&status)
                && recovery::tag(msg.get("To").unwrap()) == recovery::tag(&leg.to)
            {
                let ack = leg.request(self.local, id, "ACK", "");
                let peer = call.peer;
                self.transmit(peer, &ack).await;
            }
            return;
        }
        if matches!(call.glare, Some(recovery::Glare::Waiting(_))) {
            if status == 491 {
                let ack = leg.rejected_ack(self.local, id);
                let peer = call.peer;
                self.transmit(peer, &ack).await;
            }
            return;
        }
        if status < 200 {
            if let Phase::Ringing(_, stats, _) = &mut call.phase {
                stats.state("ringing");
                call.retry = None;
            }
            return;
        }
        call.retry = None;
        leg.to = msg.get("To").unwrap().to_string();
        let ack = if status >= 300 {
            leg.rejected_ack(self.local, id)
        } else {
            leg.request(self.local, id, "ACK", "")
        };
        let peer = call.peer;
        self.transmit(peer, &ack).await;
        let mut call = self.calls.remove(id).unwrap();
        if status == 491
            && matches!(call.glare, Some(recovery::Glare::Eligible))
            && matches!(call.phase, Phase::Ringing(_, _, Some(_)))
            && call.dialog.local_seq < i32::MAX as u32 - 1
        {
            call.glare = Some(recovery::Glare::backoff(call.outbound));
            self.calls.insert(id.to_owned(), call);
            return;
        }
        call.glare = None;
        if matches!(call.phase, Phase::Cancelling) {
            // A 2xx racing CANCEL still creates a dialog: ACK above, then BYE.
            if status < 300 {
                let bye = call.dialog.request(self.local, id, "BYE", "");
                self.transmit(peer, &bye).await;
            }
            return;
        }
        if let Phase::Ringing(socket, mut stats, resumed) = call.phase {
            if status >= 300 {
                stats.fail("sip_rejected");
                if let Some(member) = resumed {
                    let _ = self.rooms.leave(call.room, member.id, None).await;
                }
                return;
            }
            let leg = &call.dialog;
            let accepted = socket
                .accept(msg.body, peer.ip())
                .await
                .ok()
                .filter(|(_, key)| {
                    key.is_none_or(|k| {
                        call.remote_keys.len() < 128 && !call.remote_keys.contains(&k)
                    })
                });
            let mut member_holder = match resumed {
                Some(existing) => Some(existing),
                None if accepted.is_some() => self
                    .rooms
                    .join(
                        call.room,
                        Entry::Sip,
                        format!("sip:{id}"),
                        user(&leg.uri).unwrap_or("SIP").to_string(),
                    )
                    .await
                    .ok(),
                None => None,
            };
            if let Some((link, key)) = accepted
                && let Some(member) = member_holder.take()
            {
                call.media_direction = link.direction;
                call.events = link.events;
                call.remote_keys.extend(key);
                call.phase = start(link, member, stats, call.keys.clone());
            } else {
                if let Some(member) = member_holder {
                    let _ = self.rooms.leave(call.room, member.id, None).await;
                }
                stats.fail("media_setup");
                self.transmit(peer, &leg.request(self.local, id, "BYE", ""))
                    .await;
                return;
            }
        }
        self.calls.insert(id.to_owned(), call);
    }

    async fn receive(&mut self, peer: Peer, msg: Message<'_>) {
        let id = msg.get("Call-ID").unwrap();
        if id.is_empty()
            || id.len() > 256
            || id.chars().any(char::is_control)
            || self.calls.get(id).is_some_and(|c| c.peer != peer)
        {
            return;
        }
        let proof = match self.digest.check(&msg, peer, self.local) {
            Ok(proof) => proof,
            Err(reply) => return self.transmit(peer, &reply).await,
        };
        let method = msg.first.split_whitespace().next().unwrap_or("");
        if matches!(method, "INVITE" | "BYE" | "ACK" | "INFO")
            && let Some(call) = self.calls.get(id)
        {
            let local = msg.get("To").unwrap();
            let remote = msg.get("From").unwrap();
            // Some trusted UDP clients omit the local tag. A supplied tag
            // must always identify this dialog, even on a shared TLS flow.
            if (method == "INFO"
                && (!recovery::in_dialog(local) || recovery::tag(remote).is_none()))
                || (recovery::in_dialog(local)
                    && recovery::tag(local)
                        .is_none_or(|v| Some(v) != recovery::tag(&call.dialog.from)))
                || recovery::tag(remote) != recovery::tag(&call.dialog.to)
                || user(remote) != user(&call.dialog.to)
            {
                if method != "ACK" {
                    self.transmit(
                        peer,
                        &msg.respond("481 Call Does Not Exist", self.local, ""),
                    )
                    .await;
                }
                return;
            }
        }
        let status = match method {
            "REGISTER" => {
                let Some(ext) = user(msg.get("To").unwrap()) else {
                    return;
                };
                let ttl = msg
                    .get("Expires")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(3600)
                    .min(3600);
                if ext.is_empty()
                    || ext.len() > 128
                    || ext.chars().any(char::is_control)
                    || (ttl > 0
                        && self.registrations.len() >= 256
                        && !self.registrations.contains_key(ext))
                {
                    return;
                }
                if self.control.register(ext, ttl as i32).await.is_err() {
                    self.transmit(
                        peer,
                        &msg.respond("503 Service Unavailable", self.local, ""),
                    )
                    .await;
                    return;
                }
                if ttl == 0 {
                    self.registrations.remove(ext);
                } else {
                    if self.control.auto_resume {
                        self.check_registrations = true;
                    }
                    self.registrations.insert(
                        ext.to_string(),
                        (peer, Instant::now() + Duration::from_secs(ttl)),
                    );
                }
                "200 OK"
            }
            "SIP/2.0" => return self.reply(&msg, id).await,
            "INVITE" => match self.incoming(&msg, peer, id).await {
                Ok(answer) => {
                    self.digest.remember(proof, &answer);
                    return self.transmit(peer, &answer).await;
                }
                Err(status) => status,
            },
            "ACK" => {
                if self
                    .calls
                    .get(id)
                    .is_none_or(|c| c.invite_seq != msg.sequence("ACK"))
                {
                    return;
                }
                if let Some(mut call) = self.calls.remove(id) {
                    if let Phase::WaitingAck(link, member, stats) = call.phase {
                        call.retry = None;
                        call.phase = start(link, member, stats, call.keys.clone());
                    }
                    self.calls.insert(id.to_string(), call);
                }
                return;
            }
            "INFO" => self.info(id, &msg).err().unwrap_or("200 OK"),
            "BYE" => {
                if let Some(call) = self.calls.remove(id) {
                    call.stop(&self.rooms).await;
                    "200 OK"
                } else {
                    "481 Call Does Not Exist"
                }
            }
            "CANCEL" => {
                if self.calls.contains_key(id) {
                    "200 OK"
                } else {
                    "481 Call Does Not Exist"
                }
            }
            "OPTIONS" => "200 OK",
            _ => "501 Not Implemented",
        };
        let answer = msg.respond(status, self.local, "");
        self.digest.remember(proof, &answer);
        self.transmit(peer, &answer).await;
    }

    fn info(&mut self, id: &str, msg: &Message<'_>) -> Result<(), &'static str> {
        let call = self
            .calls
            .get_mut(id)
            .filter(|c| matches!(c.phase, Phase::Active(..)))
            .ok_or("481 Call Does Not Exist")?;
        let n = msg.sequence("INFO").ok_or("400 Invalid CSeq")?;
        if call.invite_seq.is_some_and(|s| s >= n) || call.info_seq.is_some_and(|s| s > n) {
            return Err("500 Invalid CSeq");
        }
        let key = events::info(msg)?;
        if call.info_seq != Some(n) {
            call.info_seq = Some(n);
            call.keys.press(key);
        }
        Ok(())
    }

    async fn finish(&mut self, id: &str) -> bool {
        let Some(mut call) = self.calls.remove(id) else {
            return false;
        };
        if matches!(call.phase, Phase::WaitingAck(..)) {
            self.calls.insert(id.to_owned(), call);
            return false;
        }
        let leg = &call.dialog;
        if matches!(call.phase, Phase::Active(..))
            || matches!(call.glare, Some(recovery::Glare::Waiting(_)))
        {
            self.transmit(call.peer, &leg.request(self.local, id, "BYE", ""))
                .await;
            call.stop(&self.rooms).await;
        } else {
            let cancel = leg.request(self.local, id, "CANCEL", "");
            self.transmit(call.peer, &cancel).await;
            if let Phase::Ringing(_, stats, _) = &mut call.phase {
                stats.fail(if Instant::now() >= call.deadline {
                    "invite_timeout"
                } else {
                    "cancelled"
                });
            }
            if let Phase::Ringing(_, _, Some(member)) = &call.phase {
                let _ = self.rooms.leave(call.room, member.id, None).await;
            }
            call.phase = Phase::Cancelling;
            call.glare = None;
            call.retry = None;
            call.deadline = Instant::now() + Duration::from_secs(8);
            self.calls.insert(id.to_owned(), call);
        }
        true
    }

    async fn disconnected(&mut self, peer: Peer) {
        let extensions: Vec<_> = self
            .registrations
            .iter()
            .filter(|(_, v)| v.0 == peer)
            .map(|(ext, _)| ext.clone())
            .collect();
        for ext in extensions {
            self.registrations.remove(&ext);
            let _ = self.control.register(&ext, 0).await;
        }
        let calls: Vec<_> = self
            .calls
            .iter()
            .filter(|(_, c)| c.peer == peer)
            .map(|(id, _)| id.clone())
            .collect();
        for id in calls {
            if let Some(call) = self.calls.remove(&id) {
                call.stop(&self.rooms).await;
            }
            let _ = self.sync_call(&id).await;
        }
    }

    async fn sweep(&mut self) {
        let now = Instant::now();
        let mut expired = Vec::new();
        let mut changed = Vec::new();
        let mut reinvites = Vec::new();
        for (id, c) in &mut self.calls {
            if c.expired() {
                expired.push(id.clone());
                continue;
            }
            if matches!(c.glare, Some(recovery::Glare::Waiting(at)) if at<=now) {
                reinvites.push(id.clone());
            }
            let muted = c.keys.muted();
            if c.published_mute != muted {
                changed.push((id.clone(), muted));
            }
            // A successful INVITE response still needs end-to-end ACK even
            // when the immediate signaling hop uses a reliable transport.
            if (!self.socket.secure() || matches!(c.phase, Phase::WaitingAck(..)))
                && let Some((at, delay, msg)) = &mut c.retry
                && *at <= now
            {
                let _ = self.socket.send(c.peer, msg).await;
                *delay = (*delay * 2).min(Duration::from_secs(4));
                *at = now + *delay;
            }
        }
        for id in reinvites {
            if self.retry_takeover(&id).await.is_err() {
                if let Some(call) = self.calls.remove(&id) {
                    call.stop(&self.rooms).await;
                }
                let _ = self.sync_call(&id).await;
            }
        }
        for (id, muted) in changed {
            if self.sync_call(&id).await.is_ok()
                && let Some(c) = self.calls.get_mut(&id)
            {
                c.published_mute = muted;
            }
        }
        for id in expired {
            let call = &self.calls[&id];
            if matches!(call.phase, Phase::Ringing(..) | Phase::Active(..)) {
                self.finish(&id).await;
            } else if let Some(Call {
                phase: Phase::WaitingAck(_, _, mut stats),
                ..
            }) = self.calls.remove(&id)
            {
                stats.fail("ack_timeout");
            }
            let _ = self.sync_call(&id).await;
        }
        self.registrations.retain(|_, (_, expires)| *expires > now);
    }
}

pub enum ServeError {
    Database(sqlx::Error),
    Transport(io::Error),
}

pub async fn serve(
    socket: Transport,
    rooms: Rooms,
    control: Control,
    mut commands: sqlx::postgres::PgListener,
    digest: digest::Authenticator,
) -> Result<(), ServeError> {
    let mut pbx = Switch {
        digest,
        control,
        local: socket.local_addr(),
        socket,
        rooms,
        registrations: HashMap::new(),
        check_registrations: false,
        calls: HashMap::new(),
    };
    let mut recovery = time::interval(Duration::from_millis(250));
    recovery.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let control = pbx.control.clone();
    let mut owners = std::pin::pin!(control.watch_owners(Vec::new()));
    let mut sweep = time::interval(Duration::from_millis(100));

    loop {
        tokio::select! {
            cmd = commands.recv() => match cmd {
                Ok(event) => pbx.command(event.payload()).await,
                Err(e) => return Err(ServeError::Database(e)),
            },
            result = pbx.socket.receive() => match result.map_err(ServeError::Transport)? {
                Event::Closed(peer) => pbx.disconnected(peer).await,
                Event::Open(..) => unreachable!(),
                Event::Message(peer, raw) => {
                    let Some(msg) = Message::parse(&raw, pbx.socket.secure()) else { continue };
                    let id = msg.get("Call-ID").unwrap();
                    let invite = msg.first.starts_with("INVITE ") && !pbx.calls.contains_key(id);
                    let before = pbx.status(id);
                    pbx.receive(peer, msg).await;
                    if pbx.check_registrations {
                        pbx.check_registrations=false;
                        recovery.reset_immediately();
                    }
                    if !invite && before != pbx.status(id) && let Err(code) = pbx.sync_call(id).await {
                        eprintln!("SIP directory update failed: {code}");
                    }
                }
            },
            _ = &mut owners => {
                owners.set(control.watch_owners(Vec::new()));
                recovery.reset_immediately();
            }
            _ = recovery.tick(), if control.auto_resume && !pbx.registrations.is_empty() => {
                owners.set(control.watch_owners(pbx.resume_registered().await));
            }
            _ = sweep.tick() => pbx.sweep().await,
        }
    }
}
