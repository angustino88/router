//! Request parsing and error bodies with the same shapes as Django REST Framework, so clients of the
//! old Django service see identical responses: `{"detail": "..."}` or `{"<field>": ["..."]}`.

// Handlers return `Result<_, Response>` so an error is already the HTTP reply (common axum style).
// `Response` is large, but these run once per request, so boxing it would add noise for no gain.
#![allow(clippy::result_large_err)]

use axum::{
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Map, Value};

pub fn detail(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": msg.into() }))).into_response()
}

pub fn field_error(field: &str, msg: impl Into<String>) -> Response {
    let mut m = Map::new();
    m.insert(field.to_string(), json!([msg.into()]));
    (StatusCode::BAD_REQUEST, Json(Value::Object(m))).into_response()
}

pub fn server_error(e: sqlx::Error) -> Response {
    tracing::error!("database error: {e}");
    detail(StatusCode::INTERNAL_SERVER_ERROR, "A server error occurred.")
}

/// Python type name, for DRF's "Expected a dictionary, but got X." message.
fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `request.data` as DRF builds it with its default parsers (JSON, form).
pub fn request_data(headers: &HeaderMap, body: &[u8]) -> Result<Map<String, Value>, Response> {
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    // DRF: no body or no Content-Type -> empty data.
    if body.is_empty() || content_type.is_empty() {
        return Ok(Map::new());
    }
    let media_type = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let value = match media_type.as_str() {
        "application/json" => match serde_json::from_slice::<Value>(body) {
            Ok(v) => v,
            Err(e) => return Err(detail(StatusCode::BAD_REQUEST, format!("JSON parse error - {e}"))),
        },
        "application/x-www-form-urlencoded" => {
            let Ok(text) = std::str::from_utf8(body) else {
                return Err(detail(StatusCode::BAD_REQUEST, "Form parse error - body is not valid UTF-8"));
            };
            // `Url::query_pairs` is the WHATWG form decoder (`+` -> space, percent-decoding).
            let mut url = reqwest::Url::parse("http://form.invalid/").expect("static url");
            url.set_query(Some(text));
            // QueryDict.get returns the last value for a repeated key.
            let mut m = Map::new();
            for (k, v) in url.query_pairs() {
                m.insert(k.into_owned(), Value::String(v.into_owned()));
            }
            Value::Object(m)
        }
        _ => {
            return Err(detail(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("Unsupported media type \"{content_type}\" in request."),
            ))
        }
    };
    match value {
        Value::Object(m) => Ok(m),
        Value::Null => Err(field_error("non_field_errors", "No data provided")),
        other => Err(field_error(
            "non_field_errors",
            format!("Invalid data. Expected a dictionary, but got {}.", py_type(&other)),
        )),
    }
}

/// DRF `CharField(required=True, allow_blank=False)` with the default `trim_whitespace=True`.
pub fn char_field(data: &Map<String, Value>, name: &str) -> Result<String, Response> {
    let raw = match data.get(name) {
        None => return Err(field_error(name, "This field is required.")),
        Some(Value::Null) => return Err(field_error(name, "This field may not be null.")),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(_) => return Err(field_error(name, "Not a valid string.")),
    };
    let value = raw.trim().to_string();
    if value.is_empty() {
        return Err(field_error(name, "This field may not be blank."));
    }
    if value.contains('\0') {
        return Err(field_error(name, "Null characters are not allowed."));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::HeaderValue;

    fn json_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        h
    }

    async fn body_json(r: Response) -> (StatusCode, Value) {
        let status = r.status();
        let bytes = to_bytes(r.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn missing_field_is_drf_shaped() {
        let data = request_data(&json_headers(), b"{}").ok().unwrap();
        let (status, body) = body_json(char_field(&data, "id_token").unwrap_err()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({"id_token": ["This field is required."]}));
    }

    #[tokio::test]
    async fn blank_and_wrong_types() {
        let data = request_data(&json_headers(), br#"{"a": "   ", "b": true, "c": null, "d": 12}"#).ok().unwrap();
        assert_eq!(
            body_json(char_field(&data, "a").unwrap_err()).await.1,
            json!({"a": ["This field may not be blank."]})
        );
        assert_eq!(body_json(char_field(&data, "b").unwrap_err()).await.1, json!({"b": ["Not a valid string."]}));
        assert_eq!(
            body_json(char_field(&data, "c").unwrap_err()).await.1,
            json!({"c": ["This field may not be null."]})
        );
        assert_eq!(char_field(&data, "d").ok().unwrap(), "12");
    }

    #[tokio::test]
    async fn trims_value() {
        let data = request_data(&json_headers(), br#"{"agent_id": "  AGENT-001  "}"#).ok().unwrap();
        assert_eq!(char_field(&data, "agent_id").ok().unwrap(), "AGENT-001");
    }

    #[tokio::test]
    async fn parse_errors() {
        let (status, body) = body_json(request_data(&json_headers(), b"{bad").unwrap_err()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["detail"].as_str().unwrap().starts_with("JSON parse error - "));

        let (status, body) = body_json(request_data(&json_headers(), b"[1]").unwrap_err()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({"non_field_errors": ["Invalid data. Expected a dictionary, but got list."]}));

        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let (status, body) = body_json(request_data(&h, b"x").unwrap_err()).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(body, json!({"detail": "Unsupported media type \"text/plain\" in request."}));
    }

    #[test]
    fn form_and_empty_bodies() {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-www-form-urlencoded"));
        let data = request_data(&h, b"agent_id=A1&agent_id=A2").ok().unwrap();
        assert_eq!(char_field(&data, "agent_id").ok().unwrap(), "A2");
        assert!(request_data(&json_headers(), b"").ok().unwrap().is_empty());
        assert!(request_data(&HeaderMap::new(), b"{\"x\":1}").ok().unwrap().is_empty());
    }
}
