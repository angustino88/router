//! Per-backend sync token files, and the short list of freshly created token hashes shown on the admin page.
//!
//! The token of a backend is the file `<ROUTING_SYNC_TOKENS_DIR>/<prefix_key>`; the backend keeps only its
//! SHA-256 in `ROUTING_SYNC_STATIC_TOKEN_HASHES`. When the admin page creates a token, the hash is kept in
//! memory for [`SHOW_FOR`] so the page can show it (after a reload too); it is never stored anywhere else.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{bail, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

/// Default folder of the token files for the CLI, relative to the current directory (as in the compose files).
pub const DEFAULT_DIR: &str = "secrets/sync-tokens";

/// How long the admin page shows the hash of a token it created.
pub const SHOW_FOR: Duration = Duration::from_secs(120);

/// 32 random bytes from the operating system, URL-safe base64 without padding (43 characters).
pub fn new_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no random source: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Lowercase hex SHA-256 of the token, the form listed in the backend's ROUTING_SYNC_STATIC_TOKEN_HASHES.
pub fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Writes `token` to `path` through a temporary file and a rename, so the service never reads half a token.
/// The file is readable by its owner only (0400 on Unix).
pub fn write_file(path: &Path, token: &str, force: bool) -> Result<()> {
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

/// Hash of a token created on the admin page, while it is still shown.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NewTokenHash {
    pub prefix_key: String,
    /// Backend name at creation time.
    pub name: String,
    /// SHA-256 (hex) to add to the backend's ROUTING_SYNC_STATIC_TOKEN_HASHES.
    pub sha256: String,
    /// Seconds before the admin page stops showing it.
    pub expires_in: u64,
}

struct Shown {
    prefix_key: String,
    name: String,
    sha256: String,
    until: Instant,
}

/// Why the admin page could not create a token.
#[derive(Debug)]
pub enum CreateError {
    /// ROUTING_SYNC_TOKENS_DIR is not set: the sync would not read the file anyway.
    NotConfigured,
    /// The backend already has a token file (rotation stays a CLI task, see `router sync-token create --force`).
    Exists,
    Failed(String),
}

impl std::fmt::Display for CreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => f.write_str("ROUTING_SYNC_TOKENS_DIR is not set, so the Router cannot store sync tokens."),
            Self::Exists => f.write_str(
                "This backend already has a sync token. To replace it use `router sync-token create <prefix_key> --force`.",
            ),
            Self::Failed(e) => write!(f, "Could not write the sync token file: {e}"),
        }
    }
}

/// Token folder of the running service (the one the sync reads) and the hashes currently shown.
pub struct SyncTokens {
    dir: Option<PathBuf>,
    shown: Mutex<Vec<Shown>>,
}

impl SyncTokens {
    pub fn new(dir: Option<PathBuf>) -> SyncTokens {
        SyncTokens { dir, shown: Mutex::new(Vec::new()) }
    }

    pub fn enabled(&self) -> bool {
        self.dir.is_some()
    }

    /// Whether `<dir>/<prefix_key>` exists. `true` when no folder is configured (nothing to offer then).
    pub fn has_token(&self, prefix_key: &str) -> bool {
        self.dir.as_ref().is_none_or(|d| d.join(prefix_key).exists())
    }

    /// Generates the token of a backend that has none, writes its file and keeps its hash shown for [`SHOW_FOR`].
    pub fn create(&self, prefix_key: &str, name: &str) -> Result<NewTokenHash, CreateError> {
        let dir = self.dir.as_ref().ok_or(CreateError::NotConfigured)?;
        // Held for the whole creation, so two clicks at once cannot both pass the `exists` check.
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let path = dir.join(prefix_key);
        if path.exists() {
            return Err(CreateError::Exists);
        }
        let token = new_token().map_err(|e| CreateError::Failed(e.to_string()))?;
        std::fs::create_dir_all(dir)
            .map_err(|e| CreateError::Failed(format!("cannot create {}: {e}", dir.display())))?;
        write_file(&path, &token, false).map_err(|e| CreateError::Failed(e.to_string()))?;
        let sha256 = token_hash(&token);
        shown.retain(|s| s.prefix_key != prefix_key);
        shown.push(Shown {
            prefix_key: prefix_key.to_string(),
            name: name.to_string(),
            sha256: sha256.clone(),
            until: Instant::now() + SHOW_FOR,
        });
        Ok(NewTokenHash {
            prefix_key: prefix_key.to_string(),
            name: name.to_string(),
            sha256,
            expires_in: SHOW_FOR.as_secs(),
        })
    }

    /// Hashes still shown, oldest first. Expired ones are dropped from memory here.
    pub fn shown(&self) -> Vec<NewTokenHash> {
        let now = Instant::now();
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        shown.retain(|s| s.until > now);
        shown
            .iter()
            .map(|s| NewTokenHash {
                prefix_key: s.prefix_key.clone(),
                name: s.name.clone(),
                sha256: s.sha256.clone(),
                expires_in: (s.until - now).as_secs().max(1),
            })
            .collect()
    }

    /// Stops showing the hash of a deleted backend.
    pub fn forget(&self, prefix_key: &str) {
        self.shown.lock().unwrap_or_else(|e| e.into_inner()).retain(|s| s.prefix_key != prefix_key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("router-token-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn tokens_are_random_and_url_safe() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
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
        let dir = temp_dir("force");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("abc");
        write_file(&path, "one", false).unwrap();
        assert!(write_file(&path, "two", false).is_err());
        write_file(&path, "two", true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions()) & 0o777,
            0o400
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn created_token_is_written_and_its_hash_shown() {
        let dir = temp_dir("create");
        let tokens = SyncTokens::new(Some(dir.clone()));
        assert!(!tokens.has_token("k1"));
        let a = tokens.create("k1", "One").unwrap();
        let b = tokens.create("k2", "Two").unwrap();
        let written = std::fs::read_to_string(dir.join("k1")).unwrap();
        assert_eq!(a.sha256, token_hash(&written));
        assert!(tokens.has_token("k1"));
        assert!(matches!(tokens.create("k1", "One"), Err(CreateError::Exists)));

        let shown = tokens.shown();
        assert_eq!(shown.iter().map(|s| s.prefix_key.as_str()).collect::<Vec<_>>(), ["k1", "k2"]);
        assert_eq!(shown[1].sha256, b.sha256);
        assert!(shown.iter().all(|s| s.expires_in > 0 && s.expires_in <= SHOW_FOR.as_secs()));

        tokens.forget("k1");
        assert_eq!(tokens.shown().len(), 1);
        tokens.shown.lock().unwrap()[0].until = Instant::now();
        assert!(tokens.shown().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_is_created_without_a_folder() {
        let tokens = SyncTokens::new(None);
        assert!(!tokens.enabled());
        assert!(tokens.has_token("k1"));
        assert!(matches!(tokens.create("k1", "One"), Err(CreateError::NotConfigured)));
    }
}
