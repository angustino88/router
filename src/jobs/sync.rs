//! Routing sync with the core backends (the private `/internal/*` API of each department backend).
//!
//! Two streams per backend, `users` and `agents`. Each claim is only a key:
//!
//! * users: `entra:<tenant UUID>:<object UUID>`;
//! * agents: the agent UUID.
//!
//! Only the keys are stored.
//!
//! Protocol (see the core's routing-sync spec):
//!
//! 1. [`Syncer::resync`]: download `/internal/snapshot/{entity}` page by page, replay
//!    `/internal/changes/{entity}` from the first page's watermark, then publish the whole list and its
//!    cursor `(epoch, version)` in one transaction.
//! 2. [`Syncer::poll_once`]: long-poll `/internal/changes/{entity}?since=&epoch=&wait=30` and apply each
//!    page together with the new cursor. `mode: "reset"` means a full resync.
//!
//! The long-poll loops run in [`super::stream`]. The scheduled jobs (`sync_all_backend_*`) are a safety net:
//! [`Syncer::sync_all`] checks each stream against `/internal/info` and `/internal/digest` and resyncs on drift.
//!
//! Requests go through the internal Nginx entrypoint: `GET {NGINX_INTERNAL_BASE_URL}/t/{prefix_key}/internal/...`
//! with `Host: {NGINX_INTERNAL_HOST_HEADER}` and `Authorization: Bearer <token of that backend>`, bypassing any
//! HTTP(S)_PROXY settings. Each backend has its own token, in `{ROUTING_SYNC_TOKENS_DIR}/{prefix_key}`; the
//! backend stores only its SHA-256 (`ROUTING_SYNC_STATIC_TOKEN_HASHES`). `ROUTING_SYNC_TOKEN` is a shared
//! fallback for backends without a token file.

use std::{collections::HashSet, path::PathBuf, time::Duration};

use anyhow::Result;
use reqwest::{
    header::{AUTHORIZATION, HOST},
    StatusCode,
};
use serde_json::{json, Map, Value};
use sqlx::PgPool;

use crate::{
    db::{
        backends::{self as backend_db, Backend},
        mappings::{self, ApplyCounts, Cursor},
        routing::canonical_uuid,
        Kind,
    },
    settings::Settings,
};

pub const INFO: &str = "internal/info";
const SNAPSHOT_LIMIT: u32 = 1000;
const CHANGES_LIMIT: u32 = 500;
/// Upper bound of change pages replayed by one resync; a stream changing faster than that is retried later.
const MAX_REPLAY_PAGES: usize = 1000;

/// Error reported as `"error"` in the task result and in the logs.
#[derive(Debug)]
pub struct SyncError {
    pub name: &'static str,
    pub message: String,
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.name, self.message)
    }
}

impl From<sqlx::Error> for SyncError {
    fn from(e: sqlx::Error) -> Self {
        SyncError { name: "DatabaseError", message: e.to_string() }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Task {
    Users,
    Agents,
}

impl Task {
    pub const ALL: [Task; 2] = [Task::Users, Task::Agents];

    fn error_name(self) -> &'static str {
        match self {
            Task::Users => "BackendUserSyncError",
            Task::Agents => "BackendAgentSyncError",
        }
    }

    fn err(self, message: impl Into<String>) -> SyncError {
        SyncError { name: self.error_name(), message: message.into() }
    }

    /// Name used for schedules and run history (unchanged, so existing schedule rows keep working).
    pub fn name(self) -> &'static str {
        match self {
            Task::Users => "sync_all_backend_users",
            Task::Agents => "sync_all_backend_agents",
        }
    }

    /// Task name registered in Celery, used to import old beat schedules.
    pub fn celery_name(self) -> &'static str {
        match self {
            Task::Users => "tenant.tasks.sync_all_backend_users",
            Task::Agents => "tenant.tasks.sync_all_backend_agents",
        }
    }

    pub fn from_name(name: &str) -> Option<Task> {
        Task::ALL.into_iter().find(|t| t.name() == name)
    }

    pub fn kind(self) -> Kind {
        match self {
            Task::Users => Kind::Users,
            Task::Agents => Kind::Agents,
        }
    }

    pub fn entity(self) -> &'static str {
        self.kind().entity()
    }
}

