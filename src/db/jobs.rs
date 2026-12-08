//! Schedules (`rust_periodic_task`, replaces django_celery_beat) and run history
//! (`rust_task_run`, replaces the Celery result backend).

use serde::Serialize;
use serde_json::{json, Value};
use sqlx::PgPool;

use super::ts;

// ------------------------------------------------------------------ schedules (Celery beat)
#[derive(Debug, Clone, Serialize)]
pub struct Schedule {
    pub name: String,
    pub enabled: bool,
    pub interval_secs: i32,
    pub last_run_at: Option<String>,
    pub updated_at: String,
}

pub async fn list_schedules(pool: &PgPool) -> Result<Vec<Schedule>, sqlx::Error> {
    let rows: Vec<(String, bool, i32, Option<String>, String)> = sqlx::query_as(&format!(
        "SELECT name, enabled, interval_secs, {}, {} FROM rust_periodic_task ORDER BY name",
        ts("last_run_at"),
        ts("updated_at")
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(name, enabled, interval_secs, last_run_at, updated_at)| Schedule {
            name,
            enabled,
            interval_secs,
            last_run_at,
            updated_at,
        })
        .collect())
}

pub async fn update_schedule(
    pool: &PgPool,
    name: &str,
    enabled: Option<bool>,
    interval_secs: Option<i32>,
) -> Result<bool, sqlx::Error> {
    let r = sqlx::query(
        "UPDATE rust_periodic_task
            SET enabled = COALESCE($2, enabled), interval_secs = COALESCE($3, interval_secs), updated_at = now()
          WHERE name = $1",
    )
    .bind(name)
    .bind(enabled)
    .bind(interval_secs)
    .execute(pool)
    .await?;
    Ok(r.rows_affected() > 0)
}

const DUE: &str =
    "enabled AND (last_run_at IS NULL OR last_run_at <= now() - make_interval(secs => interval_secs::double precision))";

pub async fn due_schedules(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(&format!("SELECT name FROM rust_periodic_task WHERE {DUE} ORDER BY name")).fetch_all(pool).await
}

/// Atomically marks a due schedule as started. Only one caller (even across replicas) gets `true`.
pub async fn claim_schedule(pool: &PgPool, name: &str) -> Result<bool, sqlx::Error> {
    let r = sqlx::query(&format!("UPDATE rust_periodic_task SET last_run_at = now() WHERE name = $1 AND {DUE}"))
        .bind(name)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// Creates missing schedule rows. The interval comes from the old `django_celery_beat` table when it
/// exists (so the Celery beat settings carry over), otherwise from `default_secs`.
pub async fn seed_schedule(
    pool: &PgPool,
    name: &str,
    celery_task: Option<&str>,
    default_secs: i32,
) -> Result<(), sqlx::Error> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM rust_periodic_task WHERE name = $1)")
        .bind(name)
        .fetch_one(pool)
        .await?;
    if exists {
        return Ok(());
    }
    let from_celery = match celery_task {
        Some(t) => celery_beat_interval(pool, t).await,
        None => None,
    };
    let (enabled, secs, source) = match from_celery {
        Some((enabled, secs)) => (enabled, secs, "django_celery_beat"),
        None => (true, default_secs.max(1), "default"),
    };
    sqlx::query(
        "INSERT INTO rust_periodic_task (name, enabled, interval_secs) VALUES ($1, $2, $3) ON CONFLICT (name) DO NOTHING",
    )
    .bind(name)
    .bind(enabled)
    .bind(secs)
    .execute(pool)
    .await?;
    tracing::info!(name, enabled, interval_secs = secs, source, "schedule created");
    Ok(())
}

