//! Shared room directory. Membership changes lock their parent row until commit.
use super::MAX_MEMBERS;
use crate::store::Statement;
use crate::store::{Error, Store};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};

pub type Tx<'a> = Transaction<'a, Postgres>;
pub type Result<T> = std::result::Result<T, Error>;

pub fn describe(p: &PgRow) -> Value {
    json!({"id":p.get::<i64,_>("member").to_string(),"roomId":p.get::<i32,_>("room").to_string(),
        "userId":p.get::<&str,_>("user_id"),"display":p.get::<&str,_>("display"),
        "kind":p.get::<&str,_>("kind"),"audioMuted":p.get::<bool,_>("muted"),
        "speaking":p.get::<i32,_>("audio_level")>0,"audioLevel":p.get::<i32,_>("audio_level"),
        "framesReceived":p.get::<i64,_>("frames"),"outputDrops":p.get::<i64,_>("drops")})
}
pub async fn list(db: &Store, id: Option<u16>) -> Result<Vec<Value>> {
    let rows = sqlx::query(db.sql(Statement::RoomsList))
        .bind(id.map(i32::from))
        .fetch_all(&db.pool)
        .await?;
    Ok(rows
        .iter()
        .map(|r| {
            json!({"roomId":r.get::<i32,_>("id").to_string(),
        "roomName":r.get::<&str,_>("name"),"creator":r.get::<&str,_>("creator"),
        "maxParticipants":r.get::<i32,_>("capacity"),"participants":r.get::<i64,_>("participants"),
        "persistent":r.get::<bool,_>("persistent"),"uuid":r.get::<&str,_>("uuid"),
        "config":r.get::<Value,_>("config"),"createdAt":r.get::<&str,_>("created_at"),
        "updatedAt":r.get::<&str,_>("updated_at")})
        })
        .collect())
}
pub async fn members(db: &Store, tx: &mut Tx<'_>, id: u16) -> Result<Vec<PgRow>> {
    Ok(sqlx::query(db.sql(Statement::RoomsMembers))
        .bind(i32::from(id))
        .fetch_all(&mut **tx)
        .await?)
}
async fn allocate(db: &Store, tx: &mut Tx<'_>, id: Option<u16>) -> Result<()> {
    if let Some(room) = id {
        sqlx::query(db.sql(Statement::RoomsClaimNumber))
            .bind(i32::from(room))
            .execute(&mut **tx)
            .await?;
        return Ok(());
    }
    sqlx::query(db.sql(Statement::RoomsAllocate))
        .execute(&mut **tx)
        .await?;
    Ok(())
}
async fn insert(
    db: &Store,
    tx: &mut Tx<'_>,
    id: u16,
    name: &str,
    creator: &str,
    capacity: usize,
    config: Option<Value>,
) -> Result<()> {
    sqlx::query(db.sql(Statement::RoomsInsert))
        .bind(i32::from(id))
        .bind(name)
        .bind(creator)
        .bind(capacity as i32)
        .bind(config.is_some())
        .bind(config.unwrap_or_else(|| json!({})))
        .execute(&mut **tx)
        .await?;
    Ok(())
}
async fn notify(db: &Store, tx: &mut Tx<'_>, id: u16, kind: &str) -> Result<()> {
    let event = json!({"roomId":id.to_string(),"type":kind});
    sqlx::query(db.sql(Statement::RoomsEvent))
        .bind(event.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(())
}
pub async fn create(
    db: &Store,
    id: Option<u16>,
    name: &str,
    creator: &str,
    cap: usize,
    config: Value,
) -> Result<u16> {
    let mut session = db.session();
    let mut tx = session.begin().await?;
    allocate(db, &mut tx, id).await?;
    let id = match id {
        Some(id) => id,
        None => sqlx::query_scalar::<_, i32>(db.sql(Statement::RoomsNext))
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Conflict)? as u16,
    };
    insert(db, &mut tx, id, name, creator, cap, Some(config)).await?;
    notify(db, &mut tx, id, "created").await?;
    tx.commit().await?;
    Ok(id)
}
async fn lock(db: &Store, tx: &mut Tx<'_>, id: u16) -> Result<Option<(i32, bool)>> {
    Ok(sqlx::query_as(db.sql(Statement::RoomsLock))
        .bind(i32::from(id))
        .fetch_optional(&mut **tx)
        .await?)
}
pub async fn admission(db: &Store, tx: &mut Tx<'_>, id: u16) -> Result<(usize, bool)> {
    let mut capacity = lock(db, tx, id).await?;
    if capacity.is_none() {
        allocate(db, tx, Some(id)).await?;
        capacity = lock(db, tx, id).await?;
        if capacity.is_none() {
            insert(db, tx, id, &id.to_string(), "", MAX_MEMBERS, None).await?;
        }
    }
    sqlx::query(db.sql(Statement::RoomsExpire))
        .bind(i32::from(id))
        .execute(&mut **tx)
        .await?;
    Ok(capacity.map_or((MAX_MEMBERS, true), |(v, a)| (v as usize, a)))
}
pub async fn delete(db: &Store, id: u16) -> Result<()> {
    let mut session = db.session();
    let mut tx = session.begin().await?;
    lock(db, &mut tx, id).await?.ok_or(Error::NotFound)?;
    if !members(db, &mut tx, id).await?.is_empty() {
        return Err(Error::Conflict);
    }
    sqlx::query(db.sql(Statement::RoomsDelete))
        .bind(i32::from(id))
        .execute(&mut *tx)
        .await?;
    notify(db, &mut tx, id, "deleted").await?;
    tx.commit().await?;
    Ok(())
}
pub async fn leave(
    db: &Store,
    tx: &mut Tx<'_>,
    room: u16,
    id: i64,
    actor: Option<i64>,
) -> Result<bool> {
    Ok(sqlx::query(db.sql(Statement::RoomsLeave))
        .bind(i32::from(room))
        .bind(id)
        .bind(actor)
        .fetch_optional(&mut **tx)
        .await?
        .is_some())
}
pub async fn remove(db: &Store, room: u16, id: i64, actor: Option<i64>) -> Result<()> {
    let mut session = db.session();
    let mut tx = session.begin().await?;
    lock(db, &mut tx, room).await?.ok_or(Error::NotFound)?;
    if !leave(db, &mut tx, room, id, actor).await? {
        return Err(Error::NotFound);
    }
    sqlx::query(db.sql(Statement::RoomsPrune))
        .bind(i32::from(room))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
pub async fn mute(
    db: &Store,
    room: u16,
    user: Option<String>,
    id: Option<i64>,
    muted: bool,
    actor: Option<i64>,
) -> Result<Value> {
    let p = sqlx::query(db.sql(Statement::RoomsMute))
        .bind(i32::from(room))
        .bind(user)
        .bind(id)
        .bind(muted)
        .bind(actor)
        .fetch_one(&db.pool)
        .await?;
    Ok(describe(&p))
}
pub async fn cleanup(db: &Store) -> Result<()> {
    sqlx::query(db.sql(Statement::RecordingExpire))
        .execute(&db.pool)
        .await?;
    sqlx::query(db.sql(Statement::AuthExpire))
        .execute(&db.pool)
        .await?;
    sqlx::query(db.sql(Statement::RoomsExpire))
        .bind(None::<i32>)
        .execute(&db.pool)
        .await?;
    let mut session = db.session();
    let mut tx = session.begin().await?;
    let unused: Vec<i32> = sqlx::query_scalar(db.sql(Statement::RoomsUnused))
        .fetch_all(&mut *tx)
        .await?;
    for id in unused {
        sqlx::query(db.sql(Statement::RoomsPrune))
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub(super) async fn resume(
    db: &Store,
    tx: &mut Tx<'_>,
    room: u16,
    hash: &str,
    owner: Option<i64>,
) -> Result<(String, String, bool)> {
    Ok(sqlx::query_as(db.sql(Statement::RoomsResume))
        .bind(i32::from(room))
        .bind(hash)
        .bind(owner)
        .fetch_one(&mut **tx)
        .await?)
}
pub(super) async fn claim(db: &Store, tx: &mut Tx<'_>, room: u16, id: i64) -> Result<bool> {
    Ok(sqlx::query_scalar(db.sql(Statement::RoomsClaim))
        .bind(i32::from(room))
        .bind(id)
        .fetch_one(&mut **tx)
        .await?)
}

pub(super) async fn resume_sip(
    db: &Store,
    tx: &mut Tx<'_>,
    room: u16,
    member: i64,
    call_id: &str,
    checkpoint: &Value,
) -> Result<(String, String, bool)> {
    Ok(sqlx::query_as(db.sql(Statement::RoomsResumeSip))
        .bind(i32::from(room))
        .bind(member)
        .bind(call_id)
        .bind(checkpoint)
        .fetch_one(&mut **tx)
        .await?)
}
