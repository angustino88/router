//! Nginx routing status and "Force reload nginx".

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use super::auth::{authorize, authorize_with_body};
use crate::{http::drf::detail, jobs, state::AppState};

/// Map entries (git + generated), problems, and the last result reported by the nginx watcher.
pub(super) async fn status(State(s): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    tri!(authorize(&s, &headers, None).await);
    Json(s.maps.view()).into_response()
}

/// Regenerates the map from the database and asks the nginx watcher to test + reload now,
/// even if the file did not change. The result appears in `GET /admin/api/nginx` a few seconds later.
pub(super) async fn force_reload(State(s): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    tri!(authorize_with_body(&s, &headers, &body).await);
    let map = match jobs::render_nginx_map_recorded(&s.pool, &s.maps, "force").await {
        Ok(v) => v,
        Err(e) => return detail(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not generate the map file: {e}")),
    };
    if let Err(e) = s.maps.request_reload() {
        return detail(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not request the reload: {e}"));
    }
    tracing::info!("nginx reload requested from admin");
    (StatusCode::ACCEPTED, Json(json!({"reload_requested": true, "nginx_map": map}))).into_response()
}