/// Best effort: interval schedules only (crontab schedules cannot be mapped to an interval).
async fn celery_beat_interval(pool: &PgPool, celery_task: &str) -> Option<(bool, i32)> {
    let has_table: bool = sqlx::query_scalar("SELECT to_regclass('django_celery_beat_periodictask') IS NOT NULL")
        .fetch_one(pool)
        .await
        .ok()?;
    if !has_table {
        return None;
    }
    let row: Option<(bool, i32, String)> = sqlx::query_as(
        "SELECT pt.enabled, i.every, i.period
           FROM django_celery_beat_periodictask pt
           JOIN django_celery_beat_intervalschedule i ON i.id = pt.interval_id
          WHERE pt.task = $1
          ORDER BY pt.enabled DESC, pt.id
          LIMIT 1",
    )
    .bind(celery_task)
    .fetch_optional(pool)
    .await
    .ok()?;
    let (enabled, every, period) = row?;
    let unit: i64 = match period.as_str() {
        "days" => 86_400,
        "hours" => 3_600,
        "minutes" => 60,
        "seconds" => 1,
        "microseconds" => return Some((enabled, 1)),
        _ => return None,
    };
    let secs = (every as i64 * unit).clamp(1, i32::MAX as i64) as i32;
    Some((enabled, secs))
}

// ------------------------------------------------------------------ task runs (Celery results)
pub async fn insert_run(pool: &PgPool, task: &str, trigger: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("INSERT INTO rust_task_run (task, trigger, status) VALUES ($1, $2, 'running') RETURNING id")
        .bind(task)
        .bind(trigger)
        .fetch_one(pool)
        .await
}

pub async fn finish_run(
    pool: &PgPool,
    id: i64,
    status: &str,
    result: Option<&Value>,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE rust_task_run SET status = $2, finished_at = now(), result = $3::text::jsonb, error = $4 WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(result.map(|v| v.to_string()))
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

/// Keeps the newest `keep` runs of a task.
pub async fn prune_runs(pool: &PgPool, task: &str, keep: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM rust_task_run WHERE task = $1 AND id < (
            SELECT min(id) FROM (SELECT id FROM rust_task_run WHERE task = $1 ORDER BY id DESC LIMIT $2) newest)",
    )
    .bind(task)
    .bind(keep)
    .execute(pool)
    .await?;
    Ok(())
}

/// Runs left as 'running' by a previous process (crash / restart).
pub async fn mark_interrupted_runs(pool: &PgPool) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE rust_task_run SET status = 'failed', finished_at = now(), error = 'interrupted (service restarted)'
          WHERE status = 'running'",
    )
    .execute(pool)
    .await?
    .rows_affected())
}

type RunRow = (i64, String, String, String, String, Option<String>, Option<f64>, Option<String>, Option<String>);

fn run_json(r: RunRow) -> Value {
    let result = r.7.and_then(|t| serde_json::from_str::<Value>(&t).ok());
    json!({
        "id": r.0, "task": r.1, "trigger": r.2, "status": r.3,
        "started_at": r.4, "finished_at": r.5, "duration_ms": r.6.map(|d| d.round() as i64),
        "result": result, "error": r.8,
    })
}

fn run_select() -> String {
    format!(
        "SELECT id, task, trigger, status, {}, {},
                (EXTRACT(EPOCH FROM (finished_at - started_at)) * 1000)::float8,
                result::text, error
           FROM rust_task_run",
        ts("started_at"),
        ts("finished_at")
    )
}

pub async fn list_runs(pool: &PgPool, task: Option<&str>, limit: i64) -> Result<Vec<Value>, sqlx::Error> {
    let rows: Vec<RunRow> =
        sqlx::query_as(&format!("{} WHERE ($1::text IS NULL OR task = $1) ORDER BY id DESC LIMIT $2", run_select()))
            .bind(task)
            .bind(limit)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(run_json).collect())
}

pub async fn last_run(pool: &PgPool, task: &str) -> Result<Option<Value>, sqlx::Error> {
    let row: Option<RunRow> = sqlx::query_as(&format!("{} WHERE task = $1 ORDER BY id DESC LIMIT 1", run_select()))
        .bind(task)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(run_json))
}
