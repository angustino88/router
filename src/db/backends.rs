//! `tenant_backend`: used by the sync jobs, the CLI and the admin API.

use serde::Serialize;
use sqlx::PgPool;
use utoipa::ToSchema;

use super::ts;

#[derive(Debug, Clone)]
pub struct Backend {
    pub id: i64,
    pub prefix_key: String,
    pub name: String,
    pub is_active: bool,
    pub computer_sync_version: i32,
}

type BackendRow = (i64, String, String, bool, i32);

fn backend(r: BackendRow) -> Backend {
    Backend { id: r.0, prefix_key: r.1, name: r.2, is_active: r.3, computer_sync_version: r.4 }
}

const BACKEND_COLS: &str = "id, prefix_key, name, is_active, computer_sync_version";

pub async fn active_backends(pool: &PgPool) -> Result<Vec<Backend>, sqlx::Error> {
    let rows: Vec<BackendRow> =
        sqlx::query_as(&format!("SELECT {BACKEND_COLS} FROM tenant_backend WHERE is_active ORDER BY id"))
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(backend).collect())
}

pub async fn all_backends(pool: &PgPool) -> Result<Vec<Backend>, sqlx::Error> {
    let rows: Vec<BackendRow> =
        sqlx::query_as(&format!("SELECT {BACKEND_COLS} FROM tenant_backend ORDER BY id")).fetch_all(pool).await?;
    Ok(rows.into_iter().map(backend).collect())
}

pub async fn prefix_key_exists(pool: &PgPool, key: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tenant_backend WHERE prefix_key = $1)")
        .bind(key)
        .fetch_one(pool)
        .await
}

pub async fn insert_backend(
    pool: &PgPool,
    prefix_key: &str,
    name: &str,
    is_active: bool,
) -> Result<Backend, sqlx::Error> {
    let row: BackendRow = sqlx::query_as(&format!(
        "INSERT INTO tenant_backend (created, modified, prefix_key, name, is_active, computer_sync_version)
         VALUES (now(), now(), $1, $2, $3, 0)
         RETURNING {BACKEND_COLS}"
    ))
    .bind(prefix_key)
    .bind(name)
    .bind(is_active)
    .fetch_one(pool)
    .await?;
    Ok(backend(row))
}

pub async fn set_backend_active(pool: &PgPool, prefix_key: &str, active: bool) -> Result<bool, sqlx::Error> {
    let r = sqlx::query("UPDATE tenant_backend SET is_active = $2, modified = now() WHERE prefix_key = $1")
        .bind(prefix_key)
        .bind(active)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() > 0)
}

// ---------------------------------------------------------------- admin views

// ------------------------------------------------------------------ backends
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BackendView {
    pub id: i64,
    pub prefix_key: String,
    pub name: String,
    pub is_active: bool,
    pub computer_sync_version: i32,
    /// `scheme://host[:port]` used to generate the nginx map; empty = not in the generated map.
    pub upstream_url: String,
    pub created: String,
    pub modified: String,
    /// Active user / agent mappings synced for this backend.
    pub users_active: i64,
    pub agents_active: i64,
}

type BackendViewRow = (i64, String, String, bool, i32, String, String, String, i64, i64);

fn backend_view(r: BackendViewRow) -> BackendView {
    BackendView {
        id: r.0,
        prefix_key: r.1,
        name: r.2,
        is_active: r.3,
        computer_sync_version: r.4,
        upstream_url: r.5,
        created: r.6,
        modified: r.7,
        users_active: r.8,
        agents_active: r.9,
    }
}

fn backend_select(filter: &str) -> String {
    format!(
        "SELECT b.id, b.prefix_key, b.name, b.is_active, b.computer_sync_version, b.upstream_url, {}, {},
                (SELECT count(*) FROM tenant_usertenantresolver u WHERE u.backend_id = b.id AND u.is_active),
                (SELECT count(*) FROM tenant_agenttenantresolver a WHERE a.backend_id = b.id AND a.is_active)
           FROM tenant_backend b {filter} ORDER BY b.id",
        ts("b.created"),
        ts("b.modified")
    )
}

