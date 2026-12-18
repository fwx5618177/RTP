use super::Rooms;
use crate::{
    api::Response,
    store::{Error, Statement},
};
use axum::{Json, extract::State, http::StatusCode as Code};
use serde::Deserialize;
use serde_json::Value;
use std::{io, time::Duration};

impl Rooms {
    pub(super) async fn reload_nodes(&self) -> io::Result<()> {
        let (drain, occupied): (Vec<String>, Vec<String>) =
            sqlx::query_as(self.db.sql(Statement::ClusterRegistry))
                .fetch_one(&self.db.pool)
                .await
                .map_err(io::Error::other)?;
        self.engine
            .reload(drain.into_iter().collect(), &occupied.into_iter().collect())
            .await
    }
    pub(super) async fn watch_nodes(self) {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Err(e) = self.reload_nodes().await {
                eprintln!("media registry update: {e}");
            }
        }
    }
}

pub async fn inspect(State(rooms): State<Rooms>) -> Response {
    let mut summary: Value = sqlx::query_scalar(rooms.db.sql(Statement::ClusterInspect))
        .fetch_one(&rooms.db.pool)
        .await
        .map_err(Error::from)?;
    summary["media"] = Value::Array(rooms.engine.inventory().await);
    summary["canDrain"] = rooms.engine.can_rebalance().into();
    Ok(Json(summary))
}

#[derive(Deserialize)]
pub struct Drain {
    address: String,
    draining: bool,
}
pub async fn set_drain(
    State(rooms): State<Rooms>,
    Json(change): Json<Drain>,
) -> Result<Code, Code> {
    let engine = &rooms.engine;
    if !engine.registered().contains(&change.address) {
        return Err(Code::NOT_FOUND);
    }
    if !engine.can_rebalance() {
        return Err(Code::CONFLICT);
    }
    let db = &rooms.db;
    let mut session = db.session();
    let mut tx = session.begin().await.map_err(Error::from)?;
    sqlx::query(db.sql(Statement::ClusterLock))
        .execute(&mut *tx)
        .await
        .map_err(Error::from)?;
    if change.draining {
        let disabled: Vec<String> = sqlx::query_scalar(db.sql(Statement::ClusterRegistry))
            .fetch_one(&mut *tx)
            .await
            .map_err(Error::from)?;
        let other = engine.inventory().await.into_iter().any(|node| {
            node["healthy"] == true
                && node["address"]
                    .as_str()
                    .is_some_and(|a| a != change.address && !disabled.iter().any(|s| s == a))
        });
        if !other {
            return Err(Code::CONFLICT);
        }
    }
    let statement = if change.draining {
        Statement::ClusterDrain
    } else {
        Statement::ClusterEnable
    };
    sqlx::query(db.sql(statement))
        .bind(change.address)
        .execute(&mut *tx)
        .await
        .map_err(Error::from)?;
    tx.commit().await.map_err(Error::from)?;
    drop(session);
    rooms
        .reload_nodes()
        .await
        .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
    Ok(Code::ACCEPTED)
}
