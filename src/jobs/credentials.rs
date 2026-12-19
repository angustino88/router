//! Credentials the Router sends to the backends' `/internal/*` sync API (routing-spec section 10.3, CNS-11).
//!
//! * **Static token (Method B)**: one token per backend in `ROUTING_SYNC_TOKENS_DIR/<prefix_key>` (or
//!   `/<backend_id>`), as the spec requires (AUTH-2: never share one token across backends). A single
//!   `ROUTING_SYNC_TOKEN` for every backend is only accepted with `ROUTING_SYNC_ALLOW_SHARED_TOKEN=true`.
//!   The backend stores only the SHA-256 of the token in `ROUTING_SYNC_STATIC_TOKEN_HASHES`.
//! * **Entra application token (Method A)**: OAuth2 client credentials, one token per backend audience
//!   (`api://labmango-<backend_id>/.default` by default), cached until shortly before it expires and refreshed
//!   after a `401`. The Router authenticates to Entra with a certificate (signed client assertion, preferred)
//!   or a client secret.
//!
//! [`check_destination`] decides whether a credential may be sent to a backend at all: only to a backend
//! with a registered `backend_id` (its `/internal/info` is checked against it, CNS-2), and only over TLS
//! unless `SYNC_ALLOW_INSECURE_UPSTREAM` is on (AUTH-4).

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};

use crate::{
    db::backends::Backend,
    settings::{EntraClientCredential, SyncAuthSettings},
};

/// Refresh an Entra token this long before it expires.
const TOKEN_EARLY_REFRESH: Duration = Duration::from_secs(300);
/// Lifetime of a client assertion (Entra accepts at most 10 minutes).
const ASSERTION_LIFETIME_S: u64 = 300;
const CLIENT_ASSERTION_TYPE: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";

/// Whether the sync credential may be sent to `backend` (see the module documentation).
pub fn check_destination(backend: &Backend, allow_insecure_upstream: bool) -> Result<(), String> {
    if backend.backend_id.is_empty() {
        return Err(format!(
            "backend {} has no backend_id: register its BACKEND_ID on /admin/ first; the sync credential is only sent \
             to a backend whose identity is checked (CNS-2)",
            backend.prefix_key
        ));
    }
    if backend.upstream_url.starts_with("http://") && !allow_insecure_upstream {
        return Err(format!(
            "backend {} is registered with plain http://: the sync credential would cross the network unencrypted \
             (AUTH-4). Register its https:// URL, or set SYNC_ALLOW_INSECURE_UPSTREAM=true in development or when \
             every http:// backend runs on the Router's own server",
            backend.prefix_key
        ));
    }
    Ok(())
}

struct CachedToken {
    token: String,
    valid_until: Instant,
}

/// One slot per token scope, so a slow token request for one backend never holds up the others.
type Slot = Arc<tokio::sync::Mutex<Option<CachedToken>>>;

enum Mode {
    Static {
        token: Option<String>,
        dir: Option<PathBuf>,
    },
    Entra {
        http: reqwest::Client,
        token_url: String,
        client_id: String,
        credential: EntraClientCredential,
        scope_template: String,
        slots: Mutex<HashMap<String, Slot>>,
    },
}

pub struct SyncCredentials {
    mode: Mode,
}

impl SyncCredentials {
    /// `outbound` is the client used for Microsoft endpoints (proxy and CA bundle aware).
    pub fn new(settings: &SyncAuthSettings, outbound: reqwest::Client) -> SyncCredentials {
        let mode = match settings {
            SyncAuthSettings::Static { token, tokens_dir } => {
                Mode::Static { token: token.clone(), dir: tokens_dir.as_ref().map(PathBuf::from) }
            }
            SyncAuthSettings::Entra { tenant_id, client_id, credential, scope_template, token_url } => Mode::Entra {
                http: outbound,
                token_url: token_url.replace("{tenant}", tenant_id),
                client_id: client_id.clone(),
                credential: credential.clone(),
                scope_template: scope_template.clone(),
                slots: Mutex::new(HashMap::new()),
            },
        };
        SyncCredentials { mode }
    }

