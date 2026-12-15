//! Admin page (`/admin/`) and admin API (`/admin/api/*`), replacing the Django admin.
//!
//! Every API call needs the account from `.env`, as HTTP Basic auth or as `username` / `password`
//! fields in the body (see [`auth`]).
//!
//! | Method | Path | |
//! |---|---|---|
//! | GET, POST | /admin/api/session                  | check credentials |
//! | GET    | /admin/api/backends                    | list backends + sync token state (`missing`, hashes still `shown`) |
//! | POST   | /admin/api/backends                    | create (`name`, `upstream_url`, `is_active`, `computer_sync_version`); also creates its sync token |
//! | GET    | /admin/api/backends/{id}               | one backend |
//! | PATCH  | /admin/api/backends/{id}               | update (same fields, all optional; `prefix_key` is read-only) |
//! | DELETE | /admin/api/backends/{id}               | delete with its user/agent mappings |
//! | POST   | /admin/api/backends/{id}/sync-token    | create the sync token of a backend that has none (201, 409 if it exists) |
//! | GET    | /admin/api/backends/{id}/users         | user mappings (`search`, `active`, `limit`) |
//! | GET    | /admin/api/backends/{id}/agents        | agent mappings (`search`, `active`, `limit`) |
//! | GET    | /admin/api/nginx                       | nginx map entries + last reload status |
//! | POST   | /admin/api/nginx/reload                | regenerate the map and force an nginx reload |
//! | GET    | /admin/api/jobs                        | periodic jobs + last run |
//! | PATCH  | /admin/api/jobs/{name}                 | `enabled`, `interval_secs` |
//! | POST   | /admin/api/jobs/{name}/run             | run now (202) |
//! | GET    | /admin/api/runs                        | run history (`task`, `limit`) |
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
        .route("/admin/api/session", get(auth::login).post(auth::login))
        .route("/admin/api/backends", get(backends::list).post(backends::create))
        .route(
            "/admin/api/backends/:id",
            get(backends::get_one).patch(backends::update).put(backends::update).delete(backends::delete),
        )
        .route("/admin/api/backends/:id/sync-token", post(backends::create_sync_token))
        .route("/admin/api/backends/:id/users", get(backends::list_users))
        .route("/admin/api/backends/:id/agents", get(backends::list_agents))
        .route("/admin/api/nginx", get(nginx::status))
        .route("/admin/api/nginx/reload", post(nginx::force_reload))
        .route("/admin/api/jobs", get(jobs::list_schedules))
        .route("/admin/api/jobs/:name", patch(jobs::update_schedule).put(jobs::update_schedule))
        .route("/admin/api/jobs/:name/run", post(jobs::run_schedule))
        .route("/admin/api/runs", get(jobs::list_runs))
}
