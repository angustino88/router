//! Runtime settings, read from the environment (and an optional `.env` file).

use std::{env, fmt, fs, path::Path, time::Duration};

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub struct Settings {
    /// Address the HTTP API listens on (`LISTEN_ADDR`, default `0.0.0.0:8000`).
    pub listen_addr: String,
    pub database_url: String,
    pub db_max_connections: u32,
    /// Create or upgrade the tables at start-up.
    pub auto_migrate: bool,

    /// Expected `aud` of users' ID tokens: the frontend's application (client) ID (`AAD_AUDIENCE`).
    pub aad_audience: String,
    /// Signing keys of the tenant (`AAD_JWKS_URL`, default derived from `AAD_TENANT_ID`).
    pub aad_jwks_url: String,
    /// How long fetched signing keys are trusted before a background refresh.
    pub aad_jwks_cache_ttl: Duration,
    /// Extra PEM CA bundle for outbound HTTPS (JWKS). Defaults to the system bundle when present.
    pub ca_bundle: Option<String>,

    pub nginx_internal_base_url: String,
    pub nginx_internal_host_header: String,
    pub backend_sync_connect_timeout: Duration,
    pub backend_sync_read_timeout: Duration,
    /// How the Router authenticates to the backends' `/internal/*` API (`ROUTING_SYNC_AUTH`).
    pub sync_auth: SyncAuthSettings,
    /// Send the sync credential to backends registered with `http://` (`SYNC_ALLOW_INSECURE_UPSTREAM`,
    /// default off). Development, or production when every `http://` backend runs on the Router's own server: the
    /// credential is unencrypted (AUTH-4) and must not cross the network.
    pub sync_allow_insecure_upstream: bool,
    /// Long-poll wait sent as `wait=` to `/internal/changes/{entity}` (`SYNC_LONGPOLL_WAIT`, 0..30 s).
    pub sync_longpoll_wait: u64,

    /// Master switch for the scheduler and the stream sync. Schedules live in the database.
    pub sync_enabled: bool,
    /// Interval of the stream check jobs when their schedule is first created (`SYNC_CHECK_INTERVAL`).
    pub sync_check_interval: Duration,

    /// Directory shared with the nginx container: backend map, reload request, nginx status (`NGINX_MAP_DIR`).
    pub nginx_map_dir: String,

    /// Users claimed by several backends may choose one (`ROUTING_USER_BACKEND_CHOICE`, default off):
    /// `POST /routing/resolve/user/choices` then lists every backend that claims the user. Off, such a user is a
    /// conflict that resolves to nothing (backend spec CNS-6). Agents never choose.
    pub user_backend_choice: bool,

    /// Admin account for /admin/ and /admin/api/*. Both must be set, otherwise admin is disabled.
    pub admin_username: Option<String>,
    pub admin_password: Option<String>,

    /// Only one replica runs the stream sync and the scheduler (PostgreSQL advisory lock, `LEADER_ELECTION`).
    pub leader_election: bool,
}

/// Sync credential (routing-spec section 10.3). `Debug` never prints secrets.
#[derive(Clone)]
pub enum SyncAuthSettings {
    /// Method B: static bearer token. A file `<tokens_dir>/<prefix_key>` (or `/<backend_id>`) holds each
    /// backend's own token (AUTH-2). `token` is sent to every backend without a file; it is only accepted
    /// with `ROUTING_SYNC_ALLOW_SHARED_TOKEN=true`, because one token for several backends lets any of them
    /// replay it against the others.
    Static { token: Option<String>, tokens_dir: Option<String> },
    /// Method A: Entra application token (OAuth2 client credentials), one audience per backend.
    Entra {
        tenant_id: String,
        client_id: String,
        credential: EntraClientCredential,
        /// `{backend_id}` is replaced with the backend's registered `backend_id`.
        scope_template: String,
        /// Token endpoint; `{tenant}` is replaced with `tenant_id`.
        token_url: String,
    },
}

/// How the Router proves its identity to Entra.
#[derive(Clone)]
pub enum EntraClientCredential {
    /// Client secret (`ROUTING_SYNC_CLIENT_SECRET` / `_FILE`).
    Secret(String),
    /// Certificate (`ROUTING_SYNC_CLIENT_CERTIFICATE_FILE` + `ROUTING_SYNC_CLIENT_KEY_FILE`): a signed client
    /// assertion (RFC 7523) is sent instead of a secret; the private key never leaves the Router.
    Certificate {
        /// Base64url SHA-256 of the certificate's DER encoding (`x5t#S256` header).
        thumbprint_s256: String,
        /// PEM RSA private key.
        key_pem: Vec<u8>,
    },
}