    /// Human-readable method, for logs and the admin page.
    pub fn method(&self) -> &'static str {
        match &self.mode {
            Mode::Static { .. } => "static",
            Mode::Entra { credential: EntraClientCredential::Certificate { .. }, .. } => "entra (certificate)",
            Mode::Entra { .. } => "entra (secret)",
        }
    }

    /// Warning to log at start-up when the configuration cannot authenticate at all, or is weaker than it should be.
    pub fn startup_warning(&self) -> Option<&'static str> {
        match &self.mode {
            Mode::Static { token: None, dir: None } => Some(
                "neither ROUTING_SYNC_TOKENS_DIR nor ROUTING_SYNC_TOKEN is set: the backends will answer 401 to every sync request",
            ),
            Mode::Static { token: Some(_), .. } => Some(
                "ROUTING_SYNC_TOKEN is sent to every backend without its own token file (ROUTING_SYNC_ALLOW_SHARED_TOKEN=true); \
                 use one token per backend in ROUTING_SYNC_TOKENS_DIR when there is more than one backend",
            ),
            _ => None,
        }
    }

    /// Bearer credential for `backend`; `Ok(None)` when none is configured (the request is sent without one).
    pub async fn bearer(&self, backend: &Backend) -> Result<Option<String>, String> {
        match &self.mode {
            Mode::Static { token, dir } => {
                if let Some(dir) = dir {
                    let mut names = vec![backend.prefix_key.as_str()];
                    if !backend.backend_id.is_empty() {
                        names.push(backend.backend_id.as_str());
                    }
                    for name in names {
                        let path = dir.join(name);
                        if let Ok(text) = tokio::fs::read_to_string(&path).await {
                            let t = text.trim();
                            if !t.is_empty() {
                                return Ok(Some(t.to_string()));
                            }
                        }
                    }
                }
                if token.is_some() {
                    tracing::debug!(backend = %backend.prefix_key, "no per-backend sync token file; using the shared ROUTING_SYNC_TOKEN");
                }
                Ok(token.clone())
            }
            Mode::Entra { http, token_url, client_id, credential, scope_template, slots } => {
                if backend.backend_id.is_empty() {
                    return Err(format!(
                        "backend {} has no backend_id; it is required with ROUTING_SYNC_AUTH=entra (token audience)",
                        backend.prefix_key
                    ));
                }
                let scope = scope_template.replace("{backend_id}", &backend.backend_id);
                let slot = slots.lock().expect("token slots").entry(scope.clone()).or_default().clone();
                let mut cached = slot.lock().await;
                if let Some(c) = cached.as_ref() {
                    if c.valid_until > Instant::now() {
                        return Ok(Some(c.token.clone()));
                    }
                }
                let (token, lifetime) = request_token(http, token_url, client_id, credential, &scope).await?;
                let valid_for = lifetime.saturating_sub(TOKEN_EARLY_REFRESH).max(Duration::from_secs(60));
                *cached = Some(CachedToken { token: token.clone(), valid_until: Instant::now() + valid_for });
                Ok(Some(token))
            }
        }
    }

    /// Forgets the cached token of `backend` (after a `401`). Returns whether a retry can help.
    pub async fn invalidate(&self, backend: &Backend) -> bool {
        match &self.mode {
            Mode::Static { .. } => false,
            Mode::Entra { scope_template, slots, .. } => {
                let scope = scope_template.replace("{backend_id}", &backend.backend_id);
                let slot = slots.lock().expect("token slots").get(&scope).cloned();
                match slot {
                    Some(slot) => slot.lock().await.take().is_some(),
                    None => false,
                }
            }
        }
    }
}