// ------------------------------------------------------------------ wire formats

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotPage {
    pub epoch: String,
    pub head_version: u64,
    pub keys: Vec<String>,
    pub next_after: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Upsert,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub op: Op,
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangesPage {
    Delta { epoch: String, version: u64, has_more: bool, changes: Vec<Change> },
    Reset { reason: String },
}

/// Non-negative JSON integer (not a bool or float).
fn uint(m: &Map<String, Value>, name: &str) -> Option<u64> {
    match m.get(name)? {
        Value::Number(n) if !n.is_f64() => n.as_u64(),
        _ => None,
    }
}

fn string<'a>(m: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    m.get(name).and_then(Value::as_str)
}

pub fn parse_snapshot(data: &Map<String, Value>) -> Result<SnapshotPage, String> {
    let epoch = string(data, "epoch").ok_or("snapshot: epoch is missing")?.to_string();
    let head_version = uint(data, "head_version").ok_or("snapshot: head_version is missing")?;
    let items = data.get("items").and_then(Value::as_array).ok_or("snapshot: items must be a list")?;
    let mut keys = Vec::with_capacity(items.len());
    for item in items {
        let key = item.as_object().and_then(|i| string(i, "key")).ok_or("snapshot: each item needs a key")?;
        keys.push(key.to_string());
    }
    let next_after = match data.get("next_after") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("snapshot: next_after must be a string or null".into()),
    };
    Ok(SnapshotPage { epoch, head_version, keys, next_after })
}

pub fn parse_changes(data: &Map<String, Value>) -> Result<ChangesPage, String> {
    match string(data, "mode") {
        Some("reset") => Ok(ChangesPage::Reset { reason: string(data, "reason").unwrap_or("unknown").to_string() }),
        Some("delta") => {
            let epoch = string(data, "epoch").ok_or("changes: epoch is missing")?.to_string();
            let version = uint(data, "version").ok_or("changes: version is missing")?;
            let has_more = data.get("has_more").and_then(Value::as_bool).unwrap_or(false);
            let list = data.get("changes").and_then(Value::as_array).ok_or("changes: changes must be a list")?;
            let mut changes = Vec::with_capacity(list.len());
            for c in list {
                let c = c.as_object().ok_or("changes: each change must be an object")?;
                let key = string(c, "key").ok_or("changes: each change needs a key")?.to_string();
                let op = match string(c, "op") {
                    Some("upsert") => Op::Upsert,
                    Some("delete") => Op::Delete,
                    _ => return Err("changes: op must be upsert or delete".into()),
                };
                changes.push(Change { op, key });
            }
            Ok(ChangesPage::Delta { epoch, version, has_more, changes })
        }
        _ => Err("changes: mode must be delta or reset".into()),
    }
}

/// `(epoch, version)` of one stream in `GET /internal/info`.
pub fn parse_info(data: &Map<String, Value>, entity: &str) -> Result<(String, u64), String> {
    let e = data
        .get("entities")
        .and_then(Value::as_object)
        .and_then(|m| m.get(entity))
        .and_then(Value::as_object)
        .ok_or_else(|| format!("info: stream {entity} is not advertised"))?;
    let epoch = string(e, "epoch").ok_or("info: epoch is missing")?.to_string();
    let version = uint(e, "version").ok_or("info: version is missing")?;
    Ok((epoch, version))
}

/// Canonical stored form of a stream key: user keys lowercase, agent keys as canonical UUIDs.
pub fn normalize_key(kind: Kind, raw: &str) -> Result<String, String> {
    match kind {
        Kind::Users => {
            let key = raw.trim().to_ascii_lowercase();
            if !key.starts_with("entra:") || key.len() > 255 {
                return Err(format!("invalid user key {raw:?}"));
            }
            Ok(key)
        }
        Kind::Agents => canonical_uuid(raw).ok_or_else(|| format!("invalid agent key {raw:?}")),
    }
}

// ------------------------------------------------------------------ syncer

/// Result of one long-poll round.
#[derive(Debug)]
pub enum PollOutcome {
    /// Nothing changed within the wait.
    Idle,
    /// A page was applied; `has_more` asks for the next page right away.
    Applied { counts: ApplyCounts, to: Cursor, has_more: bool },
    /// The stored cursor moved meanwhile (a resync ran); re-read it.
    Stale,
    /// The backend asked for a full resync (`epoch_changed`, `cursor_ahead`, `history_pruned`).
    Reset(String),
}