impl fmt::Debug for SyncAuthSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncAuthSettings::Static { token, tokens_dir } => f
                .debug_struct("Static")
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .field("tokens_dir", tokens_dir)
                .finish(),
            SyncAuthSettings::Entra { tenant_id, client_id, credential, scope_template, token_url } => f
                .debug_struct("Entra")
                .field("tenant_id", tenant_id)
                .field("client_id", client_id)
                .field("credential", credential)
                .field("scope_template", scope_template)
                .field("token_url", token_url)
                .finish(),
        }
    }
}

impl fmt::Debug for EntraClientCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EntraClientCredential::Secret(_) => f.write_str("Secret(<redacted>)"),
            EntraClientCredential::Certificate { thumbprint_s256, .. } => {
                f.debug_struct("Certificate").field("thumbprint_s256", thumbprint_s256).finish_non_exhaustive()
            }
        }
    }
}

impl Settings {
    pub fn from_env() -> Result<Settings> {
        load_env_file();

        let database_url = var("DATABASE_URL").context("DATABASE_URL is not set")?;
        if !(database_url.starts_with("postgres://") || database_url.starts_with("postgresql://")) {
            bail!("DATABASE_URL must be a PostgreSQL URL (postgres://user:pass@host:5432/db)");
        }
        let aad_jwks_url = match (var("AAD_JWKS_URL"), var("AAD_TENANT_ID")) {
            (Some(url), _) => url,
            (None, Some(tenant)) => format!("https://login.microsoftonline.com/{tenant}/discovery/v2.0/keys"),
            (None, None) => bail!("AAD_TENANT_ID (or AAD_JWKS_URL) is not set"),
        };

        let ca_bundle = match var("CA_BUNDLE") {
            Some(p) if p.is_empty() => None,
            Some(p) => Some(p),
            None => ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt"]
                .into_iter()
                .find(|p| Path::new(p).exists())
                .map(str::to_string),
        };

        let settings = Settings {
            listen_addr: var("LISTEN_ADDR").unwrap_or_else(|| "0.0.0.0:8000".into()),
            database_url,
            db_max_connections: parse("DB_MAX_CONNECTIONS", 20u32)?,
            auto_migrate: parse_bool("AUTO_MIGRATE", true)?,

            aad_audience: var("AAD_AUDIENCE").context("AAD_AUDIENCE (the frontend's client ID) is not set")?,
            aad_jwks_url,
            aad_jwks_cache_ttl: Duration::from_secs(parse("AAD_JWKS_CACHE_TTL", 3600u64)?),
            ca_bundle,

            nginx_internal_base_url: var("NGINX_INTERNAL_BASE_URL")
                .unwrap_or_else(|| "http://nginx:8080".into())
                .trim_end_matches('/')
                .to_string(),
            nginx_internal_host_header: var("NGINX_INTERNAL_HOST_HEADER").unwrap_or_else(|| "localhost".into()),
            backend_sync_connect_timeout: secs_f64("BACKEND_SYNC_CONNECT_TIMEOUT", 5.0)?,
            backend_sync_read_timeout: secs_f64("BACKEND_SYNC_READ_TIMEOUT", 60.0)?,
            sync_auth: sync_auth_from(&var)?,
            sync_allow_insecure_upstream: parse_bool("SYNC_ALLOW_INSECURE_UPSTREAM", false)?,
            sync_longpoll_wait: parse("SYNC_LONGPOLL_WAIT", 30u64)?,

            sync_enabled: parse_bool("SYNC_ENABLED", true)?,
            sync_check_interval: Duration::from_secs(parse("SYNC_CHECK_INTERVAL", 3600u64)?),

            user_backend_choice: parse_bool("ROUTING_USER_BACKEND_CHOICE", false)?,

            nginx_map_dir: var("NGINX_MAP_DIR").unwrap_or_else(|| "/nginx-map".into()),

            // Not trimmed beyond `var`: spaces at the ends of a password in .env are almost always a mistake.
            admin_username: var("ADMIN_USERNAME"),
            admin_password: var("ADMIN_PASSWORD"),

            leader_election: parse_bool("LEADER_ELECTION", true)?,
        };
        if settings.sync_longpoll_wait > 30 {
            bail!("SYNC_LONGPOLL_WAIT must be between 0 and 30 seconds (the backend maximum)");
        }
        // A held long-poll must end on the server's side, not on our read timeout.
        if settings.backend_sync_read_timeout.as_secs_f64() < settings.sync_longpoll_wait as f64 + 10.0 {
            bail!("BACKEND_SYNC_READ_TIMEOUT must be at least SYNC_LONGPOLL_WAIT + 10 seconds");
        }
        Ok(settings)
    }
}

