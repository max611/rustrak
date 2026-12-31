//! A database this fork made before it took the original's monitors, upgraded
//! by the server's own start (`db::fork_upgrade`). In this suite because it is
//! the one CI runs on PostgreSQL, the only backend the fork ran on.

use std::borrow::Cow;

use crate::common::TestDb;
use rustrak::db::{DbPool, run_migrations};
use rustrak::models::monitor::MonitorConfig;
use rustrak::models::schedule::{IntervalUnit, Schedule};
use rustrak::scheduler::jobs::StorageCleanupJob;
use rustrak::services::uptime::UptimeService;
use serde_json::{Value, json};
use sqlx::migrate::Migrator;
use uuid::Uuid;

/// The last migration the fork and the original had in common.
const LAST_SHARED: i64 = 20261007000001;

/// An empty database next to the test's own, migrated the way the fork did.
async fn fork_database(db: &TestDb) -> DbPool {
    sqlx::query("CREATE DATABASE fork TEMPLATE template0")
        .execute(&db.pool)
        .await
        .unwrap();
    let options = db.pool.connect_options().as_ref().clone().database("fork");
    let pool = DbPool::connect_with(options).await.unwrap();

    let shared = sqlx::migrate!("./migrations/postgres");
    let own = sqlx::migrate!("./tests/fixtures/fork_migrations");
    let mut fork = Migrator::new(std::path::Path::new("./migrations/postgres"))
        .await
        .unwrap();
    fork.migrations = Cow::Owned(
        shared
            .migrations
            .iter()
            .filter(|m| m.version <= LAST_SHARED)
            .chain(own.migrations.iter())
            .cloned()
            .collect(),
    );
    fork.run(&pool).await.unwrap();
    pool
}

