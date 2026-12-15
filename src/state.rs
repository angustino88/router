//! State shared by the HTTP handlers.

use std::sync::Arc;

use sqlx::PgPool;

use crate::{
    admin::AdminAccount,
    jobs::{leader::Leadership, Runner},
    nginx::NginxMaps,
    routing::aad::Aad,
};

pub struct AppState {
    pub pool: PgPool,
    pub aad: Aad,
    /// `None` when ADMIN_USERNAME / ADMIN_PASSWORD are not set: the admin page and API answer 503.
    pub admin: Option<AdminAccount>,
    pub runner: Arc<Runner>,
    pub maps: Arc<NginxMaps>,
    /// `SYNC_ENABLED`: the scheduler and the stream sync run (on the leader replica).
    pub sync_enabled: bool,
    /// `ROUTING_USER_BACKEND_CHOICE`: users claimed by several backends may choose one.
    pub user_backend_choice: bool,
    /// `SYNC_ALLOW_INSECURE_UPSTREAM`: the sync credential may be sent to `http://` backends.
    pub sync_allow_insecure_upstream: bool,
    /// Whether this replica currently holds the sync leadership.
    pub leadership: Arc<Leadership>,
}
