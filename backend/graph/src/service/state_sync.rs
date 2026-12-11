//! Write-behind of shared-view state changes.
//!
//! The shared view's `build_state` is the authority: scheduler transitions
//! are compare-and-set operations on it (see [`super::transition`]). Each
//! applied transition marks the drv here, and the graph service copies the
//! drv's *current* shared-view state into its own indexes and the DB, in
//! batches.
//!
//! Copying the current state rather than replaying the transitions makes
//! the sync order-insensitive: a drv that changed several times is written
//! once, with its latest state, however the marks interleave. Before, every
//! writer sent its own `UpdateState` command, so two writers racing to the
//! channel could apply their states in the wrong order, and a `try_send`
//! dropped under load left the DB and indexes behind for good.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use shared::types::DrvId;
use tokio::sync::Notify;
use tracing::error;

use super::GraphService;

/// State changes written per wake-up, in one DB transaction.
const SYNC_BATCH: usize = 4096;

#[derive(Default)]
struct Pending {
    order: VecDeque<DrvId>,
    members: HashSet<DrvId>,
}

#[derive(Default)]
struct Inner {
    pending: Mutex<Pending>,
    notify: Notify,
}

/// Lossless, deduplicated set of drvs whose state must be synced.
/// Marking never blocks.
#[derive(Clone, Default)]
pub(crate) struct StateSync(Arc<Inner>);

impl StateSync {
    /// Queue `drv` for syncing unless it is already pending.
    pub(crate) fn mark(&self, drv: DrvId) {
        let added = {
            let mut pending = self.lock();
            if pending.members.insert(drv.clone()) {
                pending.order.push_back(drv);
                true
            } else {
                false
            }
        };
        if added {
            self.0.notify.notify_one();
        }
    }

    /// Take up to `max` pending drvs, oldest first.
    pub(crate) fn take(&self, max: usize) -> Vec<DrvId> {
        let mut pending = self.lock();
        let n = max.min(pending.order.len());
        let batch: Vec<_> = pending.order.drain(..n).collect();
        for drv in &batch {
            pending.members.remove(drv);
        }
        batch
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lock().order.is_empty()
    }

    /// Wait until a drv may be pending.
    pub(crate) async fn notified(&self) {
        self.0.notify.notified().await;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        // The critical sections cannot panic halfway through an update, so
        // a poisoned lock still guards consistent data.
        self.0
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl GraphService {
    /// Sync one batch of pending state changes.
    pub(super) async fn sync_pending_batch(&mut self) {
        let batch = self.state_sync.take(SYNC_BATCH);
        if let Err(e) = self.sync_states(&batch).await {
            error!("failed to persist {} drv states: {:?}", batch.len(), e);
        }
        if !self.state_sync.is_empty() {
            self.state_sync.0.notify.notify_one();
        }
    }

    /// Sync every pending state change (before answering a query over the
    /// graph's state index, and at shutdown).
    pub(super) async fn sync_all_pending(&mut self) {
        loop {
            let batch = self.state_sync.take(SYNC_BATCH);
            if batch.is_empty() {
                return;
            }
            if let Err(e) = self.sync_states(&batch).await {
                error!("failed to persist {} drv states: {:?}", batch.len(), e);
            }
        }
    }

    /// Copy the shared-view state of `drvs` into the graph's indexes and
    /// the DB. Drvs no longer in the view (evicted) are skipped.
    pub(super) async fn sync_states(&mut self, drvs: &[DrvId]) -> anyhow::Result<()> {
        let mut updates = Vec::with_capacity(drvs.len());
        for drv in drvs {
            let Some(state) = self.shared_view.get(drv).map(|n| n.build_state.clone()) else {
                continue;
            };
            self.graph.set_state(drv, state.clone());
            updates.push((drv.clone(), state));
        }
        if updates.is_empty() {
            return Ok(());
        }
        self.db.update_drv_statuses(&updates).await
    }
}

#[cfg(test)]
mod tests {
    use shared::types::DrvBuildState;

    use super::*;
    use crate::graph::test_util::make_test_drv;

    fn drv(tag: &str) -> DrvId {
        make_test_drv(tag, DrvBuildState::Queued).drv_path
    }

    #[test]
    fn marks_are_deduplicated_and_fifo() {
        let sync = StateSync::default();
        sync.mark(drv("a"));
        sync.mark(drv("b"));
        sync.mark(drv("a"));
        assert_eq!(sync.take(10), vec![drv("a"), drv("b")]);
        assert!(sync.is_empty());
    }

    #[test]
    fn a_taken_drv_can_be_marked_again() {
        let sync = StateSync::default();
        sync.mark(drv("a"));
        assert_eq!(sync.take(1), vec![drv("a")]);
        sync.mark(drv("a"));
        assert_eq!(sync.take(1), vec![drv("a")]);
    }

    #[tokio::test]
    async fn a_mark_before_waiting_is_not_lost() {
        let sync = StateSync::default();
        sync.mark(drv("a"));
        tokio::time::timeout(std::time::Duration::from_secs(1), sync.notified())
            .await
            .expect("stored wake-up was lost");
    }
}
