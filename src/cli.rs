//! Maintenance commands (run inside the container with `docker compose -f docker-compose.dev.yml exec router router ...`),
//! and the `sync-token` helper, which needs no database.

use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::Subcommand;
use sqlx::PgPool;

use crate::{
    db::backends::{self as backend_db, random_prefix_key, valid_prefix_key},
    jobs::sync::{Syncer, Task},
    settings::Settings,
    sync_tokens,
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

fn tokens_dir(dir: Option<PathBuf>) -> PathBuf {
    dir.or_else(|| std::env::var_os("ROUTING_SYNC_TOKENS_DIR").filter(|v| !v.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(sync_tokens::DEFAULT_DIR))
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
            let token = sync_tokens::new_token()?;
            sync_tokens::write_file(&path, &token, force)?;
            println!("token written to {}", path.display());
            println!("sha256 (backend ROUTING_SYNC_STATIC_TOKEN_HASHES): {}", sync_tokens::token_hash(&token));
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
            println!("{}", sync_tokens::token_hash(token));
        }
    }
    Ok(())
}
