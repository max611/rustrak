//! Moves a database made by this fork (max611/rustrak) before it took the
//! original project's version of uptime and cron monitors.
//!
//! Until 0.16.4 the fork had its own five migrations. They create tables
//! named like the original's (`monitors`, `uptime_monitors`,
//! `uptime_checks`), and one has the version number of another migration of
//! the original's, so its migrations cannot run on top. Kept out of
//! `migrations/`, which stays identical to the original's: nothing there can
//! collide with a later update.
//!
//! [`set_aside`] runs before the migrations and moves the fork's tables to
//! the `fork_backup` schema. [`carry_over`] runs after them and recreates the
//! monitors, their checks and who they alert. Both do nothing on any other
//! database, and nothing the second time. Nothing is deleted: `fork_backup`
//! can be dropped by hand once the upgrade has proven itself, and this file
//! with it.

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use super::DbPool;
use crate::error::{AppError, AppResult};
use crate::models::monitor::{MonitorConfig, MonitorConfigInput};
use crate::models::schedule::Schedule;
use crate::models::uptime::{
    INTERVALS, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, UptimeConfig, UptimeConfigInput,
};

/// The names tell the fork's migrations from the original's: 20261019000000
/// is a version of both.
const SET_ASIDE: &str = "
CREATE SCHEMA fork_backup;
ALTER TABLE monitor_alert_channels SET SCHEMA fork_backup;
ALTER TABLE check_ins SET SCHEMA fork_backup;
ALTER TABLE monitors SET SCHEMA fork_backup;
ALTER TABLE uptime_monitor_alert_channels SET SCHEMA fork_backup;
ALTER TABLE uptime_incidents SET SCHEMA fork_backup;
ALTER TABLE uptime_monitor_states SET SCHEMA fork_backup;
ALTER TABLE uptime_checks SET SCHEMA fork_backup;
ALTER TABLE uptime_monitors SET SCHEMA fork_backup;
ALTER TABLE project_api_keys SET SCHEMA fork_backup;
ALTER TABLE notifications SET SCHEMA fork_backup;
DELETE FROM _sqlx_migrations WHERE (version, description) IN (
    (20261015120000, 'create monitors'),
    (20261016000000, 'create notifications'),
    (20261018000000, 'create uptime monitors'),
    (20261018120000, 'create project api keys'),
    (20261019000000, 'create monitor alert channels')
);
";

/// A failed probe kept its message only; the original also names the reason.
const CARRY_CHECKS: &str = "
INSERT INTO uptime_checks
    (id, project_id, monitor_id, status, status_reason_type, status_reason,
     duration_ms, trace_id, scheduled_at, created_at)
SELECT c.id, m.project_id, m.id,
       CASE WHEN c.status = 1 THEN 'success' ELSE 'failure' END,
       CASE WHEN c.status = 1 THEN NULL
            WHEN c.error_message ILIKE '%timed out%'
              OR c.error_message ILIKE '%timeout%' THEN 'timeout'
            WHEN c.error_message ILIKE '%connect%' THEN 'connection_error'
            ELSE 'failure' END,
       CASE WHEN c.status = 1 THEN NULL ELSE c.error_message END,
       c.latency_ms, replace(c.id::text, '-', ''), c.checked_at, c.checked_at
FROM fork_backup.uptime_checks c
JOIN uptime_monitors m ON m.id = c.monitor_id
";

/// An outage or a missed check-in is an issue now, and would fire the rules
/// that so far only ever saw errors. Those keep to errors.
const KEEP_RULES_TO_ERRORS: &str = r#"
UPDATE alert_rules
SET conditions = conditions || '{"issue_type": {"include": true, "value": "error"}}'
WHERE conditions->'issue_type' IS NULL
"#;

/// Monitors used to name the channels they alert. Now the project's rules do,
/// so each project gets one for the channels its monitors had. A rule can
/// only single out uptime issues; one for cron monitors takes all but errors.
const CARRY_CHANNELS: &str = r#"
WITH watched AS (
    SELECT m.project_id, c.integration_id, FALSE AS cron
    FROM fork_backup.uptime_monitor_alert_channels c
    JOIN fork_backup.uptime_monitors m ON m.id = c.monitor_id
    UNION
    SELECT m.project_id, c.integration_id, TRUE
    FROM fork_backup.monitor_alert_channels c
    JOIN fork_backup.monitors m ON m.id = c.monitor_id
), rules AS (
    INSERT INTO alert_rules (project_id, name, alert_types, conditions, cooldown_minutes)
    SELECT project_id,
           'Down and recovered',
           '["new_issue", "regression", "resolved"]'::jsonb,
           CASE WHEN bool_or(cron)
                THEN '{"issue_type": {"include": false, "value": "error"}}'::jsonb
                ELSE '{"issue_type": {"include": true, "value": "uptime_domain_failure"}}'::jsonb
           END,
           0
    FROM watched
    GROUP BY project_id
    RETURNING id, project_id
)
INSERT INTO alert_rule_channels (alert_rule_id, integration_id)
SELECT DISTINCT r.id, w.integration_id
FROM rules r
JOIN watched w ON w.project_id = r.project_id
"#;

