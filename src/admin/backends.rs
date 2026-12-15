//! Backend CRUD (replaces the Django admin page for Backend) and read-only mapping views.
//!
//! Every change regenerates the nginx map right away, so a new or edited `upstream_url` is routed by
//! nginx within a few seconds (the nginx watcher reloads on file change).
//!
//! Creating a backend also creates its sync token file and returns the token's SHA-256, which the page shows
//! for a short time (see [`crate::sync_tokens`]).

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
    fields::{name_field, not_found, opt_bool, opt_int, parse_id, url_field},
};
use crate::{
    db::{backends as backend_db, mappings, Kind},
    http::drf::{detail, field_error},
    jobs,
    state::AppState,
    sync_tokens::CreateError,
};

/// Regenerates the nginx map after a change. A failure does not undo the database change; it is
/// returned to the caller (`nginx_map` field) and shown on the admin page.
async fn refresh_nginx_map(s: &AppState) -> Value {
    match jobs::render_nginx_map_recorded(&s.pool, &s.maps, "admin").await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("nginx map regeneration failed: {e}");
            json!({"error": e})
        }
    }
}

fn with_map(body: Value, map: Value) -> Value {
    with_field(body, "nginx_map", map)
}

fn with_field(mut body: Value, key: &str, value: Value) -> Value {
    if let Value::Object(m) = &mut body {
        m.insert(key.into(), value);
    }
    body
}

pub(super) async fn list(State(s): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    tri!(authorize(&s, &headers, None).await);
    let backends = db!(backend_db::list_views(&s.pool).await);
    let missing: Vec<&str> =
        backends.iter().map(|b| b.prefix_key.as_str()).filter(|k| !s.sync_tokens.has_token(k)).collect();
    let sync_tokens = json!({
        "enabled": s.sync_tokens.enabled(),
        "missing": missing,
        "shown": s.sync_tokens.shown(),
    });
    Json(json!({"backends": backends, "sync_tokens": sync_tokens})).into_response()
}

pub(super) async fn get_one(State(s): State<Arc<AppState>>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    tri!(authorize(&s, &headers, None).await);
    let Some(id) = parse_id(&id) else { return not_found("Backend") };
    match db!(backend_db::get_view(&s.pool, id).await) {
        Some(b) => Json(b).into_response(),
        None => not_found("Backend"),
    }
}

pub(super) async fn create(State(s): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let data = tri!(authorize_with_body(&s, &headers, &body).await);
    let name = tri!(name_field(&data, true)).unwrap_or_default();
    let upstream_url = tri!(url_field(&data)).unwrap_or_default();
    let is_active = tri!(opt_bool(&data, "is_active")).unwrap_or(true);
    let version = tri!(opt_int(&data, "computer_sync_version", i32::MIN as i64, i32::MAX as i64)).unwrap_or(0);

    // prefix_key is generated, as in the Django admin (10 characters a-z0-9). Retry on the rare clash
    // (with the database or with a key already declared in the static backends.map).
    for _ in 0..5 {
        let key = backend_db::random_prefix_key(10);
        if s.maps.git_has_key(&key) {
            continue;
        }
        match backend_db::create(&s.pool, &key, &name, is_active, version, &upstream_url).await {
            Ok(id) => {
                tracing::info!(id, prefix_key = %key, name = %name, "backend created");
                let view = db!(backend_db::get_view(&s.pool, id).await);
                let map = refresh_nginx_map(&s).await;
                let mut body = with_map(serde_json::to_value(view).unwrap_or(Value::Null), map);
                // The backend stays created when the token file cannot be written: the page shows the error
                // and offers "Create token" on that row.
                match s.sync_tokens.create(&key, &name) {
                    Ok(t) => {
                        tracing::info!(prefix_key = %key, "sync token created");
                        body = with_field(body, "sync_token", json!(t));
                    }
                    Err(e) => {
                        tracing::warn!(prefix_key = %key, "sync token not created: {e}");
                        body = with_field(body, "sync_token_error", json!(e.to_string()));
                    }
                }
                return (StatusCode::CREATED, Json(body)).into_response();
            }
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => continue,
            Err(e) => return db_error(e),
        }
    }
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Could not generate a unique prefix_key.")
}

