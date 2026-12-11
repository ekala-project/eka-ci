// Main build event request handler

use std::sync::Arc;

use tracing::{debug, warn};

use super::transitions::next_state;
use super::{RecorderTask, RecorderWorker};
use crate::db::github::JobInfo;
use crate::db::graph_impl::{convert_build_state, convert_build_state_back};
use crate::db::model::build_event::{DrvBuildResult, DrvBuildState};
use crate::db::model::drv_id::DrvId;
use crate::graph_compat::{to_server_drv_id, to_shared_drv_id};

/// A state change the recorder applied.
struct StateChange {
    from: DrvBuildState,
    to: DrvBuildState,
    /// Other drvs the change blocked (`TransitiveFailure`).
    blocked: Vec<DrvId>,
}

impl RecorderWorker {
    pub(super) async fn handle_recorder_request(&self, task: &RecorderTask) -> anyhow::Result<()> {
        let drv = &task.derivation;
        let Some(change) = self.apply_result(task).await? else {
            debug!("Ignoring stale {:?} for {}", task.result, drv.store_path());
            return Ok(());
        };

        let job_infos = self.db_service.get_job_info_for_drv(drv).await?;
        let size_check = match change.to {
            DrvBuildState::Completed(DrvBuildResult::Success) => {
                self.after_success(drv, &change.from, &job_infos).await
            },
            _ => None,
        };

        let reported = RecorderTask {
            derivation: Arc::clone(drv),
            result: reported_state(&task.result, &change.to),
        };
        self.notify_forge_and_channels(drv, &reported, &job_infos, &change.blocked)
            .await?;

        // Spawned only now, so the build report is queued after the plain
        // success update above and is not overwritten by it.
        if let Some(built_locally) = size_check {
            self.size_checker
                .spawn(Arc::clone(drv), job_infos.clone(), built_locally);
        }

        // Broadcast job stats updates for all affected jobs
        for jobset_id in self.affected_jobsets(&job_infos, &change.blocked).await? {
            self.broadcast_job_stats(jobset_id).await;
        }

        Ok(())
    }

    /// Apply `task`'s result to the drv with a compare-and-set against its
    /// current in-memory state, persist it, and do the follow-up work it
    /// implies. Returns the applied change, or `None` for a stale result.
    async fn apply_result(&self, task: &RecorderTask) -> anyhow::Result<Option<StateChange>> {
        let drv = &task.derivation;
        let shared_id = to_shared_drv_id(drv)?;
        if task.result == DrvBuildState::TransitiveFailure {
            return self.block_on_failed_dependencies(drv).await;
        }
        let result = convert_build_state(&task.result);
        let decide = |state: &_, attempts: &mut u8| next_state(&result, state, attempts);
        let Some(transition) = self.graph_handle.transition(&shared_id, decide) else {
            return Ok(None);
        };

        // Durable before any follow-up, and before the journal entry is
        // acknowledged.
        self.graph_handle.persist(vec![shared_id]).await?;
        let from = convert_build_state_back(&transition.from);
        let to = convert_build_state_back(&transition.to);
        self.broadcast_state_change(drv, &from, &to);
        let blocked = self.follow_up(drv, &to).await?;
        Ok(Some(StateChange { from, to, blocked }))
    }

    /// Block a `Queued` drv that ingress found with a failed dependency
    /// (and the drvs that need it). The graph service persists the blocked
    /// states; `None` if the drv is no longer `Queued` or no longer has a
    /// failed dependency.
    async fn block_on_failed_dependencies(
        &self,
        drv: &Arc<DrvId>,
    ) -> anyhow::Result<Option<StateChange>> {
        let shared_id = to_shared_drv_id(drv)?;
        let blocked = self
            .graph_handle
            .block_on_failed_dependencies(&shared_id)
            .await?;
        if !blocked.contains(&shared_id) {
            return Ok(None);
        }
        debug!(
            "{} has a failed dependency, blocking {} drvs",
            drv.store_path(),
            blocked.len()
        );
        let change = StateChange {
            from: DrvBuildState::Queued,
            to: DrvBuildState::TransitiveFailure,
            blocked: others(&blocked, &shared_id)?,
        };
        self.broadcast_state_change(drv, &change.from, &change.to);
        Ok(Some(change))
    }

