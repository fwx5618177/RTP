//! HTTP boundary for accounts and expiring key-value data.
use crate::{
    account::{Profile, User},
    store::{Error, Store},
};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::{
    Extension, Json,
    extract::{Path, Query},
    http::StatusCode as Code,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub type Response = Result<Json<Value>, Code>;

impl From<Error> for Code {
    fn from(value: Error) -> Self {
        match value {
            Error::NotFound => Self::NOT_FOUND,
            Error::Conflict => Self::CONFLICT,
            Error::Internal => Self::INTERNAL_SERVER_ERROR,
        }
    }
}

#[derive(Deserialize)]
pub struct UserInput {
    #[serde(flatten)]
    profile: Profile,
    password: Option<String>,
}

async fn hash(password: String) -> Result<String, Code> {
    if !(8..=256).contains(&password.len()) {
        return Err(Code::BAD_REQUEST);
    }
    tokio::task::spawn_blocking(move || {
        let salt = SaltString::encode_b64(&rand::random::<[u8; 16]>()).unwrap();
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)
    })
    .await
    .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
}

pub async fn create(
    Extension(db): Extension<Store>,
    Json(input): Json<UserInput>,
) -> Result<(Code, Json<User>), Code> {
    let profile = input.profile;
    if !profile.is_valid() || profile.username.is_none() || profile.email.is_none() {
        return Err(Code::BAD_REQUEST);
    }
    let hash = hash(input.password.ok_or(Code::BAD_REQUEST)?).await?;
    let user = db.create_user(profile, hash).await?;
    Ok((Code::CREATED, Json(user)))
}

#[derive(Deserialize)]
pub struct Page {
    page: Option<u32>,
    limit: Option<u32>,
}
pub async fn list(Extension(db): Extension<Store>, Query(query): Query<Page>) -> Response {
    let paginate = query.page.is_some() || query.limit.is_some();
    let page = query.page.unwrap_or(1);
    let limit = query.limit.unwrap_or(10);
    if page == 0 || !(1..=100).contains(&limit) {
        return Err(Code::BAD_REQUEST);
    }
    let offset = i64::from(page - 1) * i64::from(limit);
    let (users, total) = db.users(paginate.then_some(limit), offset).await?;
    Ok(Json(match total {
        Some(total) => json!({"users":users,"page":page,"limit":limit,"total":total}),
        None => json!(users),
    }))
}

pub async fn get(Extension(db): Extension<Store>, Path(id): Path<i64>) -> Result<Json<User>, Code> {
    Ok(Json(db.user(id).await?))
}

pub async fn update(
    Extension(db): Extension<Store>,
    Path(id): Path<i64>,
    Json(input): Json<UserInput>,
) -> Result<Json<User>, Code> {
    if !input.profile.is_valid() {
        return Err(Code::BAD_REQUEST);
    }
    let pwd = match input.password {
        Some(p) => Some(hash(p).await?),
        None => None,
    };
    Ok(Json(db.update_user(id, input.profile, pwd).await?))
}

pub async fn delete(Extension(db): Extension<Store>, Path(id): Path<i64>) -> Result<Code, Code> {
    db.delete_user(id).await?;
    Ok(Code::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Login {
    username: Option<String>,
    password: Option<String>,
}

pub async fn login(Extension(db): Extension<Store>, Json(input): Json<Login>) -> Response {
    let name = input.username.ok_or(Code::UNAUTHORIZED)?;
    let pwd = input.password.ok_or(Code::UNAUTHORIZED)?;
    if name.len() > 64 || name.contains('\0') || !(8..=256).contains(&pwd.len()) {
        return Err(Code::UNAUTHORIZED);
    }
    let (id, encoded) = db.credentials(&name).await?.ok_or(Code::UNAUTHORIZED)?;
    let verified = tokio::task::spawn_blocking(move || {
        let parsed = PasswordHash::new(&encoded).map_err(|_| Code::UNAUTHORIZED)?;
        Argon2::default()
            .verify_password(pwd.as_bytes(), &parsed)
            .map_err(|_| Code::UNAUTHORIZED)?;
        Ok::<_, Code>(encoded)
    })
    .await
    .map_err(|_| Code::INTERNAL_SERVER_ERROR)??;
    // Serialize the final credential check and session issuance with revocation.
    let token = format!("{:032x}", rand::random::<u128>());
    if !db.record_login(id, &name, &verified, &token).await? {
        return Err(Code::UNAUTHORIZED);
    }
    Ok(Json(json!({"token":token,"userId":id})))
}

#[derive(Deserialize)]
pub struct Item {
    key: String,
    value: Value,
    ttl: Option<u32>,
}
pub async fn set(Extension(db): Extension<Store>, Json(item): Json<Item>) -> Response {
    if item.key.is_empty() || item.key.len() > 256 || item.key.contains(['/', '\0']) {
        return Err(Code::BAD_REQUEST);
    }
    db.set_value(&item.key, item.value, item.ttl).await?;
    Ok(Json(json!({"success":true})))
}

pub async fn read(Extension(db): Extension<Store>, Path(key): Path<String>) -> Response {
    let value = db.value(&key).await?.ok_or(Code::NOT_FOUND)?;
    Ok(Json(json!({"value":value})))
}

pub async fn exists(Extension(db): Extension<Store>, Path(key): Path<String>) -> Response {
    let exists = db.has_value(&key).await?;
    Ok(Json(json!({"exists":exists})))
}

pub async fn remove(
    Extension(db): Extension<Store>,
    Path(key): Path<String>,
) -> Result<Code, Code> {
    db.remove_value(&key).await?;
    Ok(Code::NO_CONTENT)
}
