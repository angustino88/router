//! Schedules (Celery beat replacement) and run history.

use std::{collections::HashMap, sync::Arc};

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use super::{
    auth::{authorize, authorize_with_body},
    db_error,
    fields::{not_found, opt_bool, opt_int},
};
use crate::{db::jobs as jobdb, http::drf::detail, jobs::Job, state::AppState};

async fn schedule_json(s: &AppState, sch: jobdb::Schedule) -> Result<Value, sqlx::Error> {
    let job = Job::from_name(&sch.name);
    let last_run = jobdb::last_run(&s.pool, &sch.name).await?;
    let mut v = serde_json::to_value(&sch).unwrap_or(Value::Null);
    if let Value::Object(m) = &mut v {
        m.insert("running".into(), json!(job.map(|j| s.runner.is_running(j)).unwrap_or(false)));
        m.insert("last_run".into(), last_run.unwrap_or(Value::Null));
    }
    Ok(v)
}

pub(super) async fn list_schedules(State(s): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    tri!(authorize(&s, &headers, None).await);
    let mut out = Vec::new();
    for sch in db!(jobdb::list_schedules(&s.pool).await) {
        out.push(db!(schedule_json(&s, sch).await));
    }
    Json(json!({"scheduler_enabled": s.scheduler_enabled, "schedules": out})).into_response()
}

pub(super) async fn update_schedule(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let data = tri!(authorize_with_body(&s, &headers, &body).await);
    let enabled = tri!(opt_bool(&data, "enabled"));
    // At least 5 s between runs; at most one year.
    let interval = tri!(opt_int(&data, "interval_secs", 5, 31_536_000));
    if !db!(jobdb::update_schedule(&s.pool, &name, enabled, interval).await) {
        return not_found("Schedule");
    }
    tracing::info!(name = %name, ?enabled, ?interval, "schedule updated");
    let sch = db!(jobdb::list_schedules(&s.pool).await).into_iter().find(|x| x.name == name);
    match sch {
        Some(sch) => Json(db!(schedule_json(&s, sch).await)).into_response(),
        None => not_found("Schedule"),
    }
}

pub(super) async fn run_schedule(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    tri!(authorize_with_body(&s, &headers, &body).await);
    let Some(job) = Job::from_name(&name) else { return not_found("Schedule") };
    match s.runner.start(job, "manual").await {
        Ok(Some(run_id)) => (StatusCode::ACCEPTED, Json(json!({"run_id": run_id, "task": name}))).into_response(),
        Ok(None) => detail(StatusCode::CONFLICT, "Task is already running."),
        Err(e) => db_error(e),
    }
}

pub(super) async fn list_runs(
    State(s): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    tri!(authorize(&s, &headers, None).await);
    let task = q.get("task").map(|v| v.trim()).filter(|v| !v.is_empty());
    let limit = q.get("limit").and_then(|v| v.parse::<i64>().ok()).unwrap_or(50).clamp(1, 500);
    Json(json!({"runs": db!(jobdb::list_runs(&s.pool, task, limit).await)})).into_response()
}
