//! Operator-requested rebuilds of failed drvs.

use anyhow::Context;
use shared::types::{DrvBuildResult, DrvBuildState as SharedState};
use tracing::{debug, warn};

use super::IngressWorker;
use crate::db::model::drv_id::DrvId;
use crate::graph_compat;

impl IngressWorker {
    /// Rebuild a failed drv by resetting it to Queued with a fresh retry
    /// budget. Its failed dependencies are rebuilt first.
    ///
    /// Transitive-failure cleanup happens in the graph service's
    /// `ClearFailure` command when the drv succeeds.
    pub(super) async fn handle_rebuild_failed_task(&self, drv_id: &DrvId) -> anyhow::Result<()> {
        debug!("Attempting to rebuild failed drv: {:?}", drv_id);

        let shared_id = graph_compat::to_shared_drv_id(drv_id)?;
        let node = self
            .graph_handle
            .get_node(&shared_id)
            .context("drv not found")?;
        if !is_rebuildable(&node.build_state) {
            warn!(
                "{:?} is not in a failed state (current state: {:?}), cannot rebuild",
                drv_id, node.build_state
            );
            return Ok(());
        }

        let failed_deps = self
            .graph_handle
            .get_failed_dependencies(&shared_id)
            .await?;
        for dep in &failed_deps {
            let server_dep = graph_compat::to_server_drv_id(dep)?;
            debug!(
                "{:?} has failed dependency {:?}, rebuilding it first",
                drv_id, server_dep
            );
            Box::pin(self.handle_rebuild_failed_task(&server_dep)).await?;
        }

        let reset = self.graph_handle.transition(&shared_id, |state, attempts| {
            is_rebuildable(state).then(|| {
                *attempts = 0;
                SharedState::Queued
            })
        });
        if reset.is_some() {
            self.graph_handle.persist(vec![shared_id]).await?;
            self.dispatch_if_ready(drv_id).await?;
            debug!("{:?} has been reset and re-queued", drv_id);
        }
        Ok(())
    }

    /// Rebuild all failed drvs in the system
    pub(super) async fn handle_rebuild_all_failed_task(&self) -> anyhow::Result<()> {
        debug!("Rebuilding all failed drvs");

        let failed_drvs = self.graph_handle.get_all_failed_drvs().await?;
        debug!("Found {} failed drvs to rebuild", failed_drvs.len());

        for shared_drv_id in &failed_drvs {
            let server_drv_id = graph_compat::to_server_drv_id(shared_drv_id)?;
            self.handle_rebuild_failed_task(&server_drv_id).await?;
        }

        Ok(())
    }
}

/// States an operator can rebuild a drv from.
fn is_rebuildable(state: &SharedState) -> bool {
    matches!(
        state,
        SharedState::Completed(DrvBuildResult::Failure)
            | SharedState::TransitiveFailure
            | SharedState::FailedRetry
    )
}