/// The body the fork's chat channels were given says the same for an outage
/// and for its end, which used to be a message of its own. A body anyone has
/// changed stays as it is.
const PLAIN_BODY: &str =
    r#"{"content":"**{{ issue.title }}** ({{ issue.short_id }})\n{{ issue_url }}"}"#;
const BODY_WITH_RECOVERY: &str = r#"{"content":"{% if alert_type == 'resolved' %}Resolved: {% endif %}**{{ issue.title }}** ({{ issue.short_id }})\n{{ issue_url }}"}"#;

/// The fork deleted transactions after 30 days and uptime checks after 90 on
/// its own; the original keeps everything until told otherwise. Errors get 90
/// days, not the fork's 30: with the last error, the original also deletes
/// the issue.
const KEEP_DELETING_OLD_DATA: &str = r#"
INSERT INTO scheduled_jobs (key, settings)
VALUES ('storage_cleanup',
        '{"defaults": {"events_days": 90, "transactions_days": 30, "uptime_days": 90, "crons_days": 90}}')
ON CONFLICT (key) DO NOTHING
"#;

pub(super) async fn set_aside(pool: &DbPool) -> Result<(), sqlx::Error> {
    let migrated: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(pool)
        .await?;
    if !migrated {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let forked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations \
         WHERE version = 20261018000000 AND description = 'create uptime monitors')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !forked {
        return Ok(());
    }
    log::info!("Moving the fork's own tables to the fork_backup schema");
    sqlx::raw_sql(SET_ASIDE).execute(&mut *tx).await?;
    tx.commit().await
}

pub(super) async fn carry_over(pool: &DbPool) -> Result<(), sqlx::Error> {
    let waiting: bool = sqlx::query_scalar(
        "SELECT to_regclass('fork_backup.uptime_monitors') IS NOT NULL \
            AND to_regclass('fork_backup.carried_over') IS NULL",
    )
    .fetch_one(pool)
    .await?;
    if !waiting {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let uptime = carry_uptime_monitors(&mut tx).await?;
    let crons = carry_cron_monitors(&mut tx).await?;
    for statement in [
        CARRY_CHECKS,
        KEEP_RULES_TO_ERRORS,
        CARRY_CHANNELS,
        KEEP_DELETING_OLD_DATA,
        "CREATE TABLE fork_backup.carried_over AS SELECT now() AS at",
    ] {
        sqlx::query(statement).execute(&mut *tx).await?;
    }
    sqlx::query(
        "UPDATE alert_integrations \
         SET credentials = jsonb_set(credentials, '{template}', to_jsonb($2::text)) \
         WHERE provider_type = 'custom_webhook' AND credentials->>'template' = $1",
    )
    .bind(PLAIN_BODY)
    .bind(BODY_WITH_RECOVERY)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    log::info!("Carried over {uptime} uptime and {crons} cron monitor(s) from the fork's tables");
    Ok(())
}

#[derive(sqlx::FromRow)]
struct ForkUptimeMonitor {
    id: Uuid,
    project_id: i32,
    name: String,
    check_type: String,
    url: String,
    interval_secs: i32,
    timeout_secs: i32,
    expected_status: Option<i32>,
    fail_threshold: i32,
    recovery_threshold: i32,
    enabled: bool,
    created_at: DateTime<Utc>,
}

impl ForkUptimeMonitor {
    fn config(&self) -> AppResult<UptimeConfig> {
        if self.check_type != "http" {
            return Err(AppError::Validation(format!(
                "{} checks are not supported",
                self.check_type
            )));
        }
        // The interval is one of a few now: the next slower one.
        let wanted = u32::try_from(self.interval_secs).unwrap_or(0);
        let interval = INTERVALS.into_iter().find(|i| *i >= wanted);
        let timeout = u32::try_from(self.timeout_secs).unwrap_or(0);
        let assertion = self
            .expected_status
            .map(|status| {
                serde_json::from_value(json!({"root": {
                    "op": "status_code_check", "operator": {"cmp": "equals"}, "value": status
                }}))
                .map_err(|e| AppError::Validation(format!("expected status {status}: {e}")))
            })
            .transpose()?;
        UptimeConfigInput {
            url: Some(self.url.clone()),
            interval_seconds: Some(interval.unwrap_or(INTERVALS[INTERVALS.len() - 1])),
            timeout_ms: Some(
                timeout
                    .saturating_mul(1000)
                    .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS),
            ),
            downtime_threshold: u32::try_from(self.fail_threshold).ok(),
            recovery_threshold: u32::try_from(self.recovery_threshold).ok(),
            assertion: Some(assertion),
            ..Default::default()
        }
        .validate(None)
    }
}

