//! Command handling for [`GraphService`].

use std::collections::HashSet;

use shared::types::{DrvBuildResult, DrvBuildState, DrvId};
use tokio::sync::oneshot;
use tracing::{debug, error, warn};

use super::{GraphCommand, GraphService, failure_ops, operations};
use crate::graph::BuildGraph;

/// Send a command's reply, logging if the caller has gone away.
fn reply<T>(response: oneshot::Sender<T>, value: T, command: &str) {
    if response.send(value).is_err() {
        warn!("{} caller dropped the response oneshot", command);
    }
}

impl GraphService {
    /// Handle a single command
    pub(super) async fn handle_command(&mut self, command: GraphCommand) -> anyhow::Result<()> {
        use GraphCommand::*;
        match command {
            UpdateState {
                drv_id,
                new_state,
                response,
            } => self.force_state(&drv_id, new_state, response).await?,
            PersistStates { drvs, response } => {
                let result = self.sync_states(&drvs).await;
                reply(response, result, "PersistStates");
            },
            InsertDrvs {
                drvs,
                refs,
                response,
            } => {
                debug!("InsertDrvs: {} drvs, {} refs", drvs.len(), refs.len());
                self.insert_drvs(drvs, refs).await?;
                reply(response, (), "InsertDrvs");
            },
            PropagateFailure {
                failed_drv,
                response,
            } => {
                debug!("PropagateFailure: {:?}", failed_drv);
                let blocked = failure_ops::propagate_failure(self, &failed_drv).await?;
                reply(response, blocked, "PropagateFailure");
            },
            BlockOnFailedDeps { drv_id, response } => {
                debug!("BlockOnFailedDeps: {:?}", drv_id);
                let blocked = failure_ops::block_on_failed_dependencies(self, &drv_id).await?;
                reply(response, blocked, "BlockOnFailedDeps");
            },
            ClearFailure {
                formerly_failed,
                response,
            } => {
                debug!("ClearFailure: {:?}", formerly_failed);
                let unblocked = failure_ops::clear_failure(self, &formerly_failed).await?;
                reply(response, unblocked, "ClearFailure");
            },
            command => self.handle_query(command).await,
        }
        Ok(())
    }

    /// Handle a read-only command.
    async fn handle_query(&mut self, command: GraphCommand) {
        use GraphCommand::*;
        match command {
            GetBuildableDrvs { response } => {
                let drvs = self.drvs_in_state(&DrvBuildState::Buildable).await;
                reply(response, drvs, "GetBuildableDrvs");
            },
            GetAllFailedDrvs { response } => {
                let failed = DrvBuildState::Completed(DrvBuildResult::Failure);
                let drvs = self.drvs_in_state(&failed).await;
                reply(response, drvs, "GetAllFailedDrvs");
            },
            GetDependents { drv_id, response } => {
                let drvs = self.loaded_query(&drv_id, BuildGraph::get_dependents).await;
                reply(response, drvs, "GetDependents");
            },
            GetDependencies { drv_id, response } => {
                let drvs = self
                    .loaded_query(&drv_id, BuildGraph::get_dependencies)
                    .await;
                reply(response, drvs, "GetDependencies");
            },
            GetFailedDependencies { drv_id, response } => {
                let query = BuildGraph::get_failed_dependencies;
                let drvs = self.loaded_query(&drv_id, query).await;
                reply(response, drvs, "GetFailedDependencies");
            },
            ReverseReachableFromSet { seeds, response } => {
                debug!("ReverseReachableFromSet: {} seeds", seeds.len());
                self.load_seeds(&seeds).await;
                let reachable: HashSet<DrvId> = self.graph.reverse_reachable_from_set(&seeds);
                reply(response, reachable, "ReverseReachableFromSet");
            },
            BlastRadiusPerSeed { seeds, response } => {
                debug!("BlastRadiusPerSeed: {} seeds", seeds.len());
                self.load_seeds(&seeds).await;
                let radii = self.graph.blast_radius_per_seed(&seeds);
                reply(response, radii, "BlastRadiusPerSeed");
            },
            UpdateState { .. }
            | PersistStates { .. }
            | InsertDrvs { .. }
            | PropagateFailure { .. }
            | BlockOnFailedDeps { .. }
            | ClearFailure { .. } => unreachable!("handled by handle_command"),
        }
    }

    /// Set a drv's state unconditionally, persist it, then reply.
    async fn force_state(
        &mut self,
        drv_id: &DrvId,
        state: DrvBuildState,
        response: Option<oneshot::Sender<()>>,
    ) -> anyhow::Result<()> {
        debug!("UpdateState: {:?} -> {:?}", drv_id, state);
        if let Some(mut node) = self.shared_view.get_mut(drv_id) {
            node.failed_attempts = u8::from(state == DrvBuildState::FailedRetry);
            node.build_state = state.clone();
        }
        operations::update_state(drv_id, state, &mut self.graph, self.db.as_ref()).await?;
        if let Some(response) = response {
            reply(response, (), "UpdateState");
        }
        Ok(())
    }

    /// Insert drvs and edges, then refresh the metrics.
    async fn insert_drvs(
        &mut self,
        drvs: Vec<shared::types::Drv>,
        refs: Vec<(DrvId, DrvId)>,
    ) -> anyhow::Result<()> {
        operations::insert_drvs(self, drvs, refs).await?;
        self.refresh_metrics();
        Ok(())
    }

    /// The drvs in `state`, after writing pending state changes so the
    /// index is current.
    async fn drvs_in_state(&mut self, state: &DrvBuildState) -> Vec<DrvId> {
        self.sync_all_pending().await;
        self.graph.get_drvs_by_state(state)
    }

    /// Ensure `drv_id` is resident (reloading it if evicted) and run
    /// `query` against the graph. A drv missing from the DB yields the
    /// default (empty) answer.
    async fn loaded_query<T: Default>(
        &mut self,
        drv_id: &DrvId,
        query: impl FnOnce(&BuildGraph, &DrvId) -> T,
    ) -> T {
        let answer = match self.load(drv_id).await {
            Ok(_) => query(&self.graph, drv_id),
            Err(e) => {
                error!("Failed to load {:?} for a graph query: {:?}", drv_id, e);
                T::default()
            },
        };
        if self.metrics.is_some() {
            self.refresh_metrics();
        }
        answer
    }

    /// Best-effort reload of each seed; a seed missing from the DB simply
    /// contributes nothing to the BFS (matches `BuildGraph` semantics).
    async fn load_seeds(&mut self, seeds: &[DrvId]) {
        for seed in seeds {
            if let Err(e) = self.load(seed).await {
                debug!("ensure_loaded skipped {:?}: {:?}", seed, e);
            }
        }
        if self.metrics.is_some() {
            self.refresh_metrics();
        }
    }

    /// Ensure `drv_id` is resident, reloading it from the DB if evicted.
    /// Returns whether it was reloaded.
    pub(super) async fn load(&mut self, drv_id: &DrvId) -> anyhow::Result<bool> {
        operations::ensure_loaded(
            drv_id,
            &mut self.graph,
            &self.shared_view,
            &mut self.last_accessed,
            &mut self.ref_counts,
            self.db.as_ref(),
            self.metrics.as_deref(),
        )
        .await
    }
}
