//! Failure propagation and failure-tracking bookkeeping for [`BuildGraph`].
//!
//! Failure tracking only ever describes drvs that are resident in the LRU
//! cache: when a node is evicted its blockers are dropped from
//! `transitive_failure_map` (see [`BuildGraph::forget_blocked`]), so the
//! tracking state is bounded by the graph capacity. The `TransitiveFailure`
//! DB table is the source of truth; reloaded nodes get their blockers back
//! through [`BuildGraph::restore_blocking_failures`].

use std::collections::HashSet;

use shared::types::{DrvBuildState, DrvId};

use super::BuildGraph;

impl BuildGraph {
    /// Propagate failure from a drv to all its in-memory transitive
    /// dependents. Returns the list of drvs that were marked as
    /// TransitiveFailure.
    pub fn propagate_failure(&mut self, failed_drv: &DrvId) -> Vec<DrvId> {
        let blocked = self.get_all_transitive_dependents(failed_drv);
        self.mark_transitively_failed(failed_drv, &blocked);
        blocked
    }

    /// Mark every in-memory drv in `blocked` as `TransitiveFailure` with
    /// `failed_drv` recorded as one of its blockers.
    ///
    /// Drvs in `blocked` that are not resident in the cache are skipped:
    /// their state lives in the DB and is restored on reload. This lets the
    /// service compute the blocked closure with a DB fallback for evicted
    /// nodes and still apply the in-memory half here.
    pub fn mark_transitively_failed(&mut self, failed_drv: &DrvId, blocked: &[DrvId]) {
        let mut tracked = HashSet::new();
        for blocked_id in blocked {
            let Some(node) = self.nodes.peek_mut(blocked_id) else {
                continue;
            };
            node.blocking_failures.insert(failed_drv.clone());
            self.set_state(blocked_id, DrvBuildState::TransitiveFailure);
            tracked.insert(blocked_id.clone());
        }

        if !tracked.is_empty() {
            self.transitive_failure_map
                .entry(failed_drv.clone())
                .or_default()
                .extend(tracked);
        }
    }

    /// Clear failure status from a drv that now succeeds.
    /// Returns the list of drvs that were unblocked.
    pub fn clear_failure(&mut self, formerly_failed: &DrvId) -> Vec<DrvId> {
        let Some(blocked_set) = self.transitive_failure_map.remove(formerly_failed) else {
            return Vec::new();
        };

        let mut unblocked = Vec::new();
        for blocked_id in blocked_set {
            let Some(node) = self.nodes.peek_mut(&blocked_id) else {
                continue;
            };

            // Remove this failure from the blocking set
            node.blocking_failures.remove(formerly_failed);

            // If no other failures block it, mark as queued
            if node.blocking_failures.is_empty() {
                self.set_state(&blocked_id, DrvBuildState::Queued);
                unblocked.push(blocked_id);
            }
        }

        unblocked
    }

    /// Re-attach blockers loaded from the DB to a node that was just
    /// (re)loaded into the cache, keeping `transitive_failure_map` in sync
    /// so that a later `clear_failure` of any blocker unblocks it.
    pub fn restore_blocking_failures(&mut self, drv_id: &DrvId, failed_deps: &[DrvId]) {
        let Some(node) = self.nodes.peek_mut(drv_id) else {
            return;
        };
        node.blocking_failures.extend(failed_deps.iter().cloned());

        for failed in failed_deps {
            self.transitive_failure_map
                .entry(failed.clone())
                .or_default()
                .insert(drv_id.clone());
        }
    }

    /// Remove a drv that is leaving the cache from the blocked sets of
    /// every failure blocking it, dropping sets that become empty.
    pub(super) fn forget_blocked(&mut self, drv_id: &DrvId, blockers: &HashSet<DrvId>) {
        for failed in blockers {
            let Some(set) = self.transitive_failure_map.get_mut(failed) else {
                continue;
            };
            set.remove(drv_id);
            if set.is_empty() {
                self.transitive_failure_map.remove(failed);
            }
        }
    }

    /// Get the failed dependencies blocking a drv
    pub fn get_failed_dependencies(&self, drv_id: &DrvId) -> Vec<DrvId> {
        self.nodes
            .peek(drv_id)
            .map(|node| node.blocking_failures.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Total number of (failed drv, blocked drv) pairs tracked in memory.
    /// Bounded by the sum of `blocking_failures` over resident nodes.
    pub fn failure_tracking_len(&self) -> usize {
        self.transitive_failure_map.values().map(HashSet::len).sum()
    }

    /// Number of failed drvs that still block at least one resident drv.
    pub fn tracked_failure_count(&self) -> usize {
        self.transitive_failure_map.len()
    }
}
