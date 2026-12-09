//! Maintenance commands (run inside the container with `docker compose -f docker-compose.dev.yml exec tenant_resolver tenant-resolver ...`),
//! and the `sync-token` helper, which needs no database.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{bail, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use clap::Subcommand;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::{
    db::backends::{self as backend_db, random_prefix_key, valid_prefix_key},
    jobs::sync::{Syncer, Task},
    settings::Settings,
};

#[derive(Subcommand)]
pub enum BackendCmd {
    /// List all backends.
    List,
    /// Create a backend. Without --prefix-key a random 10-character key is generated (like the admin).
    Add {
        #[arg(long)]
        name: String,
        #[arg(long)]
        prefix_key: Option<String>,
        #[arg(long)]
        inactive: bool,
    },
    /// Mark a backend active.
    Activate { prefix_key: String },
    /// Mark a backend inactive.
    Deactivate { prefix_key: String },
}

/// Full resync (snapshot + replay) of one stream on every active backend, then prints the result.
pub async fn sync_once(pool: PgPool, s: &Settings, task: Task) -> Result<()> {
    let result = Syncer::new(pool, s)?.sync_all(task, true).await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

pub async fn backend(pool: &PgPool, cmd: BackendCmd) -> Result<()> {
    match cmd {
        BackendCmd::List => {
            println!("{:<6} {:<14} {:<8} {:<8} name", "id", "prefix_key", "active", "version");
            for b in backend_db::all_backends(pool).await? {
                println!(
                    "{:<6} {:<14} {:<8} {:<8} {}",
                    b.id, b.prefix_key, b.is_active, b.computer_sync_version, b.name
                );
            }
        }
        BackendCmd::Add { name, prefix_key, inactive } => {
            let name = name.trim().to_string();
            if name.is_empty() || name.len() > 255 {
                bail!("--name must be 1..255 characters");
            }
            let key = match prefix_key {
                Some(k) if valid_prefix_key(&k) => k,
                Some(k) => bail!("invalid --prefix-key {k:?} (use letters, digits, '_' or '-')"),
                None => loop {
                    let k = random_prefix_key(10);
                    if !backend_db::prefix_key_exists(pool, &k).await? {
                        break k;
                    }
                },
            };
            let b = backend_db::insert_backend(pool, &key, &name, !inactive).await?;
            println!(
                "created backend id={} prefix_key={} name={:?} active={}",
                b.id, b.prefix_key, b.name, b.is_active
            );
            println!("set its URL on the admin page, or add it to deploy/nginx/.../tenants/backends.map");
        }
        BackendCmd::Activate { prefix_key } => set_active(pool, &prefix_key, true).await?,
        BackendCmd::Deactivate { prefix_key } => set_active(pool, &prefix_key, false).await?,
    }
    Ok(())
}

async fn set_active(pool: &PgPool, prefix_key: &str, active: bool) -> Result<()> {
    if !backend_db::set_backend_active(pool, prefix_key, active).await? {
        bail!("no backend with prefix_key {prefix_key:?}");
    }
    println!("backend {prefix_key} is now {}", if active { "active" } else { "inactive" });
    Ok(())
}

// ------------------------------------------------------------------ sync tokens

/// Default folder of the per-backend token files, relative to the current directory (as in the compose files).
const DEFAULT_TOKENS_DIR: &str = "secrets/sync-tokens";

#[derive(Subcommand)]
pub enum SyncTokenCmd {
    /// Generate the sync token of one backend and write it to <dir>/<PREFIX_KEY>, the file the service reads
    /// (ROUTING_SYNC_TOKENS_DIR). Prints the SHA-256 to put in that backend's ROUTING_SYNC_STATIC_TOKEN_HASHES.
    Create {
        /// The backend's prefix_key (shown on the admin page).
        prefix_key: String,
        /// Folder of the token files [default: $ROUTING_SYNC_TOKENS_DIR, else secrets/sync-tokens]
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Replace an existing token (rotation: add the new hash on the backend first).
        #[arg(long)]
        force: bool,
    },
    /// Print the SHA-256 of an existing token file <dir>/<PREFIX_KEY>, as the backend expects it.
    Hash {
        prefix_key: String,
        /// Folder of the token files [default: $ROUTING_SYNC_TOKENS_DIR, else secrets/sync-tokens]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

/// 32 random bytes from the operating system, URL-safe base64 without padding (43 characters).
pub fn new_sync_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no random source: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Lowercase hex SHA-256 of the token, the form listed in the backend's ROUTING_SYNC_STATIC_TOKEN_HASHES.
pub fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn tokens_dir(dir: Option<PathBuf>) -> PathBuf {
    dir.or_else(|| std::env::var_os("ROUTING_SYNC_TOKENS_DIR").filter(|v| !v.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_TOKENS_DIR))
}

/// Writes `token` to `path` through a temporary file and a rename, so the service never reads half a token.
/// The file is readable by its owner only (0400 on Unix).
fn write_token_file(path: &Path, token: &str, force: bool) -> Result<()> {
    if !force && path.exists() {
        bail!("{} already exists; pass --force to replace it", path.display());
    }
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("token"),
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o400);
    let written = options.open(&tmp).and_then(|mut f| {
        f.write_all(token.as_bytes())?;
        f.sync_all()
    });
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        bail!("cannot write {}: {e}", path.display());
    }
    Ok(())
}

pub fn sync_token(cmd: SyncTokenCmd) -> Result<()> {
    match cmd {
        SyncTokenCmd::Create { prefix_key, dir, force } => {
            if !valid_prefix_key(&prefix_key) {
                bail!("invalid prefix_key {prefix_key:?}: use the backend's prefix_key from the admin page");
            }
            let dir = tokens_dir(dir);
            std::fs::create_dir_all(&dir).map_err(|e| anyhow::anyhow!("cannot create {}: {e}", dir.display()))?;
            let path = dir.join(&prefix_key);
            let token = new_sync_token()?;
            write_token_file(&path, &token, force)?;
            println!("token written to {}", path.display());
            println!("sha256 (backend ROUTING_SYNC_STATIC_TOKEN_HASHES): {}", token_hash(&token));
            eprintln!("The running service reads the file on its next sync request; no restart needed.");
        }
        SyncTokenCmd::Hash { prefix_key, dir } => {
            if !valid_prefix_key(&prefix_key) {
                bail!("invalid prefix_key {prefix_key:?}");
            }
            let path = tokens_dir(dir).join(&prefix_key);
            let text =
                std::fs::read_to_string(&path).map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
            let token = text.trim();
            if token.is_empty() {
                bail!("{} is empty", path.display());
            }
            println!("{}", token_hash(token));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_and_url_safe() {
        let (a, b) = (new_sync_token().unwrap(), new_sync_token().unwrap());
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn hash_is_hex_sha256_of_the_token() {
        assert_eq!(token_hash("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn token_file_is_not_overwritten_without_force() {
        let dir = std::env::temp_dir().join(format!("tenant-resolver-token-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dept_a");
        let _ = std::fs::remove_file(&path);
        write_token_file(&path, "one", false).unwrap();
        assert!(write_token_file(&path, "two", false).is_err());
        write_token_file(&path, "two", true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions()) & 0o777,
            0o400
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