/// Reads the sync credential settings through `var` (the environment, or a map in tests).
fn sync_auth_from(var: &dyn Fn(&str) -> Option<String>) -> Result<SyncAuthSettings> {
    let mode = var("ROUTING_SYNC_AUTH").unwrap_or_else(|| "static".into()).to_ascii_lowercase();
    match mode.as_str() {
        "static" => {
            let token = secret(var, "ROUTING_SYNC_TOKEN")?;
            let allow_shared = parse_bool_with(var, "ROUTING_SYNC_ALLOW_SHARED_TOKEN", false)?;
            if token.is_some() && !allow_shared {
                bail!(
                    "ROUTING_SYNC_TOKEN sends the same token to every backend, so any backend could replay it \
                     against the others (backend spec AUTH-2). Give each backend its own token in \
                     ROUTING_SYNC_TOKENS_DIR, or set ROUTING_SYNC_ALLOW_SHARED_TOKEN=true for a single backend or \
                     development"
                );
            }
            Ok(SyncAuthSettings::Static { token, tokens_dir: var("ROUTING_SYNC_TOKENS_DIR") })
        }
        "entra" => {
            let need =
                |name: &str| var(name).with_context(|| format!("{name} is required when ROUTING_SYNC_AUTH=entra"));
            let token_url = var("ROUTING_SYNC_TOKEN_URL")
                .unwrap_or_else(|| "https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token".into());
            if !(token_url.starts_with("https://") || is_loopback_http(&token_url)) {
                bail!("ROUTING_SYNC_TOKEN_URL must be an https:// URL (plain http only on localhost, for tests)");
            }
            Ok(SyncAuthSettings::Entra {
                tenant_id: need("ROUTING_SYNC_ENTRA_TENANT_ID")?,
                client_id: need("ROUTING_SYNC_CLIENT_ID")?,
                credential: entra_credential(var)?,
                scope_template: var("ROUTING_SYNC_SCOPE_TEMPLATE")
                    .unwrap_or_else(|| "api://labmango-{backend_id}/.default".into()),
                token_url,
            })
        }
        other => bail!("ROUTING_SYNC_AUTH={other:?} must be static or entra"),
    }
}

fn entra_credential(var: &dyn Fn(&str) -> Option<String>) -> Result<EntraClientCredential> {
    let secret = secret(var, "ROUTING_SYNC_CLIENT_SECRET")?;
    match (var("ROUTING_SYNC_CLIENT_CERTIFICATE_FILE"), var("ROUTING_SYNC_CLIENT_KEY_FILE"), secret) {
        (Some(_), _, Some(_)) => {
            bail!("set either ROUTING_SYNC_CLIENT_CERTIFICATE_FILE or ROUTING_SYNC_CLIENT_SECRET(_FILE), not both")
        }
        (Some(cert), Some(key), None) => {
            let cert_pem = fs::read_to_string(&cert)
                .with_context(|| format!("read ROUTING_SYNC_CLIENT_CERTIFICATE_FILE {cert}"))?;
            let key_pem = fs::read(&key).with_context(|| format!("read ROUTING_SYNC_CLIENT_KEY_FILE {key}"))?;
            // Parsing alone accepts other PEM blocks; sign once so a wrong file fails at start-up.
            jsonwebtoken::EncodingKey::from_rsa_pem(&key_pem)
                .ok()
                .and_then(|key| {
                    jsonwebtoken::encode(
                        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
                        &serde_json::json!({}),
                        &key,
                    )
                    .ok()
                })
                .context("ROUTING_SYNC_CLIENT_KEY_FILE must be a PEM RSA private key")?;
            Ok(EntraClientCredential::Certificate { thumbprint_s256: certificate_thumbprint_s256(&cert_pem)?, key_pem })
        }
        (Some(_), None, None) => {
            bail!("ROUTING_SYNC_CLIENT_KEY_FILE is required with ROUTING_SYNC_CLIENT_CERTIFICATE_FILE")
        }
        (None, _, Some(secret)) => Ok(EntraClientCredential::Secret(secret)),
        (None, _, None) => bail!(
            "ROUTING_SYNC_AUTH=entra needs ROUTING_SYNC_CLIENT_CERTIFICATE_FILE + ROUTING_SYNC_CLIENT_KEY_FILE \
             (preferred) or ROUTING_SYNC_CLIENT_SECRET(_FILE)"
        ),
    }
}

