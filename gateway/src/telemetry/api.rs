use super::{MONITOR, Ordering};
use crate::store::Statement;
use crate::{
    api::Response,
    rooms::Rooms,
    store::{Error, Store},
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub fn routes() -> Router<Rooms> {
    Router::new()
        .route("/api/monitoring/metrics", get(super::metrics::scrape))
        .route("/api/monitoring/report", get(report))
        .route("/api/monitoring/calls", get(calls))
        .route("/api/monitoring/calls/{id}", get(history))
        .route("/api/monitoring/alerts", get(alerts))
        .route("/api/monitoring/alerts/{id}/ack", axum::routing::post(ack))
        .route("/api/monitoring/logs", get(logs))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Filter {
    limit: Option<u32>,
    offset: Option<u32>,
    active: Option<bool>,
    call_id: Option<String>,
}

impl Filter {
    fn limit(&self) -> i64 {
        self.limit.unwrap_or(100).clamp(1, 500).into()
    }
    fn offset(&self) -> i64 {
        self.offset.unwrap_or_default().into()
    }
}

async fn report(Extension(db): Extension<Store>) -> Response {
    let mut report: Value = sqlx::query_scalar(db.sql(Statement::TelemetryReport))
        .fetch_one(&db.pool)
        .await
        .map_err(Error::from)?;
    if let Some(m) = MONITOR.get() {
        report["thresholds"] = json!(m.thresholds);
        report["intervalSecs"] = json!(m.interval.as_secs());
        report["retentionDays"] = json!(m.retention);
        report["localDroppedEvents"] = json!(m.dropped.load(Ordering::Relaxed));
    }
    Ok(Json(report))
}

async fn calls(Extension(db): Extension<Store>, Query(q): Query<Filter>) -> Response {
    let rows = sqlx::query_scalar(db.sql(Statement::TelemetryCalls))
        .bind(q.active)
        .bind(&q.call_id)
        .bind(q.limit())
        .bind(q.offset())
        .fetch_all(&db.pool)
        .await
        .map_err(Error::from)?;
    Ok(Json(Value::Array(rows)))
}

async fn history(
    Extension(db): Extension<Store>,
    Path(id): Path<String>,
    Query(q): Query<Filter>,
) -> Response {
    let row = sqlx::query_scalar(db.sql(Statement::TelemetryHistory))
        .bind(id)
        .bind(q.limit())
        .bind(q.offset())
        .fetch_one(&db.pool)
        .await
        .map_err(Error::from)?;
    Ok(Json(row))
}

async fn alerts(Extension(db): Extension<Store>, Query(q): Query<Filter>) -> Response {
    let rows = sqlx::query_scalar(db.sql(Statement::TelemetryAlerts))
        .bind(&q.call_id)
        .bind(q.limit())
        .bind(q.offset())
        .fetch_all(&db.pool)
        .await
        .map_err(Error::from)?;
    Ok(Json(Value::Array(rows)))
}

async fn logs() -> Response {
    let Some(log) = MONITOR.get().and_then(|m| m.logs.clone()) else {
        return Ok(Json(json!([])));
    };
    let files = tokio::task::spawn_blocking(move || log.list())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(files))
}

async fn ack(
    Extension(db): Extension<Store>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    let change = sqlx::query(db.sql(Statement::TelemetryAck))
        .bind(id)
        .execute(&db.pool)
        .await
        .map_err(Error::from)?;
    if change.rows_affected() == 0 {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}