/// OAuth2 client-credentials request to Entra. Returns the access token and its lifetime.
async fn request_token(
    http: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    credential: &EntraClientCredential,
    scope: &str,
) -> Result<(String, Duration), String> {
    let mut form: Vec<(&str, String)> =
        vec![("grant_type", "client_credentials".into()), ("client_id", client_id.into()), ("scope", scope.into())];
    match credential {
        EntraClientCredential::Secret(secret) => form.push(("client_secret", secret.clone())),
        EntraClientCredential::Certificate { thumbprint_s256, key_pem } => {
            form.push(("client_assertion_type", CLIENT_ASSERTION_TYPE.into()));
            form.push(("client_assertion", client_assertion(token_url, client_id, thumbprint_s256, key_pem)?));
        }
    }
    let resp = http.post(token_url).form(&form).send().await.map_err(|e| format!("Entra token request failed: {e}"))?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let reason = body.get("error_description").or_else(|| body.get("error")).and_then(Value::as_str);
        return Err(format!("Entra token endpoint answered {status}: {}", reason.unwrap_or("no details")));
    }
    let token = body.get("access_token").and_then(Value::as_str).ok_or("Entra token response has no access_token")?;
    if let Some(kind) = body.get("token_type").and_then(Value::as_str) {
        if !kind.eq_ignore_ascii_case("bearer") {
            return Err(format!("Entra token response has token_type {kind:?}, expected Bearer"));
        }
    }
    let lifetime = Duration::from_secs(body.get("expires_in").and_then(Value::as_u64).unwrap_or(3600));
    Ok((token.to_string(), lifetime))
}