pub(super) async fn update(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let data = tri!(authorize_with_body(&s, &headers, &body).await);
    let Some(id) = parse_id(&id) else { return not_found("Backend") };
    let name = tri!(name_field(&data, false));
    let upstream_url = tri!(url_field(&data));
    let is_active = tri!(opt_bool(&data, "is_active"));
    let version = tri!(opt_int(&data, "computer_sync_version", i32::MIN as i64, i32::MAX as i64));

    if let Some(url) = upstream_url.as_deref().filter(|u| !u.is_empty()) {
        if let Some(key) = db!(backend_db::backend_prefix_key(&s.pool, id).await) {
            if s.maps.git_has_key(&key) {
                return field_error(
                    "upstream_url",
                    format!("{key} is listed in the static backends.map. Remove that line from the file first, then set the URL here. ({url})"),
                );
            }
        }
    }

    let changed =
        db!(backend_db::update(&s.pool, id, name.as_deref(), is_active, version, upstream_url.as_deref()).await);
    if !changed {
        return not_found("Backend");
    }
    tracing::info!(id, "backend updated");
    let view = db!(backend_db::get_view(&s.pool, id).await);
    let map = refresh_nginx_map(&s).await;
    Json(with_map(serde_json::to_value(view).unwrap_or(Value::Null), map)).into_response()
}

pub(super) async fn delete(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    tri!(authorize_with_body(&s, &headers, &body).await);
    let Some(id) = parse_id(&id) else { return not_found("Backend") };
    let prefix_key = db!(backend_db::backend_prefix_key(&s.pool, id).await);
    let counts = db!(backend_db::delete(&s.pool, id).await);
    if counts.backend == 0 {
        return not_found("Backend");
    }
    // The token file is kept on disk; only the hash shown on the page is dropped.
    if let Some(key) = prefix_key {
        s.sync_tokens.forget(&key);
    }
    tracing::info!(id, users = counts.users, agents = counts.agents, "backend deleted");
    let map = refresh_nginx_map(&s).await;
    Json(json!({"deleted": counts, "nginx_map": map})).into_response()
}

/// `POST /admin/api/backends/{id}/sync-token`: creates the sync token of a backend that has none (for example
/// when the file could not be written at creation). Replacing an existing token stays a CLI task.
pub(super) async fn create_sync_token(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    tri!(authorize_with_body(&s, &headers, &body).await);
    let Some(id) = parse_id(&id) else { return not_found("Backend") };
    let Some(backend) = db!(backend_db::get_view(&s.pool, id).await) else { return not_found("Backend") };
    match s.sync_tokens.create(&backend.prefix_key, &backend.name) {
        Ok(t) => {
            tracing::info!(prefix_key = %backend.prefix_key, "sync token created");
            (StatusCode::CREATED, Json(t)).into_response()
        }
        Err(e) => {
            let status = match e {
                CreateError::NotConfigured => StatusCode::SERVICE_UNAVAILABLE,
                CreateError::Exists => StatusCode::CONFLICT,
                CreateError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            tracing::warn!(prefix_key = %backend.prefix_key, "sync token not created: {e}");
            detail(status, e.to_string())
        }
    }
}

async fn list_mappings(s: &AppState, kind: Kind, id: &str, q: &HashMap<String, String>) -> Response {
    let Some(id) = parse_id(id) else { return not_found("Backend") };
    if db!(backend_db::get_view(&s.pool, id).await).is_none() {
        return not_found("Backend");
    }
    let search = q.get("search").map(|v| v.trim()).filter(|v| !v.is_empty());
    let active = match q.get("active").map(|v| v.trim().to_ascii_lowercase()) {
        None => None,
        Some(v) if v.is_empty() || v == "all" => None,
        Some(v) => Some(matches!(v.as_str(), "true" | "1" | "yes" | "on")),
    };
    let limit = q.get("limit").and_then(|v| v.parse::<i64>().ok()).unwrap_or(500).clamp(1, 5000);
    let (total, items) = db!(mappings::list_mappings(&s.pool, kind, id, search, active, limit).await);
    Json(json!({"total": total, "count": items.len(), "items": items})).into_response()
}

pub(super) async fn list_users(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    tri!(authorize(&s, &headers, None).await);
    list_mappings(&s, Kind::Users, &id, &q).await
}

pub(super) async fn list_agents(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    tri!(authorize(&s, &headers, None).await);
    list_mappings(&s, Kind::Agents, &id, &q).await
}