/// Base64url SHA-256 of the first certificate in a PEM file (the `x5t#S256` JWT header).
pub fn certificate_thumbprint_s256(pem: &str) -> Result<String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let start = pem.find(BEGIN).context("no PEM certificate found")? + BEGIN.len();
    let len = pem[start..].find(END).context("PEM certificate is not terminated")?;
    let b64: String = pem[start..start + len].chars().filter(|c| !c.is_whitespace()).collect();
    let der = STANDARD.decode(b64).context("PEM certificate is not valid base64")?;
    Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(&der)))
}

fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Secret from `NAME`, or from the file named by `NAME_FILE` (Docker secrets, AUTH-7). The file wins.
fn secret(var: &dyn Fn(&str) -> Option<String>, name: &str) -> Result<Option<String>> {
    if let Some(path) = var(&format!("{name}_FILE")) {
        let text = fs::read_to_string(&path).with_context(|| format!("read {name}_FILE {path}"))?;
        let text = text.trim().to_string();
        return Ok((!text.is_empty()).then_some(text));
    }
    Ok(var(name))
}

/// Non-empty environment variable.
fn var(name: &str) -> Option<String> {
    env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn parse<T: std::str::FromStr>(name: &str, default: T) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    match var(name) {
        None => Ok(default),
        Some(v) => v.parse::<T>().map_err(|e| anyhow::anyhow!("{name}={v:?}: {e}")),
    }
}

fn secs_f64(name: &str, default: f64) -> Result<Duration> {
    let v = parse(name, default)?;
    if !(v.is_finite() && v > 0.0) {
        bail!("{name} must be a positive number of seconds");
    }
    Ok(Duration::from_secs_f64(v))
}

/// Accepted boolean spellings: true/on/ok/y/yes/1 and false/off/n/no/0.
fn parse_bool(name: &str, default: bool) -> Result<bool> {
    parse_bool_with(&var, name, default)
}

fn parse_bool_with(var: &dyn Fn(&str) -> Option<String>, name: &str, default: bool) -> Result<bool> {
    match var(name) {
        None => Ok(default),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "true" | "on" | "ok" | "y" | "yes" | "1" => Ok(true),
            "false" | "off" | "n" | "no" | "0" => Ok(false),
            _ => bail!("{name}={v:?} is not a boolean"),
        },
    }
}

/// Reads `$ENV_FILE` (default `./.env`) like `environ.Env.read_env`: `KEY=value` lines,
/// optional `export `, optional quotes; variables already set in the environment win.
fn load_env_file() {
    let path = env::var("ENV_FILE").unwrap_or_else(|_| ".env".into());
    let Ok(text) = fs::read_to_string(&path) else { return };
    for (k, v) in parse_env_text(&text) {
        if env::var_os(&k).is_none() {
            env::set_var(k, v);
        }
    }
}