/// Signed client assertion (RFC 7523) for certificate authentication to Entra.
fn client_assertion(token_url: &str, client_id: &str, thumbprint_s256: &str, key_pem: &[u8]) -> Result<String, String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.x5t_s256 = Some(thumbprint_s256.to_string());
    let claims = json!({
        "aud": token_url,
        "iss": client_id,
        "sub": client_id,
        "jti": uuid::Uuid::new_v4().to_string(),
        "iat": now,
        "nbf": now,
        "exp": now + ASSERTION_LIFETIME_S,
    });
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(key_pem).map_err(|e| format!("client certificate key: {e}"))?;
    jsonwebtoken::encode(&header, &claims, &key).map_err(|e| format!("cannot sign the client assertion: {e}"))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    const KEY_PEM: &str = include_str!("testdata/test-client.key");
    const PUBLIC_PEM: &str = include_str!("testdata/test-client.pub.pem");
    const CERT_PEM: &str = include_str!("testdata/test-client.crt");

    fn backend_at(key: &str, id: &str, url: &str) -> Backend {
        Backend {
            id: 1,
            prefix_key: key.into(),
            name: "B".into(),
            is_active: true,
            upstream_url: url.into(),
            backend_id: id.into(),
        }
    }

    fn backend(key: &str, id: &str) -> Backend {
        backend_at(key, id, "")
    }

    #[test]
    fn credential_is_only_sent_to_identified_tls_backends() {
        assert!(check_destination(&backend_at("abc", "workspace_a", "https://a:8443"), false).is_ok());
        let err = check_destination(&backend_at("abc", "", "https://a:8443"), false).unwrap_err();
        assert!(err.contains("backend_id"), "{err}");
        let err = check_destination(&backend_at("abc", "workspace_a", "http://a:9001"), false).unwrap_err();
        assert!(err.contains("SYNC_ALLOW_INSECURE_UPSTREAM"), "{err}");
        assert!(check_destination(&backend_at("abc", "workspace_a", "http://a:9001"), true).is_ok());
        // A backend id is required even in development.
        assert!(check_destination(&backend_at("abc", "", "http://a:9001"), true).is_err());
    }

    #[tokio::test]
    async fn static_tokens_per_backend() {
        let dir = std::env::temp_dir().join(format!("router-tokens-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("abc"), "per-prefix\n").unwrap();
        std::fs::write(dir.join("workspace_b"), "per-id").unwrap();
        let c = SyncCredentials::new(
            &SyncAuthSettings::Static { token: Some("shared".into()), tokens_dir: Some(dir.display().to_string()) },
            reqwest::Client::new(),
        );
        assert_eq!(c.bearer(&backend("abc", "")).await.unwrap().as_deref(), Some("per-prefix"));
        assert_eq!(c.bearer(&backend("zzz", "workspace_b")).await.unwrap().as_deref(), Some("per-id"));
        assert_eq!(c.bearer(&backend("zzz", "")).await.unwrap().as_deref(), Some("shared"));
        assert!(!c.invalidate(&backend("abc", "")).await);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn entra(credential: EntraClientCredential, token_url: &str) -> SyncCredentials {
        SyncCredentials::new(
            &SyncAuthSettings::Entra {
                tenant_id: "t".into(),
                client_id: "router-app".into(),
                credential,
                scope_template: "api://labmango-{backend_id}/.default".into(),
                token_url: token_url.into(),
            },
            reqwest::Client::new(),
        )
    }

    #[tokio::test]
    async fn entra_needs_backend_id() {
        let c = entra(EntraClientCredential::Secret("s".into()), "http://127.0.0.1:9/{tenant}");
        assert!(c.bearer(&backend("abc", "")).await.unwrap_err().contains("backend_id"));
    }

    /// Minimal token endpoint: records each form body and answers a token named after the request number.
    async fn token_endpoint() -> (String, Arc<Mutex<Vec<String>>>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let count = Arc::new(AtomicUsize::new(0));
        let (b, n) = (bodies.clone(), count.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let read = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let len = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string())
                            })
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(0);
                        if body.len() >= len {
                            b.lock().unwrap().push(body.to_string());
                            break;
                        }
                    }
                    if read == 0 {
                        break;
                    }
                }
                let i = n.fetch_add(1, Ordering::SeqCst);
                let json = format!(r#"{{"access_token":"tok-{i}","token_type":"Bearer","expires_in":3600}}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (url, bodies, count)
    }

    fn form(body: &str) -> HashMap<String, String> {
        body.split('&')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), v.replace("%3A", ":").replace("%2F", "/").replace("%2E", ".")))
            .collect()
    }

    #[tokio::test]
    async fn entra_tokens_are_cached_per_backend_and_renewed_after_invalidate() {
        let (url, bodies, count) = token_endpoint().await;
        let c = entra(EntraClientCredential::Secret("s3cret".into()), &url);
        let a = backend("aaa", "workspace_a");
        let b = backend("bbb", "workspace_b");
        assert_eq!(c.bearer(&a).await.unwrap().as_deref(), Some("tok-0"));
        assert_eq!(c.bearer(&a).await.unwrap().as_deref(), Some("tok-0"));
        assert_eq!(c.bearer(&b).await.unwrap().as_deref(), Some("tok-1"));
        assert!(c.invalidate(&a).await);
        assert_eq!(c.bearer(&a).await.unwrap().as_deref(), Some("tok-2"));
        assert_eq!(count.load(Ordering::SeqCst), 3);
        let first = form(&bodies.lock().unwrap()[0]);
        assert_eq!(first["scope"], "api://labmango-workspace_a/.default");
        assert_eq!(first["client_secret"], "s3cret");
    }

    #[tokio::test]
    async fn entra_certificate_sends_a_signed_assertion_and_no_secret() {
        let (url, bodies, _) = token_endpoint().await;
        let thumbprint = crate::settings::certificate_thumbprint_s256(CERT_PEM).unwrap();
        let c = entra(
            EntraClientCredential::Certificate {
                thumbprint_s256: thumbprint.clone(),
                key_pem: KEY_PEM.as_bytes().to_vec(),
            },
            &url,
        );
        assert_eq!(c.method(), "entra (certificate)");
        c.bearer(&backend("aaa", "workspace_a")).await.unwrap();

        let sent = form(&bodies.lock().unwrap()[0]);
        assert!(!sent.contains_key("client_secret"));
        assert_eq!(sent["client_assertion_type"], CLIENT_ASSERTION_TYPE);
        let assertion = &sent["client_assertion"];
        let header = jsonwebtoken::decode_header(assertion).unwrap();
        assert_eq!(header.alg, jsonwebtoken::Algorithm::RS256);
        assert_eq!(header.x5t_s256.as_deref(), Some(thumbprint.as_str()));

        let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
        validation.set_audience(&[url.as_str()]);
        validation.set_issuer(&["router-app"]);
        validation.set_required_spec_claims(&["exp", "nbf", "aud", "iss", "sub"]);
        let key = jsonwebtoken::DecodingKey::from_rsa_pem(PUBLIC_PEM.as_bytes()).unwrap();
        let claims = jsonwebtoken::decode::<Value>(assertion, &key, &validation).unwrap().claims;
        assert_eq!(claims["sub"], "router-app");
        assert!(claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap() <= 600);
        assert!(claims["jti"].as_str().is_some_and(|j| !j.is_empty()));
    }
}
