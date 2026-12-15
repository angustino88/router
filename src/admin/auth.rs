//! Admin authentication: the single account from `.env` (`ADMIN_USERNAME` / `ADMIN_PASSWORD`),
//! sent as HTTP Basic auth or as `"username"` / `"password"` fields in the request body.

use std::{sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::Engine;
use serde_json::{json, Map, Value};
use subtle::ConstantTimeEq;

use crate::{
    http::drf::{detail, request_data},
    state::AppState,
};

// ------------------------------------------------------------------ auth
pub struct AdminAccount {
    pub username: String,
    pub password: String,
}

fn basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD.decode(encoded.trim()).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (u, p) = text.split_once(':')?;
    Some((u.to_string(), p.to_string()))
}

fn body_credentials(data: Option<&Map<String, Value>>) -> Option<(String, String)> {
    let d = data?;
    let u = d.get("username")?.as_str()?;
    let p = d.get("password")?.as_str()?;
    Some((u.to_string(), p.to_string()))
}

/// Checks the admin account. Basic auth wins over body fields when both are sent.
pub(super) async fn authorize(
    s: &AppState,
    headers: &HeaderMap,
    data: Option<&Map<String, Value>>,
) -> Result<(), Response> {
    let Some(account) = &s.admin else {
        return Err(detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Admin is disabled. Set ADMIN_USERNAME and ADMIN_PASSWORD in .env and restart.",
        ));
    };
    let Some((user, pass)) = basic_credentials(headers).or_else(|| body_credentials(data)) else {
        return Err(detail(StatusCode::UNAUTHORIZED, "Authentication credentials were not provided."));
    };
    let ok_user = user.as_bytes().ct_eq(account.username.as_bytes());
    let ok_pass = pass.as_bytes().ct_eq(account.password.as_bytes());
    if bool::from(ok_user & ok_pass) {
        return Ok(());
    }
    tracing::warn!(user = %user, "admin login failed");
    // Slows down password guessing a little.
    tokio::time::sleep(Duration::from_millis(500)).await;
    Err(detail(StatusCode::UNAUTHORIZED, "Invalid username or password."))
}

/// Parses the body (JSON or form) and checks credentials from header or body.
pub(super) async fn authorize_with_body(
    s: &AppState,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Map<String, Value>, Response> {
    let data = request_data(headers, body)?;
    authorize(s, headers, Some(&data)).await?;
    Ok(data)
}

// ------------------------------------------------------------------ handlers
pub(super) async fn login(State(s): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    tri!(authorize_with_body(&s, &headers, &body).await);
    let username = s.admin.as_ref().map(|a| a.username.clone()).unwrap_or_default();
    Json(json!({"ok": true, "username": username})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn basic_auth_parsing() {
        let mut h = HeaderMap::new();
        // admin:p:ss  (password may contain ':')
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic YWRtaW46cDpzcw=="));
        assert_eq!(basic_credentials(&h), Some(("admin".to_string(), "p:ss".to_string())));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer abc"));
        assert_eq!(basic_credentials(&h), None);
    }

    #[test]
    fn body_credential_fields() {
        let d = json!({"username": "admin", "password": "x", "name": "B"});
        assert_eq!(body_credentials(d.as_object()), Some(("admin".to_string(), "x".to_string())));
        assert_eq!(body_credentials(json!({"username": "a"}).as_object()), None);
    }
}
