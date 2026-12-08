//! Admin page (`/admin/`) and admin API (`/api/admin/*`), replacing the Django admin.
//!
//! Every API call needs the account from `.env`, as HTTP Basic auth or as `username` / `password`
//! fields in the body (see [`auth`]).
//!
//! | Method | Path | |
//! |---|---|---|
//! | POST   | /api/admin/login                   | check credentials |
//! | GET    | /api/admin/backends                | list backends |
//! | POST   | /api/admin/backends                | create (`name`, `upstream_url`, `is_active`, `computer_sync_version`) |
//! | GET    | /api/admin/backends/{id}           | one backend |
//! | PATCH  | /api/admin/backends/{id}           | update (same fields, all optional; `prefix_key` is read-only) |
//! | DELETE | /api/admin/backends/{id}           | delete with its user/agent mappings |
//! | GET    | /api/admin/backends/{id}/users     | user mappings (`search`, `active`, `limit`) |
//! | GET    | /api/admin/backends/{id}/agents    | agent mappings (`search`, `active`, `limit`) |
//! | GET    | /api/admin/nginx                   | nginx map entries + last reload status |
//! | POST   | /api/admin/nginx/reload            | regenerate the map and force an nginx reload |
//! | GET    | /api/admin/schedules               | periodic jobs + last run |
//! | PATCH  | /api/admin/schedules/{name}        | `enabled`, `interval_secs` |
//! | POST   | /api/admin/schedules/{name}/run    | run now (202) |
//! | GET    | /api/admin/task-runs               | run history (`task`, `limit`) |
//! | GET    | /openapi.json                         | OpenAPI 3.1 document (admin credentials required) |

use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, patch, post},
    Json, Router,
};

use crate::{http::drf::detail, state::AppState};

/// Returns early with the `Err` response. Defined before the submodules so they can use it.
macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(r) => return r,
        }
    };
}

/// Returns early with a 500 response on a database error.
macro_rules! db {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return $crate::admin::db_error(e),
        }
    };
}

mod auth;
mod backends;
mod fields;
mod jobs;
mod nginx;

pub use auth::AdminAccount;

const PAGE_HTML: &str = include_str!("page.html");

pub(crate) fn db_error(e: sqlx::Error) -> Response {
    tracing::error!("admin database error: {e}");
    detail(StatusCode::INTERNAL_SERVER_ERROR, format!("Database error: {e}"))
}

async fn page() -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        PAGE_HTML,
    )
        .into_response()
}

/// `GET /openapi.json`: OpenAPI 3.1 document generated from the `api-contracts` definitions in
/// `crate::openapi`. Protected like the admin API, because it lists the admin endpoints.
async fn openapi_json(State(s): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    tri!(auth::authorize(&s, &headers, None).await);
    match crate::openapi::document() {
        Ok(doc) => Json(doc).into_response(),
        Err(e) => {
            tracing::error!("openapi document: {e}");
            detail(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not build the OpenAPI document: {e}"))
        }
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin", get(|| async { Redirect::permanent("/admin/") }))
        .route("/admin/", get(page))
        .route("/openapi.json", get(openapi_json))
        .route("/api/admin/login", post(auth::login))
        .route("/api/admin/backends", get(backends::list).post(backends::create))
        .route(
            "/api/admin/backends/:id",
            get(backends::get_one).patch(backends::update).put(backends::update).delete(backends::delete),
        )
        .route("/api/admin/backends/:id/users", get(backends::list_users))
        .route("/api/admin/backends/:id/agents", get(backends::list_agents))
        .route("/api/admin/nginx", get(nginx::status))
        .route("/api/admin/nginx/reload", post(nginx::force_reload))
        .route("/api/admin/schedules", get(jobs::list_schedules))
        .route("/api/admin/schedules/:name", patch(jobs::update_schedule).put(jobs::update_schedule))
        .route("/api/admin/schedules/:name/run", post(jobs::run_schedule))
        .route("/api/admin/task-runs", get(jobs::list_runs))
}