    /// Re-check, retry or propagate according to a drv's new state.
    /// Returns the drvs a failure blocked.
    async fn follow_up(
        &self,
        drv: &Arc<DrvId>,
        new_state: &DrvBuildState,
    ) -> anyhow::Result<Vec<DrvId>> {
        use DrvBuildState::*;
        match new_state {
            Completed(DrvBuildResult::Success) => {
                self.unblock_dependents(drv).await?;
                Ok(Vec::new())
            },
            FailedRetry => {
                debug!("First failure for {}, retrying", drv.store_path());
                self.buildability.push(Arc::clone(drv));
                Ok(Vec::new())
            },
            Completed(DrvBuildResult::Failure) | Interrupted(_) | UnsatisfiableRequirements => {
                // The graph service persists the blocked drvs' states and
                // TransitiveFailure rows.
                let blocked = self.propagate_graph_failure(drv).await?;
                debug!(
                    "{} failed ({:?}), blocking {} drvs",
                    drv.store_path(),
                    new_state,
                    blocked.len()
                );
                Ok(blocked)
            },
            Queued | Buildable | Building | TransitiveFailure => Ok(Vec::new()),
        }
    }

    /// After a success: clear the failure the drv may have had, and
    /// re-check the drvs it may have unblocked and its direct dependents.
    async fn unblock_dependents(&self, drv: &Arc<DrvId>) -> anyhow::Result<()> {
        // Clear transitive failures in database first (source of truth
        // for crash recovery), then update the in-memory graph.
        self.db_service.clear_transitive_failures(drv).await?;
        let unblocked = self.clear_graph_failure(drv).await?;
        if !unblocked.is_empty() {
            // Queued again in the DB before any jobset-completion check
            // reads their states.
            let ids = unblocked
                .iter()
                .map(to_shared_drv_id)
                .collect::<anyhow::Result<Vec<_>>>()?;
            self.graph_handle.persist(ids).await?;
        }
        for unblocked_drv in unblocked {
            self.buildability.push(Arc::new(unblocked_drv));
        }

        // A re-check of a dependent that is not ready, or already
        // dispatched, is a no-op (see `IngressWorker::dispatch_if_ready`).
        let shared_drv_id = to_shared_drv_id(drv)?;
        for referrer in self.graph_handle.get_dependents_from_view(&shared_drv_id) {
            self.buildability
                .push(Arc::new(to_server_drv_id(&referrer)?));
        }
        Ok(())
    }

    /// Post-build work for a success: hooks and runtime references for a
    /// drv that was built here. Returns whether to measure its sizes, and
    /// if so whether it was built locally.
    async fn after_success(
        &self,
        drv: &Arc<DrvId>,
        from: &DrvBuildState,
        job_infos: &[JobInfo],
    ) -> Option<bool> {
        // Substitution cache hits never went through Building, so their
        // outputs are not guaranteed to be local: skip the expensive
        // `nix path-info` calls for them.
        let built_locally = matches!(from, DrvBuildState::Building);
        if built_locally {
            if let Err(e) = self.execute_hooks_for_drv(drv).await {
                warn!("Failed to execute hooks for {}: {}", drv.store_path(), e);
            }
            if let Err(e) = self.capture_runtime_references(drv, job_infos).await {
                warn!(
                    "Failed to capture runtime references for {}: {}",
                    drv.store_path(),
                    e
                );
            }
        }
        // A cache hit is reported only if it is a job.
        (built_locally || !job_infos.is_empty()).then_some(built_locally)
    }
}

/// The drvs in `blocked` other than `drv`, as server ids.
fn others(
    blocked: &[shared::types::DrvId],
    drv: &shared::types::DrvId,
) -> anyhow::Result<Vec<DrvId>> {
    blocked
        .iter()
        .filter(|b| *b != drv)
        .map(to_server_drv_id)
        .collect()
}

/// The state reported to the forge: the drv's new state, except that a
/// final interruption keeps its kind (e.g. a timed-out conclusion). A first
/// failure is reported as `FailedRetry` (in progress), not as a failure.
fn reported_state(result: &DrvBuildState, applied: &DrvBuildState) -> DrvBuildState {
    match (result, applied) {
        (DrvBuildState::Interrupted(_), DrvBuildState::Completed(DrvBuildResult::Failure)) => {
            result.clone()
        },
        _ => applied.clone(),
    }
}
