//! Age-based cleanup of `events` and `transactions` (and their cascaded
//! `spans`, via `spans.transaction_id ... ON DELETE CASCADE`).
//!
//! These are by far the highest-volume tables in a Rustrak install — a
//! single busy project can dwarf every other table combined within weeks —
//! and they're excluded from the nightly B2 backup's data for the same
//! reason (see the operator's deploy config). Pruning them here keeps the
//! live DB from growing unbounded once that backup exclusion is in place.

use std::time::Duration;

use chrono::Utc;

use crate::db::DbPool;
use crate::error::AppResult;

/// Runs the cleanup task forever (deletes old events/transactions on a 24h cycle).
pub async fn run_cleanup_task(pool: DbPool, retention_days: u32) {
    log::info!(
        "Trace retention cleanup task started (retention: {} days)",
        retention_days
    );

    loop {
        tokio::time::sleep(Duration::from_secs(86400)).await;

        if let Err(e) = cleanup_old_traces(&pool, retention_days).await {
            log::error!("Failed to clean up old events/transactions: {}", e);
        } else {
            log::info!(
                "Cleaned up events/transactions older than {} days",
                retention_days
            );
        }
    }
}

/// Deletes `events` and `transactions` rows older than `retention_days`.
/// `spans` has no timestamp filter of its own: it cascades off `transactions`.
async fn cleanup_old_traces(pool: &DbPool, retention_days: u32) -> AppResult<()> {
    let cutoff = Utc::now() - chrono::Duration::days(retention_days as i64);

    #[cfg(feature = "postgres")]
    {
        sqlx::query("DELETE FROM events WHERE digested_at < $1")
            .bind(cutoff)
            .execute(pool)
            .await?;

        sqlx::query("DELETE FROM transactions WHERE ingested_at < $1")
            .bind(cutoff)
            .execute(pool)
            .await?;
    }

    #[cfg(feature = "sqlite")]
    {
        sqlx::query("DELETE FROM events WHERE digested_at < $1")
            .bind(cutoff.naive_utc().to_string())
            .execute(pool)
            .await?;

        sqlx::query("DELETE FROM transactions WHERE ingested_at < $1")
            .bind(cutoff.naive_utc().to_string())
            .execute(pool)
            .await?;
    }

    Ok(())
}