#[derive(Clone)]
pub struct Syncer {
    pub pool: PgPool,
    http: reqwest::Client,
    base_url: String,
    host_header: String,
    tokens_dir: Option<PathBuf>,
    shared_token: Option<String>,
    wait: u64,
}

impl Syncer {
    pub fn new(pool: PgPool, s: &Settings) -> Result<Syncer> {
        let http = reqwest::Client::builder()
            // Internal requests must bypass inherited HTTP_PROXY/HTTPS_PROXY settings.
            .no_proxy()
            .connect_timeout(s.backend_sync_connect_timeout)
            .read_timeout(s.backend_sync_read_timeout)
            .pool_idle_timeout(Duration::from_secs(90))
            .build()?;
        match (&s.routing_sync_tokens_dir, &s.routing_sync_token) {
            (None, None) => tracing::warn!(
                "neither ROUTING_SYNC_TOKENS_DIR nor ROUTING_SYNC_TOKEN is set: the backends will answer 401 to every sync request"
            ),
            (None, Some(_)) => tracing::warn!(
                "only the shared ROUTING_SYNC_TOKEN is set: give each backend its own token (ROUTING_SYNC_TOKENS_DIR, `tenant-resolver sync-token create <prefix_key>`)"
            ),
            (Some(dir), _) => tracing::info!(dir = %dir, "per-backend sync tokens"),
        }
        Ok(Syncer {
            pool,
            http,
            base_url: s.nginx_internal_base_url.clone(),
            host_header: s.nginx_internal_host_header.clone(),
            tokens_dir: s.routing_sync_tokens_dir.as_ref().map(PathBuf::from),
            shared_token: s.routing_sync_token.clone(),
            wait: s.sync_longpoll_wait,
        })
    }

    /// Bearer token for `backend`: its own file `<ROUTING_SYNC_TOKENS_DIR>/<prefix_key>`, read on every call so a
    /// new or rotated token needs no restart, else the shared `ROUTING_SYNC_TOKEN`.
    async fn token_for(&self, backend: &Backend) -> Option<String> {
        if let Some(dir) = &self.tokens_dir {
            if let Ok(text) = tokio::fs::read_to_string(dir.join(&backend.prefix_key)).await {
                let token = text.trim();
                if !token.is_empty() {
                    return Some(token.to_string());
                }
            }
        }
        self.shared_token.clone()
    }

    pub fn url(&self, backend: &Backend, endpoint: &str) -> String {
        format!("{}/t/{}/{}", self.base_url, backend.prefix_key, endpoint)
    }