async fn one<T>(pool: &DbPool, sql: &'static str) -> T
where
    T: Send + Unpin + for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[actix_web::test]
async fn the_forks_monitors_and_alerts_survive_the_upgrade() {
    let db = TestDb::new().await;
    let pool = fork_database(&db).await;
    sqlx::raw_sql(
        r#"
        INSERT INTO projects (id, name, slug) VALUES (1, 'Finarr', 'finarr'), (2, 'Valve GC', 'valve-gc');
        INSERT INTO alert_integrations (id, name, provider_type, credentials)
        VALUES
            (1, 'Discord', 'custom_webhook', jsonb_build_object('url', 'https://chat.example', 'template',
                '{"content":"**{{ issue.title }}** ({{ issue.short_id }})\n{{ issue_url }}"}')),
            (2, 'Auto fix', 'webhook', '{}'),
            (3, 'Own words', 'custom_webhook', '{"url": "https://chat.example", "template": "{\"text\":\"{{ issue.title }}\"}"}');

        INSERT INTO alert_rules (id, project_id, name, alert_type)
        VALUES (1, 1, 'New', 'new_issue'), (2, 1, 'Back', 'regression');
        INSERT INTO alert_rule_channels (alert_rule_id, integration_id) VALUES (1, 1), (1, 2), (2, 2);
        SELECT setval('alert_rules_id_seq', 2);

        INSERT INTO uptime_monitors
            (id, project_id, name, check_type, url, interval_secs, timeout_secs, expected_status,
             fail_threshold, recovery_threshold, enabled)
        VALUES
            ('00000000-0000-4000-8000-000000000001', 1, 'finarr', 'http', 'https://finarr.example/up', 60, 10, NULL, 5, 1, TRUE),
            ('00000000-0000-4000-8000-000000000002', 1, 'paused', 'http', 'https://paused.example/', 90, 90, 204, 2, 2, FALSE),
            ('00000000-0000-4000-8000-000000000003', 1, 'database', 'tcp', 'db.example:5432', 60, 10, NULL, 2, 2, TRUE),
            ('00000000-0000-4000-8000-000000000004', 2, 'gc', 'http', 'https://gc.example/up', 60, 10, NULL, 5, 1, TRUE);
        INSERT INTO uptime_monitor_states (monitor_id) SELECT id FROM uptime_monitors;
        INSERT INTO uptime_monitor_alert_channels (monitor_id, integration_id)
        VALUES ('00000000-0000-4000-8000-000000000001', 1), ('00000000-0000-4000-8000-000000000004', 1);
        INSERT INTO uptime_checks (monitor_id, status, latency_ms, error_message)
        VALUES
            ('00000000-0000-4000-8000-000000000001', 1, 42, NULL),
            ('00000000-0000-4000-8000-000000000001', 0, NULL, 'Request timed out'),
            ('00000000-0000-4000-8000-000000000003', 1, 3, NULL);

        INSERT INTO monitors
            (id, project_id, slug, schedule_type, schedule_value, schedule_unit, checkin_margin)
        VALUES
            ('00000000-0000-4000-8000-000000000005', 2, 'poll', 'interval', '10', 'minute', 20),
            ('00000000-0000-4000-8000-000000000006', 2, 'never-configured', NULL, NULL, NULL, NULL);
        INSERT INTO monitor_alert_channels (monitor_id, integration_id)
        VALUES ('00000000-0000-4000-8000-000000000005', 1);
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    run_migrations(&pool).await.unwrap();

    // Read the way the dashboard does: a config it cannot parse fails here.
    let monitors = UptimeService::list(&pool, 1).await.unwrap();
    let monitors = serde_json::to_value(monitors).unwrap();
    let [finarr, paused] = monitors.as_array().unwrap().as_slice() else {
        panic!("the TCP check has no equivalent and stays behind: {monitors}");
    };
    assert_eq!(finarr["name"], "finarr");
    assert_eq!(finarr["status"], "active");
    assert_eq!(finarr["config"]["url"], "https://finarr.example/up");
    assert_eq!(finarr["config"]["interval_seconds"], 60);
    assert_eq!(finarr["config"]["timeout_ms"], 10_000);
    assert_eq!(finarr["config"]["downtime_threshold"], 5);
    assert_eq!(finarr["config"]["recovery_threshold"], 1);
    assert_eq!(finarr["config"]["assertion"], Value::Null);
    assert_eq!(paused["status"], "disabled");
    assert_eq!(
        paused["config"]["interval_seconds"], 300,
        "never more often"
    );
    assert_eq!(
        paused["config"]["timeout_ms"], 60_000,
        "the longest there is"
    );
    assert_eq!(paused["config"]["assertion"]["root"]["value"], 204);

    let checks: Vec<(String, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT status, status_reason_type, duration_ms FROM uptime_checks ORDER BY status",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        checks,
        [
            ("failure".into(), Some("timeout".into()), None),
            ("success".into(), None, Some(42)),
        ]
    );

    let crons: Vec<(String, sqlx::types::Json<MonitorConfig>)> =
        sqlx::query_as("SELECT slug, config FROM monitors")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(crons.len(), 1);
    assert_eq!(crons[0].0, "poll");
    assert_eq!(crons[0].1.checkin_margin, 20);
    assert_eq!(
        crons[0].1.schedule,
        Schedule::Interval {
            value: 10,
            unit: IntervalUnit::Minute
        }
    );

    // An outage never reaches a channel that only had errors before.
    let rules: Vec<(i32, Value, Value, Vec<i32>)> = sqlx::query_as(
        "SELECT r.project_id, r.alert_types, r.conditions->'issue_type', \
                array_agg(c.integration_id ORDER BY c.integration_id) \
         FROM alert_rules r JOIN alert_rule_channels c ON c.alert_rule_id = r.id \
         GROUP BY r.id ORDER BY r.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let errors = json!({"include": true, "value": "error"});
    let down = json!(["new_issue", "regression", "resolved"]);
    assert_eq!(rules.len(), 4);
    assert_eq!(
        rules[0],
        (1, json!(["new_issue"]), errors.clone(), vec![1, 2])
    );
    assert_eq!(rules[1], (1, json!(["regression"]), errors, vec![2]));
    let of = |project: i32| rules[2..].iter().find(|r| r.0 == project).unwrap();
    let uptime = json!({"include": true, "value": "uptime_domain_failure"});
    assert_eq!(of(1), &(1, down.clone(), uptime, vec![1]));
    let all_but_errors = json!({"include": false, "value": "error"});
    assert_eq!(of(2), &(2, down, all_but_errors, vec![1]));

    // The end of an outage does not read like another one.
    let bodies: Vec<Option<String>> =
        sqlx::query_scalar("SELECT credentials->>'template' FROM alert_integrations ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        bodies,
        [
            Some(r#"{"content":"{% if alert_type == 'resolved' %}Resolved: {% endif %}**{{ issue.title }}** ({{ issue.short_id }})\n{{ issue_url }}"}"#.to_string()),
            None,
            Some(r#"{"text":"{{ issue.title }}"}"#.to_string()),
        ]
    );

    // Settings the cleanup cannot read would silently keep everything.
    let stored: Value = one(
        &pool,
        "SELECT settings FROM scheduled_jobs WHERE key = 'storage_cleanup'",
    )
    .await;
    assert!(StorageCleanupJob::schedule_of(&stored).is_some());
    let kept = StorageCleanupJob::settings(&stored).defaults;
    assert_eq!(kept.transactions_days, Some(30));
    assert_eq!(kept.events_days, Some(90));
    assert_eq!(kept.uptime_days, Some(90));

    // Nothing is thrown away, and starting again changes nothing.
    run_migrations(&pool).await.unwrap();
    assert_eq!(
        one::<i64>(&pool, "SELECT count(*) FROM alert_rules").await,
        4
    );
    assert_eq!(
        one::<i64>(&pool, "SELECT count(*) FROM fork_backup.uptime_monitors").await,
        4
    );
    let left_behind: Uuid = one(
        &pool,
        "SELECT id FROM fork_backup.uptime_monitors WHERE id NOT IN (SELECT id FROM uptime_monitors)",
    )
    .await;
    assert_eq!(
        left_behind.to_string(),
        "00000000-0000-4000-8000-000000000003"
    );
}

#[actix_web::test]
async fn a_database_the_fork_never_touched_is_left_alone() {
    let db = TestDb::new().await;
    run_migrations(&db.pool).await.unwrap();
    assert!(one::<bool>(&db.pool, "SELECT to_regnamespace('fork_backup') IS NULL").await);
}
