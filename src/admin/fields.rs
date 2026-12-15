//! Field parsing for admin request bodies (JSON or form), with DRF-style error bodies.

// Handlers return `Result<_, Response>` so an error is already the HTTP reply (common axum style).
// `Response` is large, but these run once per request, so boxing it would add noise for no gain.
#![allow(clippy::result_large_err)]

use axum::{http::StatusCode, response::Response};
use serde_json::{Map, Value};

use crate::{
    http::drf::{detail, field_error},
    nginx,
};

// ------------------------------------------------------------------ field parsing
pub(super) fn opt_bool(data: &Map<String, Value>, name: &str) -> Result<Option<bool>, Response> {
    match data.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "on" | "yes" => Ok(Some(true)),
            "false" | "0" | "off" | "no" | "" => Ok(Some(false)),
            _ => Err(field_error(name, "Must be a valid boolean.")),
        },
        Some(Value::Number(n)) if n.as_i64() == Some(0) || n.as_i64() == Some(1) => Ok(Some(n.as_i64() == Some(1))),
        Some(_) => Err(field_error(name, "Must be a valid boolean.")),
    }
}

pub(super) fn opt_int(data: &Map<String, Value>, name: &str, min: i64, max: i64) -> Result<Option<i32>, Response> {
    let v = match data.get(name) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64(),
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    match v {
        Some(i) if i < min => Err(field_error(name, format!("Ensure this value is greater than or equal to {min}."))),
        Some(i) if i > max => Err(field_error(name, format!("Ensure this value is less than or equal to {max}."))),
        Some(i) => Ok(Some(i as i32)),
        None => Err(field_error(name, "A valid integer is required.")),
    }
}

/// `name`: required on create, optional on update; non-blank, at most 255 characters.
pub(super) fn name_field(data: &Map<String, Value>, required: bool) -> Result<Option<String>, Response> {
    match data.get("name") {
        None if required => Err(field_error("name", "This field is required.")),
        None => Ok(None),
        Some(Value::String(s)) => {
            let s = s.trim();
            if s.is_empty() {
                Err(field_error("name", "This field may not be blank."))
            } else if s.chars().count() > 255 {
                Err(field_error("name", "Ensure this field has no more than 255 characters."))
            } else {
                Ok(Some(s.to_string()))
            }
        }
        Some(Value::Null) => Err(field_error("name", "This field may not be null.")),
        Some(_) => Err(field_error("name", "Not a valid string.")),
    }
}

pub(super) fn parse_id(raw: &str) -> Option<i64> {
    raw.parse::<i64>().ok().filter(|v| *v > 0)
}

pub(super) fn not_found(what: &str) -> Response {
    detail(StatusCode::NOT_FOUND, format!("{what} not found."))
}

/// `upstream_url`: optional; `""` clears it; otherwise normalised to `scheme://host[:port]`.
pub(super) fn url_field(data: &Map<String, Value>) -> Result<Option<String>, Response> {
    match data.get("upstream_url") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(Some(String::new())),
        Some(Value::String(s)) => nginx::normalize_url(s).map(Some).map_err(|e| field_error("upstream_url", e)),
        Some(_) => Err(field_error("upstream_url", "Not a valid string.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn field_parsers() {
        let d = json!({"a": true, "b": "false", "c": 3, "d": "12", "e": 1.5, "n": "  Backend A "});
        let m = d.as_object().unwrap();
        assert_eq!(opt_bool(m, "a").ok().unwrap(), Some(true));
        assert_eq!(opt_bool(m, "b").ok().unwrap(), Some(false));
        assert_eq!(opt_bool(m, "missing").ok().unwrap(), None);
        assert_eq!(opt_int(m, "c", 0, 10).ok().unwrap(), Some(3));
        assert_eq!(opt_int(m, "d", 0, 100).ok().unwrap(), Some(12));
        assert!(opt_int(m, "d", 0, 10).is_err());
        assert!(opt_int(m, "e", 0, 10).is_err());
        assert_eq!(name_field(m, false).ok().unwrap(), None);
        let d = json!({"name": "  Backend A "});
        assert_eq!(name_field(d.as_object().unwrap(), true).ok().unwrap(), Some("Backend A".to_string()));
        assert!(name_field(json!({}).as_object().unwrap(), true).is_err());
    }

    #[test]
    fn url_field_rules() {
        let get = |v: Value| url_field(json!({ "upstream_url": v }).as_object().unwrap()).ok();
        assert_eq!(get(json!("https://h.example:8443/")), Some(Some("https://h.example:8443".to_string())));
        assert_eq!(get(json!("")), Some(Some(String::new())));
        assert_eq!(get(Value::Null), Some(None));
        assert_eq!(get(json!("h.example:8443")), None);
    }
}