    /// GET a sync endpoint and return its `data` object.
    async fn get(
        &self,
        backend: &Backend,
        endpoint: &str,
        query: &[(&str, String)],
        task: Task,
    ) -> Result<Map<String, Value>, SyncError> {
        let url = self.url(backend, endpoint);
        let fail = |cause: String| task.err(format!("{endpoint} on {}: {cause}", backend.prefix_key));
        let mut req = self.http.get(&url).header(HOST, &self.host_header).query(query);
        let token = self.token_for(backend).await;
        if let Some(t) = &token {
            req = req.header(AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = req.send().await.map_err(|e| fail(e.to_string()))?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let hint = match (&self.tokens_dir, &token) {
                (_, None) => format!(
                    "no token for this backend: create one with `tenant-resolver sync-token create {}`",
                    backend.prefix_key
                ),
                (Some(dir), Some(_)) => format!(
                    "check the token file {} and the backend's ROUTING_SYNC_STATIC_TOKEN_HASHES",
                    dir.join(&backend.prefix_key).display()
                ),
                (None, Some(_)) => "check ROUTING_SYNC_TOKEN and the backend's ROUTING_SYNC_STATIC_TOKEN_HASHES".into(),
            };
            return Err(fail(format!("HTTP {status}: {hint}")));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(fail(format!("HTTP {status}: {}", body.chars().take(300).collect::<String>())));
        }
        let payload: Value = resp.json().await.map_err(|e| fail(format!("invalid JSON: {e}")))?;
        match payload {
            Value::Object(mut m) => match m.remove("data") {
                Some(Value::Object(d)) => Ok(d),
                _ => Err(fail("response has no data object".into())),
            },
            _ => Err(fail("response must be an object".into())),
        }
    }

    async fn changes(
        &self,
        backend: &Backend,
        task: Task,
        epoch: &str,
        since: u64,
        wait: u64,
    ) -> Result<ChangesPage, SyncError> {
        let mut query =
            vec![("since", since.to_string()), ("epoch", epoch.to_string()), ("limit", CHANGES_LIMIT.to_string())];
        if wait > 0 {
            query.push(("wait", wait.to_string()));
        }
        let data = self.get(backend, &format!("internal/changes/{}", task.entity()), &query, task).await?;
        let page = parse_changes(&data).map_err(|m| task.err(m))?;
        // The backend answers another epoch with a reset; treat a mismatching delta the same way.
        if let ChangesPage::Delta { epoch: got, .. } = &page {
            if got != epoch {
                return Ok(ChangesPage::Reset { reason: "epoch_changed".into() });
            }
        }
        Ok(page)
    }

    /// Rows to store: the key only (the extra column stays empty).
    fn records(keys: Vec<String>) -> Vec<(String, String)> {
        keys.into_iter().map(|k| (k, String::new())).collect()
    }

    /// Full snapshot + replay, then atomic publish of the list and its cursor.
    pub async fn resync(&self, backend: &Backend, task: Task) -> Result<Value, SyncError> {
        let kind = task.kind();
        let entity = task.entity();
        let mut staged: HashSet<String> = HashSet::new();
        let mut after: Option<String> = None;
        let mut watermark: Option<(String, u64)> = None;

        loop {
            let mut query = vec![("limit", SNAPSHOT_LIMIT.to_string())];
            if let Some(a) = &after {
                query.push(("after", a.clone()));
            }
            let data = self.get(backend, &format!("internal/snapshot/{entity}"), &query, task).await?;
            let page = parse_snapshot(&data).map_err(|m| task.err(m))?;
            match watermark.as_ref().map(|(epoch, _)| *epoch != page.epoch) {
                None => watermark = Some((page.epoch.clone(), page.head_version)),
                Some(true) => return Err(task.err("epoch changed during the snapshot; retrying")),
                Some(false) => {}
            }
            for k in &page.keys {
                staged.insert(normalize_key(kind, k).map_err(|m| task.err(m))?);
            }
            match page.next_after {
                Some(n) => after = Some(n),
                None => break,
            }
        }

        let (epoch, mut version) = watermark.expect("the first snapshot page sets the watermark");
        let mut pages = 0;
        loop {
            match self.changes(backend, task, &epoch, version, 0).await? {
                ChangesPage::Reset { reason } => {
                    return Err(task.err(format!("stream reset during resync ({reason}); retrying")));
                }
                ChangesPage::Delta { version: v, has_more, changes, .. } => {
                    for c in changes {
                        let key = normalize_key(kind, &c.key).map_err(|m| task.err(m))?;
                        match c.op {
                            Op::Upsert => staged.insert(key),
                            Op::Delete => staged.remove(&key),
                        };
                    }
                    version = v;
                    if !has_more {
                        break;
                    }
                }
            }
            pages += 1;
            if pages >= MAX_REPLAY_PAGES {
                return Err(task.err("too many change pages during resync; retrying"));
            }
        }

        let mut keys: Vec<String> = staged.into_iter().collect();
        keys.sort();
        let records = Self::records(keys);
        let cursor = Cursor { epoch: epoch.clone(), version: version as i64 };
        let status = match mappings::replace_all(&self.pool, backend.id, kind, &records, &cursor).await? {
            Some(c) => json!({
                "status": "resynced", "backend": backend.prefix_key, "epoch": epoch, "version": version,
                "received": c.received, "created": c.created, "updated": c.updated, "deactivated": c.deactivated,
            }),
            // A concurrent long-poll already stored a newer position of the same history.
            None => json!({"status": "ok", "backend": backend.prefix_key, "note": "newer cursor already stored"}),
        };
        tracing::info!(backend = %backend.prefix_key, entity, result = %status, "resync finished");
        Ok(status)
    }

    /// One long-poll round from `cursor`.
    pub async fn poll_once(&self, backend: &Backend, task: Task, cursor: &Cursor) -> Result<PollOutcome, SyncError> {
        let since = u64::try_from(cursor.version).unwrap_or(0);
        let (version, has_more, changes) = match self.changes(backend, task, &cursor.epoch, since, self.wait).await? {
            ChangesPage::Reset { reason } => return Ok(PollOutcome::Reset(reason)),
            ChangesPage::Delta { version, has_more, changes, .. } => (version, has_more, changes),
        };
        if changes.is_empty() && version == since {
            return Ok(PollOutcome::Idle);
        }
        let kind = task.kind();
        let (mut upserts, mut deletes) = (Vec::new(), Vec::new());
        for c in changes {
            // The backend sends only the latest change per key, so a key appears once per page.
            let key = normalize_key(kind, &c.key).map_err(|m| task.err(m))?;
            match c.op {
                Op::Upsert => upserts.push(key),
                Op::Delete => deletes.push(key),
            }
        }
        let upserts = Self::records(upserts);
        let to = Cursor { epoch: cursor.epoch.clone(), version: version as i64 };
        match mappings::apply_delta(&self.pool, backend.id, kind, cursor, &upserts, &deletes, &to).await? {
            Some(counts) => Ok(PollOutcome::Applied { counts, to, has_more }),
            None => Ok(PollOutcome::Stale),
        }
    }

    /// Safety-net check of one stream: resync when there is no cursor, the epoch changed, the cursor is ahead
    /// of the backend, or (cursor at the backend's head) the local count differs from the backend digest.
    pub async fn check(&self, backend: &Backend, task: Task) -> Result<Value, SyncError> {
        let kind = task.kind();
        let Some(cursor) = mappings::get_cursor(&self.pool, backend.id, kind).await? else {
            return self.resync(backend, task).await;
        };
        let info = self.get(backend, INFO, &[], task).await?;
        let (epoch, head) = parse_info(&info, task.entity()).map_err(|m| task.err(m))?;
        if epoch != cursor.epoch || cursor.version > head as i64 {
            return self.resync(backend, task).await;
        }
        if cursor.version < head as i64 {
            // The long-poll worker is catching up; nothing to compare yet.
            return Ok(
                json!({"status": "behind", "backend": backend.prefix_key, "version": cursor.version, "head": head}),
            );
        }
        let digest = self.get(backend, &format!("internal/digest/{}", task.entity()), &[], task).await?;
        let same_point = string(&digest, "epoch") == Some(cursor.epoch.as_str())
            && uint(&digest, "version") == Some(cursor.version as u64);
        if same_point {
            let remote = uint(&digest, "count").unwrap_or(0) as i64;
            let local = mappings::active_count(&self.pool, backend.id, kind).await?;
            if remote != local {
                tracing::warn!(backend = %backend.prefix_key, entity = task.entity(), remote, local, "count drift, resyncing");
                return self.resync(backend, task).await;
            }
        }
        Ok(json!({"status": "ok", "backend": backend.prefix_key, "version": cursor.version}))
    }

    /// Every active backend, one failure does not stop the others. `force` resyncs every stream;
    /// otherwise each stream is only checked (see [`Syncer::check`]).
    pub async fn sync_all(&self, task: Task, force: bool) -> Result<Value, sqlx::Error> {
        let mut counts: Map<String, Value> = Map::new();
        let mut entries = Vec::new();
        let backends = backend_db::active_backends(&self.pool).await?;
        for backend in &backends {
            let outcome = if force { self.resync(backend, task).await } else { self.check(backend, task).await };
            let entry = outcome.unwrap_or_else(|e| {
                tracing::error!(backend = %backend.prefix_key, entity = task.entity(), "sync failed: {e}");
                json!({"status": "failed", "backend": backend.prefix_key, "error": e.to_string()})
            });
            let status = entry.get("status").and_then(Value::as_str).unwrap_or("ok").to_string();
            let n = counts.get(&status).and_then(Value::as_u64).unwrap_or(0);
            counts.insert(status, json!(n + 1));
            entries.push(entry);
        }
        counts.insert("total".into(), json!(backends.len()));
        counts.insert("backends".into(), Value::Array(entries));
        Ok(Value::Object(counts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syncer(tokens_dir: Option<PathBuf>, shared_token: Option<&str>) -> Syncer {
        Syncer {
            pool: PgPool::connect_lazy("postgres://localhost/unused").unwrap(),
            http: reqwest::Client::new(),
            base_url: String::new(),
            host_header: String::new(),
            tokens_dir,
            shared_token: shared_token.map(str::to_string),
            wait: 0,
        }
    }

    fn backend(prefix_key: &str) -> Backend {
        Backend {
            id: 1,
            prefix_key: prefix_key.into(),
            name: prefix_key.into(),
            is_active: true,
            computer_sync_version: 0,
        }
    }

    #[tokio::test]
    async fn each_backend_gets_its_own_token() {
        let dir = std::env::temp_dir().join(format!("sync-token-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("dept_a"), "token-a\n").unwrap();
        std::fs::write(dir.join("dept_b"), "token-b").unwrap();
        std::fs::write(dir.join("dept_c"), "  \n").unwrap();

        let s = syncer(Some(dir.clone()), Some("shared"));
        assert_eq!(s.token_for(&backend("dept_a")).await.as_deref(), Some("token-a"));
        assert_eq!(s.token_for(&backend("dept_b")).await.as_deref(), Some("token-b"));
        // An empty or missing file falls back to the shared token, if any.
        assert_eq!(s.token_for(&backend("dept_c")).await.as_deref(), Some("shared"));
        assert_eq!(s.token_for(&backend("dept_x")).await.as_deref(), Some("shared"));
        assert_eq!(syncer(Some(dir.clone()), None).token_for(&backend("dept_x")).await, None);
        assert_eq!(syncer(None, Some("shared")).token_for(&backend("dept_a")).await.as_deref(), Some("shared"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn snapshot_page() {
        let p = parse_snapshot(&obj(json!({
            "backend_id": "dept_a", "entity_type": "agents", "epoch": "e1", "head_version": 3,
            "items": [{"key": "k1", "version": 1, "state": "active", "data": {}}],
            "next_after": "k1"
        })))
        .unwrap();
        assert_eq!(
            p,
            SnapshotPage {
                epoch: "e1".into(),
                head_version: 3,
                keys: vec!["k1".into()],
                next_after: Some("k1".into())
            }
        );
        let last =
            parse_snapshot(&obj(json!({"epoch": "e1", "head_version": 0, "items": [], "next_after": null}))).unwrap();
        assert_eq!(last.next_after, None);
        assert!(parse_snapshot(&obj(json!({"epoch": "e1", "head_version": -1, "items": []}))).is_err());
        assert!(parse_snapshot(&obj(json!({"epoch": "e1", "head_version": 1, "items": [{}]}))).is_err());
    }

    #[test]
    fn changes_page() {
        let d = parse_changes(&obj(json!({
            "epoch": "e1", "mode": "delta", "version": 3, "head_version": 3, "has_more": false,
            "oldest_retained_version": 1,
            "changes": [{"version": 3, "op": "delete", "key": "k"}, {"version": 2, "op": "upsert", "key": "j", "state": "active", "data": {}}]
        })))
        .unwrap();
        assert_eq!(
            d,
            ChangesPage::Delta {
                epoch: "e1".into(),
                version: 3,
                has_more: false,
                changes: vec![Change { op: Op::Delete, key: "k".into() }, Change { op: Op::Upsert, key: "j".into() }],
            }
        );
        assert_eq!(
            parse_changes(&obj(json!({"mode": "reset", "reason": "epoch_changed", "epoch": "e2", "head_version": 5})))
                .unwrap(),
            ChangesPage::Reset { reason: "epoch_changed".into() }
        );
        assert!(parse_changes(&obj(
            json!({"mode": "delta", "epoch": "e", "version": 1, "changes": [{"op": "x", "key": "k"}]})
        ))
        .is_err());
        assert!(parse_changes(&obj(json!({"mode": "other"}))).is_err());
    }

    #[test]
    fn info() {
        let info = obj(json!({"backend_id": "dept_a", "entities": {"users": {"version": 2, "epoch": "e"}}}));
        assert_eq!(parse_info(&info, "users").unwrap(), ("e".to_string(), 2));
        assert!(parse_info(&info, "agents").is_err());
    }

    #[test]
    fn keys_are_normalized() {
        assert_eq!(
            normalize_key(Kind::Agents, " BBBBBBBB-1111-4000-8000-000000000001 ").unwrap(),
            "bbbbbbbb-1111-4000-8000-000000000001"
        );
        assert!(normalize_key(Kind::Agents, "HC-1").is_err());
        assert_eq!(normalize_key(Kind::Users, "ENTRA:X:Y").unwrap(), "entra:x:y");
        assert!(normalize_key(Kind::Users, "alice").is_err());
    }
}