pub async fn list_views(pool: &PgPool) -> Result<Vec<BackendView>, sqlx::Error> {
    let rows: Vec<BackendViewRow> = sqlx::query_as(&backend_select("")).fetch_all(pool).await?;
    Ok(rows.into_iter().map(backend_view).collect())
}

pub async fn get_view(pool: &PgPool, id: i64) -> Result<Option<BackendView>, sqlx::Error> {
    let row: Option<BackendViewRow> =
        sqlx::query_as(&backend_select("WHERE b.id = $1")).bind(id).fetch_optional(pool).await?;
    Ok(row.map(backend_view))
}

pub async fn create(
    pool: &PgPool,
    prefix_key: &str,
    name: &str,
    is_active: bool,
    version: i32,
    upstream_url: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO tenant_backend (created, modified, prefix_key, name, is_active, computer_sync_version, upstream_url)
         VALUES (now(), now(), $1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(prefix_key)
    .bind(name)
    .bind(is_active)
    .bind(version)
    .bind(upstream_url)
    .fetch_one(pool)
    .await
}

/// Only the fields that are `Some` change (`prefix_key` is read-only, as in the Django admin).
pub async fn update(
    pool: &PgPool,
    id: i64,
    name: Option<&str>,
    is_active: Option<bool>,
    version: Option<i32>,
    upstream_url: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let r = sqlx::query(
        "UPDATE tenant_backend
            SET name = COALESCE($2, name),
                is_active = COALESCE($3, is_active),
                computer_sync_version = COALESCE($4, computer_sync_version),
                upstream_url = COALESCE($5, upstream_url),
                modified = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(name)
    .bind(is_active)
    .bind(version)
    .bind(upstream_url)
    .execute(pool)
    .await?;
    Ok(r.rows_affected() > 0)
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub struct DeleteCounts {
    pub backend: u64,
    pub users: u64,
    pub agents: u64,
}

/// Deletes the backend and its user/agent mappings (Django `on_delete=CASCADE`).
pub async fn delete(pool: &PgPool, id: i64) -> Result<DeleteCounts, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let users = sqlx::query("DELETE FROM tenant_usertenantresolver WHERE backend_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let agents = sqlx::query("DELETE FROM tenant_agenttenantresolver WHERE backend_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let backend =
        sqlx::query("DELETE FROM tenant_backend WHERE id = $1").bind(id).execute(&mut *tx).await?.rows_affected();
    if backend == 0 {
        tx.rollback().await?;
        return Ok(DeleteCounts { backend: 0, users: 0, agents: 0 });
    }
    tx.commit().await?;
    Ok(DeleteCounts { backend, users, agents })
}

/// `(prefix_key, upstream_url)` of active backends that have a URL: the content of the generated nginx map.
pub async fn routed_backends(pool: &PgPool) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT prefix_key, upstream_url FROM tenant_backend WHERE is_active AND upstream_url <> '' ORDER BY prefix_key")
        .fetch_all(pool)
        .await
}

pub async fn backend_prefix_key(pool: &PgPool, id: i64) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT prefix_key FROM tenant_backend WHERE id = $1").bind(id).fetch_optional(pool).await
}

// ---------------------------------------------------------------- prefix keys

pub const PREFIX_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// `admin.generate_prefix_key`: 10 random characters from [a-z0-9] (OS randomness, unbiased).
pub fn random_prefix_key(len: usize) -> String {
    let mut out = String::with_capacity(len);
    while out.len() < len {
        for b in uuid::Uuid::new_v4().into_bytes() {
            // 252 = 7 * 36: reject the tail so every character is equally likely.
            if b < 252 && out.len() < len {
                out.push(PREFIX_ALPHABET[(b % 36) as usize] as char);
            }
        }
    }
    out
}

pub fn valid_prefix_key(k: &str) -> bool {
    !k.is_empty() && k.len() <= 100 && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_keys() {
        let k = random_prefix_key(10);
        assert_eq!(k.len(), 10);
        assert!(k.bytes().all(|b| PREFIX_ALPHABET.contains(&b)));
        assert_ne!(random_prefix_key(10), random_prefix_key(10));
        assert!(valid_prefix_key("j5eja55urq"));
        assert!(!valid_prefix_key("a/b"));
        assert!(!valid_prefix_key(""));
    }
}