/// A monitor the original cannot hold is named in the log and left in
/// `fork_backup`: no reason to keep the server from starting.
async fn carry_uptime_monitors(conn: &mut PgConnection) -> Result<usize, sqlx::Error> {
    let monitors: Vec<ForkUptimeMonitor> = sqlx::query_as(
        "SELECT id, project_id, name, check_type, url, interval_secs, timeout_secs, \
                expected_status, fail_threshold, recovery_threshold, enabled, created_at \
         FROM fork_backup.uptime_monitors",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut carried = 0;
    for monitor in monitors {
        let config = match monitor.config() {
            Ok(config) => config,
            Err(e) => {
                log::error!(
                    "Uptime monitor \"{}\" was not carried over: {e}",
                    monitor.name
                );
                continue;
            }
        };
        sqlx::query(
            "INSERT INTO uptime_monitors \
                 (id, project_id, name, environment, config, status, uptime_status, \
                  next_check_at, created_at) \
             VALUES ($1, $2, left($3, 128), 'production', $4, $5, 'ok', now(), $6)",
        )
        .bind(monitor.id)
        .bind(monitor.project_id)
        .bind(&monitor.name)
        .bind(Json(&config))
        .bind(if monitor.enabled {
            "active"
        } else {
            "disabled"
        })
        .bind(monitor.created_at)
        .execute(&mut *conn)
        .await?;
        carried += 1;
    }
    Ok(carried)
}

#[derive(sqlx::FromRow)]
struct ForkCronMonitor {
    id: Uuid,
    project_id: i32,
    slug: String,
    schedule_type: String,
    schedule_value: Option<String>,
    schedule_unit: Option<String>,
    checkin_margin: Option<i64>,
    max_runtime: Option<i64>,
    timezone: Option<String>,
    created_at: DateTime<Utc>,
}

impl ForkCronMonitor {
    fn config(&self) -> AppResult<MonitorConfig> {
        let value = self.schedule_value.as_deref().unwrap_or_default();
        let schedule: Schedule = serde_json::from_value(if self.schedule_type == "interval" {
            json!({"type": "interval", "value": value.parse::<u32>().ok(), "unit": self.schedule_unit})
        } else {
            json!({"type": self.schedule_type, "value": value})
        })
        .map_err(|e| AppError::Validation(format!("schedule: {e}")))?;
        MonitorConfigInput {
            schedule: Some(schedule),
            checkin_margin: self.checkin_margin.and_then(|m| u64::try_from(m).ok()),
            max_runtime: self.max_runtime.and_then(|m| u64::try_from(m).ok()),
            timezone: self.timezone.clone(),
            ..Default::default()
        }
        .validate(None)
    }
}

/// Past check-ins stay behind. The first new one starts the watch for a
/// missed one, as it does for a new monitor.
async fn carry_cron_monitors(conn: &mut PgConnection) -> Result<usize, sqlx::Error> {
    let monitors: Vec<ForkCronMonitor> = sqlx::query_as(
        "SELECT id, project_id, slug, schedule_type, schedule_value, schedule_unit, \
                checkin_margin, max_runtime, timezone, created_at \
         FROM fork_backup.monitors WHERE schedule_type IS NOT NULL",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut carried = 0;
    for monitor in monitors {
        let config = match monitor.config() {
            Ok(config) => config,
            Err(e) => {
                log::error!(
                    "Cron monitor \"{}\" was not carried over: {e}",
                    monitor.slug
                );
                continue;
            }
        };
        sqlx::query(
            "INSERT INTO monitors (id, project_id, slug, name, config, is_muted, created_at) \
             VALUES ($1, $2, $3, $3, $4, FALSE, $5)",
        )
        .bind(monitor.id)
        .bind(monitor.project_id)
        .bind(&monitor.slug)
        .bind(Json(&config))
        .bind(monitor.created_at)
        .execute(&mut *conn)
        .await?;
        carried += 1;
    }
    Ok(carried)
}
