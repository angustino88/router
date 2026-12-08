//! Shared application state handed to every HTTP handler.

use std::sync::Arc;

use sqlx::PgPool;

use crate::{admin::AdminAccount, jobs::Runner, nginx::NginxMaps, routing::aad::Aad};

pub struct AppState {
    pub pool: PgPool,
    /// Azure AD ID-token validation (cached JWKS).
    pub aad: Aad,
    /// `None` when ADMIN_USERNAME / ADMIN_PASSWORD are not set: the admin API answers 503.
    pub admin: Option<AdminAccount>,
    /// Background job runner (sync, nginx map).
    pub runner: Arc<Runner>,
    /// Nginx map files shared with the nginx container.
    pub maps: Arc<NginxMaps>,
    /// `SYNC_ENABLED`: whether the scheduler starts jobs on its own.
    pub scheduler_enabled: bool,
}
