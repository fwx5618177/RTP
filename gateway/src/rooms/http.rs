use super::{MAX_MEMBERS, Rooms, directory};
use crate::{api::Response, store::Error};
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode as Code,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Create {
    room_id: Option<String>,
    room_name: String,
    user_id: String,
    #[serde(default)]
    config: serde_json::Map<String, Value>,
}
fn validate(config: &serde_json::Map<String, Value>) -> Result<usize, Code> {
    let cap = match config.get("maxParticipants") {
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=MAX_MEMBERS as u64).contains(n))
            .ok_or(Code::BAD_REQUEST)? as usize,
        None => 10,
    };
    if ["audioEnabled", "videoEnabled"]
        .iter()
        .any(|key| config.get(*key).is_some_and(|v| !v.is_boolean()))
    {
        return Err(Code::BAD_REQUEST);
    }
    if let Some(audio) = config.get("audioConfig")
        && (!audio.is_object()
            || audio
                .get("sampleRate")
                .is_some_and(|v| !matches!(v.as_u64(), Some(8000 | 16000 | 32000 | 44100 | 48000)))
            || audio
                .get("channels")
                .is_some_and(|v| !matches!(v.as_u64(), Some(1 | 2))))
    {
        return Err(Code::BAD_REQUEST);
    }
    Ok(cap)
}

pub async fn create(
    State(rooms): State<Rooms>,
    Json(req): Json<Create>,
) -> Result<(Code, Json<Value>), Code> {
    let cap = validate(&req.config)?;
    if req.room_name.trim().is_empty() || req.room_name.len() > 128 || req.user_id.trim().is_empty()
    {
        return Err(Code::BAD_REQUEST);
    }

    let id = req
        .room_id
        .map(|id| {
            id.parse::<u16>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or(Code::BAD_REQUEST)
        })
        .transpose()?;
    let id = directory::create(
        &rooms.db,
        id,
        &req.room_name,
        &req.user_id,
        cap,
        Value::Object(req.config),
    )
    .await?;
    Ok((Code::CREATED, get(State(rooms), Path(id)).await?))
}
pub async fn delete(State(rooms): State<Rooms>, Path(id): Path<u16>) -> Result<Code, Code> {
    directory::delete(&rooms.db, id).await?;
    Ok(Code::NO_CONTENT)
}
pub async fn list(State(rooms): State<Rooms>) -> Response {
    Ok(Json(Value::Array(directory::list(&rooms.db, None).await?)))
}
pub async fn get(State(rooms): State<Rooms>, Path(id): Path<u16>) -> Response {
    directory::list(&rooms.db, Some(id))
        .await?
        .pop()
        .map(Json)
        .ok_or(Code::NOT_FOUND)
}
pub async fn participants(State(rooms): State<Rooms>, Path(id): Path<u16>) -> Response {
    let db = &rooms.db;
    let mut session = db.session();
    let mut tx = session.begin().await.map_err(Error::from)?;
    let ps = directory::members(db, &mut tx, id).await?;
    tx.commit().await.map_err(Error::from)?;
    drop(session);
    if ps.is_empty() && directory::list(db, Some(id)).await?.is_empty() {
        return Err(Code::NOT_FOUND);
    }
    let active = ps
        .iter()
        .filter(|p| p.get::<i32, _>("audio_level") > 0)
        .max_by_key(|p| p.get::<i32, _>("audio_level"))
        .map(|p| p.get::<i64, _>("member").to_string());
    Ok(Json(
        json!({"count":ps.len(),"recording":ps.first().is_some_and(|p|p.get::<bool,_>("recording")),"activeSpeakerId":active,"participants":ps.iter().map(directory::describe).collect::<Vec<_>>()}),
    ))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    room_id: String,
    user_id: String,
    display: Option<String>,
}
impl Entry {
    fn id(&self) -> Result<u16, Code> {
        if self.user_id.trim().is_empty() || self.user_id.len() > 128 {
            return Err(Code::BAD_REQUEST);
        }
        self.room_id
            .parse()
            .ok()
            .filter(|n| *n != 0)
            .ok_or(Code::BAD_REQUEST)
    }
}
pub async fn reserve(State(rooms): State<Rooms>, Json(req): Json<Entry>) -> Response {
    let room = req.id()?;

    let display = req.display.unwrap_or_else(|| req.user_id.clone());
    if display.len() > 128 {
        return Err(Code::BAD_REQUEST);
    }
    let member = rooms
        .join(
            room,
            super::Entry::Reservation,
            req.user_id.clone(),
            display,
        )
        .await?;
    Ok(Json(
        json!({"id":member.id.to_string(),"roomId":req.room_id,"userId":req.user_id}),
    ))
}
pub async fn leave(State(rooms): State<Rooms>, Json(req): Json<Entry>) -> Result<Code, Code> {
    let room = req.id()?;
    let db = &rooms.db;
    let mut session = db.session();
    let mut tx = session.begin().await.map_err(Error::from)?;
    let id = directory::members(db, &mut tx, room)
        .await?
        .into_iter()
        .find(|p| p.get::<&str, _>("user_id") == req.user_id)
        .ok_or(Code::NOT_FOUND)?
        .get::<i64, _>("member");
    tx.commit().await.map_err(Error::from)?;
    drop(session);
    rooms.leave(room, id as u64, None).await?;
    Ok(Code::NO_CONTENT)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAudio {
    user_id: String,
    audio: Audio,
}
#[derive(Deserialize)]
pub struct Audio {
    muted: bool,
}
pub async fn configure(
    State(rooms): State<Rooms>,
    Path(id): Path<u16>,
    Json(req): Json<SetAudio>,
) -> Response {
    Ok(Json(
        directory::mute(
            &rooms.db,
            id,
            Some(req.user_id),
            None,
            req.audio.muted,
            None,
        )
        .await?,
    ))
}
pub async fn set_mute(
    State(rooms): State<Rooms>,
    Extension(identity): Extension<crate::access::Identity>,
    Path((id, member)): Path<(u16, u64)>,
    Json(audio): Json<Audio>,
) -> Response {
    let member = i64::try_from(member).map_err(|_| Code::NOT_FOUND)?;
    Ok(Json(
        directory::mute(
            &rooms.db,
            id,
            None,
            Some(member),
            audio.muted,
            identity.owner,
        )
        .await?,
    ))
}
