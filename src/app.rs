//! `serve`: wires everything together and runs the HTTP server and the scheduler until SIGTERM.

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::{
    admin::AdminAccount,
    db, http,
    jobs::{self, sync::Syncer, Runner},
    nginx::NginxMaps,
    routing::aad::Aad,
    settings::Settings,
    state::AppState,
    sync_tokens::SyncTokens,
};

pub async fn serve(s: Settings, pool: PgPool) -> Result<()> {
    let (Some(audience), Some(jwks_url)) = (s.aad_audience.clone(), s.aad_jwks_url.clone()) else {
        bail!("AAD_AUDIENCE and AAD_JWKS_URL must be set in .env (see .env.example)");
    };
    if s.auto_migrate {
        db::migrate(&pool).await?;
    }
    jobs::init(&pool, &s).await?;

    let maps = Arc::new(NginxMaps::new(&s.nginx_map_file, &s.nginx_admin_dir));
    // Write the generated map once at start-up so nginx has a current file even before the first schedule.
    match jobs::render_nginx_map(&pool, &maps).await {
        Ok(v) => tracing::info!(result = %v, "nginx map generated"),
        Err(e) => tracing::warn!("nginx map not generated at start-up: {e}"),
    }

    let aad = Aad::new(outbound_client(&s)?, jwks_url, &audience, s.aad_jwks_cache_ttl);
    let syncer = Arc::new(Syncer::new(pool.clone(), &s)?);
    let runner = Arc::new(Runner::new(pool.clone(), syncer.clone(), maps.clone()));
    let admin = match (&s.admin_username, &s.admin_password) {
        (Some(u), Some(p)) => Some(AdminAccount { username: u.clone(), password: p.clone() }),
        _ => {
            tracing::warn!("ADMIN_USERNAME / ADMIN_PASSWORD not set: admin page and admin API are disabled");
            None
        }
    };
    let state = Arc::new(AppState {
        pool: pool.clone(),
        aad,
        admin,
        runner: runner.clone(),
        maps,
        scheduler_enabled: s.sync_enabled,
        sync_tokens: SyncTokens::new(s.routing_sync_tokens_dir.as_ref().map(PathBuf::from)),
    });

    let cancel = CancellationToken::new();
    let mut handles = Vec::new();
    if s.sync_enabled {
        handles.push(tokio::spawn(jobs::run_scheduler(pool.clone(), runner, cancel.clone())));
        // Continuous routing sync: one long-poll loop per (active backend, stream).
        handles.push(tokio::spawn(jobs::stream::run_streams(pool.clone(), syncer, cancel.clone())));
    } else {
        tracing::info!(
            "scheduler and stream sync disabled (SYNC_ENABLED=false); jobs can still be run from the admin page"
        );
    }

    let listener =
        tokio::net::TcpListener::bind(&s.listen_addr).await.with_context(|| format!("bind {}", s.listen_addr))?;
    tracing::info!(addr = %s.listen_addr, "router listening");

    let shutdown = cancel.clone();
    axum::serve(listener, http::router(state))
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            shutdown.cancel();
        })
        .await?;

    cancel.cancel();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(10), h).await;
    }
    pool.close().await;
    tracing::info!("stopped");
    Ok(())
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    tracing::info!("shutdown requested");
}

/// Client for Microsoft endpoints. Honours HTTP(S)_PROXY like Python `requests`, and trusts the
/// system CA bundle (where the Docker image installs the company CAs named in CA_CERTIFICATES) in addition to
/// the built-in roots.
fn outbound_client(s: &Settings) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder().timeout(Duration::from_secs(10)).connect_timeout(Duration::from_secs(5));
    if let Some(path) = &s.ca_bundle {
        let pem = std::fs::read(path).with_context(|| format!("read CA bundle {path}"))?;
        let certs = reqwest::Certificate::from_pem_bundle(&pem).with_context(|| format!("parse CA bundle {path}"))?;
        tracing::info!(path, certs = certs.len(), "extra CA certificates loaded");
        for c in certs {
            b = b.add_root_certificate(c);
        }
    }
    Ok(b.build()?)
}
