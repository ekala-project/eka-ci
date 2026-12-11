//! Deciding what to do with a drv: dispatch it to the builders, block it on
//! a failed dependency, or leave it to wait (the spec's `ingress_process`).

use std::sync::Arc;

use shared::types::DrvBuildState as SharedState;
use tracing::{debug, warn};

use super::IngressWorker;
use crate::db::model::build_event::DrvBuildState;
use crate::db::model::drv_id::DrvId;
use crate::graph_compat;
use crate::scheduler::build::BuildRequest;
use crate::scheduler::recorder::RecorderTask;

/// States a drv can be dispatched from: waiting for its dependencies, or
/// waiting for its retry. A `Buildable` drv is already in the build queue
/// and a `Building` one is being built.
pub(super) const DISPATCHABLE: [SharedState; 2] = [SharedState::Queued, SharedState::FailedRetry];

impl IngressWorker {
    /// Dispatch `drv_id` to the builders if it is ready: it is `Queued` or
    /// `FailedRetry` and every dependency has succeeded.
    ///
    /// The move to `Buildable` is a compare-and-set, so this is idempotent:
    /// a re-check of a drv that is already dispatched, building or finished
    /// does nothing. Re-checks used to reset such drvs to `Buildable` and
    /// send them again, which started duplicate `nix-build`s of one drv.
    ///
    /// A `Queued` drv with a failed dependency is handed to the recorder
    /// to be blocked; it would otherwise wait forever.
    pub(super) async fn dispatch_if_ready(&self, drv_id: &DrvId) -> anyhow::Result<()> {
        let shared_id = graph_compat::to_shared_drv_id(drv_id)?;
        let Some(node) = self.graph_handle.get_node(&shared_id) else {
            return Ok(());
        };
        if !DISPATCHABLE.contains(&node.build_state) {
            return Ok(());
        }
        if !self.graph_handle.is_buildable(&shared_id) {
            if node.build_state == SharedState::Queued
                && self.graph_handle.has_failed_dependency(&shared_id)
            {
                self.record(drv_id, DrvBuildState::TransitiveFailure)
                    .await?;
            }
            return Ok(());
        }

        // Early rejection: if no builder can build this drv (its platform
        // or required system features), mark it UnsatisfiableRequirements
        // now instead of sending it through the build queue.
        if !self
            .builder_features
            .can_build(&node.system, &node.required_system_features)
        {
            warn!(
                "{:?} ({}) requires features {:?}: no builder provides them",
                drv_id, node.system, node.required_system_features
            );
            return self
                .record(drv_id, DrvBuildState::UnsatisfiableRequirements)
                .await;
        }

        let to_buildable =
            self.graph_handle
                .transition_from(&shared_id, &DISPATCHABLE, SharedState::Buildable);
        if to_buildable.is_none() {
            // Dispatched, completed or blocked concurrently.
            return Ok(());
        }
        let server_drv = graph_compat::to_server_drv(&node.to_drv())?;
        // Lossless: the build queue drains this channel into an unbounded
        // accumulator and never waits on ingress, so the send only waits
        // briefly. (A `try_send` used to drop the request when the channel
        // was full, leaving the drv `Buildable` until the sweep re-sent
        // every `Buildable` drv.)
        self.buildable_sender.send(BuildRequest(server_drv)).await?;
        Ok(())
    }

    /// Hand a state decided by ingress to the recorder, which applies it
    /// and reports it like a build result.
    async fn record(&self, drv_id: &DrvId, result: DrvBuildState) -> anyhow::Result<()> {
        let task = RecorderTask {
            derivation: Arc::new(drv_id.clone()),
            result,
        };
        self.recorder_sender.send(task).await?;
        Ok(())
    }

    /// Whether `drv_id` is waiting to be dispatched. Only such a drv needs
    /// a substitution check: one that is dispatched, building or finished
    /// is left alone (the jobset re-dispatch loop re-queues unfinished jobs
    /// every few minutes, whatever their state). A drv that is not in the
    /// graph was not traversed and is never built.
    fn awaits_dispatch(&self, drv_id: &DrvId) -> anyhow::Result<bool> {
        let shared_id = graph_compat::to_shared_drv_id(drv_id)?;
        let state = self.graph_handle.get_build_state(&shared_id);
        let awaits = state.as_ref().is_some_and(|s| DISPATCHABLE.contains(s));
        if !awaits {
            debug!("{:?} is {:?}, skipping eval request", drv_id, state);
        }
        Ok(awaits)
    }

    /// Handle an eval request: check whether the drv is substitutable, and
    /// dispatch it if it is ready.
    pub(super) async fn handle_eval_task(&self, drv_id: &DrvId) -> anyhow::Result<()> {
        debug!(
            "IngressService handling EvalRequest for: {}",
            drv_id.store_path()
        );

        if !self.awaits_dispatch(drv_id)? {
            return Ok(());
        }

        let report = match crate::nix::dry_run_realise(drv_id).await {
            Ok(report) => report,
            Err(e) => {
                warn!(
                    "substitution check errored for {} (falling back to graph): {:?}",
                    drv_id.store_path(),
                    e
                );
                return self.dispatch_if_ready(drv_id).await;
            },
        };

        if report.is_cached_path(&drv_id.store_path()) {
            debug!("substitution hit for {}", drv_id.store_path());
            return self
                .handle_check_substitution_task_with_report(drv_id, &report)
                .await;
        }

        // Only this drv needs building: every dependency's outputs are
        // valid or substitutable. Record the dependencies whose outputs are
        // available as cache hits, so the graph agrees and this drv becomes
        // buildable through it (it is re-checked as each one lands). It
        // used to be sent straight to the builders, bypassing the graph and
        // the dispatch compare-and-set.
        if report.will_build.len() == 1 && report.will_build.contains(&drv_id.store_path()) {
            debug!(
                "{} needs building but all deps are available",
                drv_id.store_path()
            );
            self.mark_available_dependencies(drv_id, &report).await?;
        }
        self.dispatch_if_ready(drv_id).await
    }
}
