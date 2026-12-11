//! Bulk build-state writes used by the graph service.

use sqlx::{Pool, Sqlite};

use crate::db::model::DrvId;
use crate::db::model::build_event::DrvBuildState;

/// Write many drvs' build states in one transaction.
///
/// The graph service writes the scheduler's state changes behind in
/// batches. A row already in its target state is left alone, and only an
/// actual change is added to the `DrvBuildEvent` audit log.
pub async fn update_drv_statuses(
    pool: &Pool<Sqlite>,
    updates: &[(DrvId, DrvBuildState)],
) -> anyhow::Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for (drv_id, state) in updates {
        let changed = sqlx::query(
            "UPDATE Drv SET build_state = ?1 WHERE drv_path = ?2 AND build_state != ?1",
        )
        .bind(state)
        .bind(drv_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            continue;
        }
        sqlx::query(
            "INSERT INTO DrvBuildEvent (derivation, build_attempt, state) VALUES (?1, 1, ?2)",
        )
        .bind(drv_id.store_path())
        .bind(state)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Reset every `Building` or `Buildable` drv to `Queued`: no build survives
/// a restart, and the graph starts such drvs as `Queued`. Without this the
/// DB kept showing them as building indefinitely.
///
/// Returns how many drvs were reset.
pub async fn reset_transient_states(pool: &Pool<Sqlite>) -> anyhow::Result<u64> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO DrvBuildEvent (derivation, build_attempt, state) \
         SELECT drv_path, 1, ?1 FROM Drv WHERE build_state IN (?2, ?3)",
    )
    .bind(DrvBuildState::Queued)
    .bind(DrvBuildState::Buildable)
    .bind(DrvBuildState::Building)
    .execute(&mut *tx)
    .await?;
    let reset = sqlx::query("UPDATE Drv SET build_state = ?1 WHERE build_state IN (?2, ?3)")
        .bind(DrvBuildState::Queued)
        .bind(DrvBuildState::Buildable)
        .bind(DrvBuildState::Building)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(reset)
}