pub fn parse_env_text(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim();
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let v = v.trim();
        let v = if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
        {
            &v[1..v.len() - 1]
        } else {
            // Strip an inline comment only when it is separated by whitespace.
            v.split_once(" #").map(|(a, _)| a.trim_end()).unwrap_or(v)
        };
        out.push((k.to_string(), v.to_string()));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const CERT_PEM: &str = include_str!("jobs/testdata/test-client.crt");
    /// `openssl x509 -outform DER | openssl dgst -sha256 -binary | base64url`
    const CERT_THUMBPRINT: &str = "wKVbEB8G0bs80LutrIChdO95GFRGU_Eb1t5k8NF_RzM";

    fn auth(pairs: &[(&str, &str)]) -> Result<SyncAuthSettings> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        sync_auth_from(&move |name: &str| map.get(name).cloned())
    }

    fn testdata(name: &str) -> String {
        format!("{}/src/jobs/testdata/{name}", env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn shared_static_token_needs_explicit_opt_in() {
        let err = auth(&[("ROUTING_SYNC_TOKEN", "t")]).unwrap_err().to_string();
        assert!(err.contains("AUTH-2") && err.contains("ROUTING_SYNC_ALLOW_SHARED_TOKEN"), "{err}");
        assert!(auth(&[("ROUTING_SYNC_TOKEN", "t"), ("ROUTING_SYNC_ALLOW_SHARED_TOKEN", "true")]).is_ok());
        assert!(auth(&[("ROUTING_SYNC_TOKENS_DIR", "/run/secrets/sync-tokens")]).is_ok());
        assert!(auth(&[]).is_ok());
    }

    #[test]
    fn entra_credential_choices() {
        let base =
            [("ROUTING_SYNC_AUTH", "entra"), ("ROUTING_SYNC_ENTRA_TENANT_ID", "t"), ("ROUTING_SYNC_CLIENT_ID", "c")];
        let with = |extra: &[(&str, &str)]| auth(&[&base[..], extra].concat());

        assert!(matches!(
            with(&[("ROUTING_SYNC_CLIENT_SECRET", "s")]).unwrap(),
            SyncAuthSettings::Entra { credential: EntraClientCredential::Secret(_), .. }
        ));
        let (cert, key) = (testdata("test-client.crt"), testdata("test-client.key"));
        match with(&[("ROUTING_SYNC_CLIENT_CERTIFICATE_FILE", &cert), ("ROUTING_SYNC_CLIENT_KEY_FILE", &key)]).unwrap()
        {
            SyncAuthSettings::Entra {
                credential: EntraClientCredential::Certificate { thumbprint_s256, .. }, ..
            } => {
                assert_eq!(thumbprint_s256, CERT_THUMBPRINT)
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(with(&[]).is_err());
        assert!(with(&[("ROUTING_SYNC_CLIENT_CERTIFICATE_FILE", &cert)]).is_err());
        assert!(with(&[
            ("ROUTING_SYNC_CLIENT_CERTIFICATE_FILE", &cert),
            ("ROUTING_SYNC_CLIENT_KEY_FILE", &key),
            ("ROUTING_SYNC_CLIENT_SECRET", "s"),
        ])
        .is_err());
        // The certificate is not a private key.
        assert!(
            with(&[("ROUTING_SYNC_CLIENT_CERTIFICATE_FILE", &cert), ("ROUTING_SYNC_CLIENT_KEY_FILE", &cert)]).is_err()
        );
    }

    #[test]
    fn entra_token_url_must_be_https() {
        let base = [
            ("ROUTING_SYNC_AUTH", "entra"),
            ("ROUTING_SYNC_ENTRA_TENANT_ID", "t"),
            ("ROUTING_SYNC_CLIENT_ID", "c"),
            ("ROUTING_SYNC_CLIENT_SECRET", "s"),
        ];
        let with_url = |url: &str| auth(&[&base[..], &[("ROUTING_SYNC_TOKEN_URL", url)]].concat());
        assert!(with_url("http://login.example/token").is_err());
        assert!(with_url("http://127.0.0.1.evil.example/token").is_err());
        assert!(with_url("https://login.example/token").is_ok());
        assert!(with_url("http://127.0.0.1:8765/token").is_ok());
        assert!(with_url("http://localhost/token").is_ok());
    }

    #[test]
    fn thumbprint_of_first_certificate() {
        assert_eq!(certificate_thumbprint_s256(CERT_PEM).unwrap(), CERT_THUMBPRINT);
        assert!(certificate_thumbprint_s256("not a pem").is_err());
    }

    #[test]
    fn debug_never_prints_secrets() {
        let static_auth = SyncAuthSettings::Static { token: Some("static-secret".into()), tokens_dir: None };
        let entra = SyncAuthSettings::Entra {
            tenant_id: "t".into(),
            client_id: "c".into(),
            credential: EntraClientCredential::Secret("client-secret".into()),
            scope_template: String::new(),
            token_url: String::new(),
        };
        let cert = EntraClientCredential::Certificate { thumbprint_s256: "tp".into(), key_pem: b"PRIVATE".to_vec() };
        let printed = format!("{static_auth:?} {entra:?} {cert:?}");
        for secret in ["static-secret", "client-secret", "PRIVATE"] {
            assert!(!printed.contains(secret), "{printed}");
        }
        assert!(printed.contains("tp"));
    }

    #[test]
    fn env_file_parsing() {
        let got = parse_env_text("# c\nA=1\nexport B = \"two words\"\nC='x#y'\nD=v # note\nbad line\n");
        assert_eq!(
            got,
            vec![
                ("A".into(), "1".into()),
                ("B".into(), "two words".into()),
                ("C".into(), "x#y".into()),
                ("D".into(), "v".into()),
            ]
        );
    }
}
