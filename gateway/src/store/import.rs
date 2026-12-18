//! Offline import from an account and room export. Never copy authentication secrets.
use super::Store;
use crate::account::{Profile, uuid};
use crate::rooms::{MAX_MEMBERS, MAX_ROOMS};
use crate::store::Statement;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    io::{self, Error, Read},
};

#[derive(Deserialize)]
struct Export {
    users: Vec<Account>,
    rooms: Vec<Room>,
}
#[derive(Deserialize)]
struct Account {
    id: i64,
    uuid: Option<String>,
    username: String,
    email: String,
    first_name: Option<String>,
    last_name: Option<String>,
    phone: Option<String>,
    is_active: Option<Value>,
    roles: Option<Vec<String>>,
    created_at: Option<String>,
    updated_at: Option<String>,
    last_login_at: Option<String>,
    deleted_at: Option<String>,
}
#[derive(Deserialize)]
struct Room {
    room_id: String,
    room_name: String,
    creator_id: String,
    max_participants: usize,
    uuid: Option<String>,
    config: Option<Value>,
    created_at: Option<String>,
    updated_at: Option<String>,
    deleted_at: Option<String>,
}

impl Store {
    pub async fn import(&self, input: impl Read) -> io::Result<Value> {
        let Export { users, mut rooms } = serde_json::from_reader(input)?;
        rooms.retain(|room| room.deleted_at.is_none());
        if rooms.len() > MAX_ROOMS {
            return Err(Error::other("too many rooms"));
        }
        let mut session = self.session();
        let mut tx = session.begin().await.map_err(Error::other)?;
        sqlx::query(self.sql(Statement::ImportLock))
            .execute(&mut *tx)
            .await
            .map_err(Error::other)?;
        let occupied: bool = sqlx::query_scalar(self.sql(Statement::ImportOccupied))
            .fetch_one(&mut *tx)
            .await
            .map_err(Error::other)?;
        if occupied {
            return Err(Error::other("import requires empty users and rooms tables"));
        }
        let mut count = 0;
        for user in users.into_iter().filter(|u| u.deleted_at.is_none()) {
            let active = match user.is_active {
                Some(Value::Bool(b)) => b,
                Some(n) if n == 0 => false,
                Some(n) if n == 1 => true,
                None => true,
                _ => return Err(Error::other("invalid is_active")),
            };
            let data = Profile {
                username: Some(user.username),
                email: Some(user.email),
                first_name: user.first_name,
                last_name: user.last_name,
                phone: user.phone,
                is_active: Some(active),
            };
            if user.id <= 0 || !data.is_valid() {
                return Err(Error::other(format!("invalid account id {}", user.id)));
            }
            let roles = user.roles.unwrap_or_else(|| vec!["ROLE_USER".into()]);
            sqlx::query(self.sql(Statement::ImportUser))
                .bind(user.id)
                .bind(user.uuid.unwrap_or_else(uuid))
                .bind(data.username)
                .bind(data.email)
                .bind(data.first_name.unwrap_or_default())
                .bind(data.last_name.unwrap_or_default())
                .bind(data.phone)
                .bind(active)
                .bind(roles)
                .bind(user.created_at)
                .bind(user.updated_at)
                .bind(user.last_login_at)
                .execute(&mut *tx)
                .await
                .map_err(Error::other)?;
            count += 1;
        }
        // Reserve numeric room IDs first so allocation is independent of export order.
        rooms.sort_by(|a, b| a.room_id.cmp(&b.room_id));
        let numeric = |s: &str| {
            s.parse::<u16>()
                .ok()
                .filter(|n| *n > 0 && n.to_string() == s)
        };
        let mut used: HashSet<_> = rooms.iter().filter_map(|r| numeric(&r.room_id)).collect();
        let mut mapping = BTreeMap::new();
        for r in rooms {
            if r.room_id.trim().is_empty()
                || mapping.contains_key(&r.room_id)
                || r.creator_id.trim().is_empty()
                || r.room_name.trim().is_empty()
                || r.room_name.len() > 128
                || !(1..=MAX_MEMBERS).contains(&r.max_participants)
            {
                return Err(Error::other("duplicate or invalid room"));
            }
            let id = numeric(&r.room_id).unwrap_or_else(|| {
                (100..=u16::MAX)
                    .find(|n| used.insert(*n))
                    .expect("room count is bounded")
            });
            sqlx::query(self.sql(Statement::ImportRoom))
                .bind(i32::from(id))
                .bind(r.room_name)
                .bind(r.creator_id)
                .bind(r.max_participants as i32)
                .bind(r.uuid.unwrap_or_else(uuid))
                .bind(r.config.unwrap_or_else(|| json!({})))
                .bind(r.created_at)
                .bind(r.updated_at)
                .execute(&mut *tx)
                .await
                .map_err(Error::other)?;
            mapping.insert(r.room_id, id.to_string());
        }
        sqlx::query(self.sql(Statement::ImportRestartIdentity))
            .execute(&mut *tx)
            .await
            .map_err(Error::other)?;
        tx.commit().await.map_err(Error::other)?;
        Ok(json!({"users":count,"roomIds":mapping}))
    }
}
