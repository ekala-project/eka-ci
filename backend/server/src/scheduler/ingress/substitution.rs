//! Cache-hit short-circuit: mark substitutable drvs `Completed(Success)`
//! without sending them to a builder.
//!
//! `nix-store --realise --dry-run <root>` only describes what realising
//! the root needs. When the root is substitutable, that is the root's
//! runtime closure (`will_fetch`): its build-time dependencies are not
//! needed, so nix never lists them, whether or not they are built or
//! cached. A dependency's absence from `will_build` therefore says nothing
//! about it. A dependency is marked cached only if every one of its
//! outputs is already valid locally or is about to be fetched for the
//! root; otherwise it keeps its state and gets built like any other drv.
//!
//! Marking every non-`will_build` dependency instead made uncached
//! toolchain drvs (e.g. `clang`) look successful, so trivial referrers
//! (`clang-wrapper`) were dispatched and their `nix-build` silently built
//! the whole toolchain until the no-output timeout killed it.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use anyhow::Context;
use shared::types::DrvId as SharedDrvId;
use tracing::{debug, warn};

use super::IngressWorker;
use crate::db::model::build_event::{DrvBuildResult, DrvBuildState};
use crate::db::model::drv_id;
use crate::graph_compat;
use crate::nix::DryRunReport;
use crate::scheduler::recorder::RecorderTask;

impl IngressWorker {
    /// Run `nix-store --realise --dry-run` against `drv_id`. If the drv is
    /// already available (locally or via any configured substituter), mark
    /// it and every dependency whose outputs are available as
    /// `Completed(Success)` via the recorder.
    ///
    /// Returns `Ok(true)` iff the root drv was a cache hit (and the caller
    /// should skip queuing a real build).
    pub(super) async fn handle_check_substitution_task(
        &self,
        drv_id: &drv_id::DrvId,
    ) -> anyhow::Result<bool> {
        let report = crate::nix::dry_run_realise(drv_id).await?;
        if !report.is_cached_path(&drv_id.store_path()) {
            return Ok(false);
        }
        self.handle_check_substitution_task_with_report(drv_id, &report)
            .await?;
        Ok(true)
    }

    /// Mark the cached root and its available dependencies as Completed,
    /// using a pre-computed dry-run report for the root.
    pub(super) async fn handle_check_substitution_task_with_report(
        &self,
        drv_id: &drv_id::DrvId,
        report: &DryRunReport,
    ) -> anyhow::Result<()> {
        let root = graph_compat::to_shared_drv_id(drv_id)?;
        self.mark_cached_from(vec![root.clone()], &root, report)
            .await
    }

    /// Mark the dependencies of `drv_id` whose outputs are available as
    /// Completed, using the dry-run report of `drv_id` (which is not itself
    /// cached). Used when only `drv_id` needs building.
    pub(super) async fn mark_available_dependencies(
        &self,
        drv_id: &drv_id::DrvId,
        report: &DryRunReport,
    ) -> anyhow::Result<()> {
        let root = graph_compat::to_shared_drv_id(drv_id)?;
        let deps = self
            .graph_handle
            .get_node(&root)
            .map(|node| node.dependencies.to_vec())
            .unwrap_or_default();
        self.mark_cached_from(deps, &root, report).await
    }

    /// BFS through the in-memory graph (populated by batch_traverse) from
    /// `start`, recording each available drv as a cache hit. The walk
    /// stops at drvs that are not marked: an unavailable drv's own
    /// dependencies are not needed by the root.
    async fn mark_cached_from(
        &self,
        start: Vec<SharedDrvId>,
        root: &SharedDrvId,
        report: &DryRunReport,
    ) -> anyhow::Result<()> {
        let root = root.clone();
        let mut queue = VecDeque::from(start);
        let mut visited = HashSet::new();

        while let Some(shared_id) = queue.pop_front() {
            if !visited.insert(shared_id.clone()) {
                continue;
            }
            if !self.should_mark_cached(&shared_id, &root, report).await {
                continue;
            }
            self.record_cache_hit(&shared_id).await?;

            if let Some(node) = self.graph_handle.get_node(&shared_id) {
                let unvisited = node.dependencies.iter().filter(|d| !visited.contains(*d));
                queue.extend(unvisited.cloned());
            }
        }

        debug!(
            "substitution BFS for {}: visited {} drvs",
            root.store_path(),
            visited.len()
        );
        Ok(())
    }

    /// Whether `drv` should be recorded as a cache hit for `root`'s report.
    async fn should_mark_cached(
        &self,
        drv: &SharedDrvId,
        root: &SharedDrvId,
        report: &DryRunReport,
    ) -> bool {
        if report.will_build.contains(&drv.store_path()) {
            return false;
        }
        if let Some(state) = self.graph_handle.get_build_state(drv) {
            let state = crate::db::graph_impl::convert_build_state_back(&state);
            if state.is_terminal() || matches!(state, DrvBuildState::Building) {
                return false;
            }
        }
        // The report is about the root itself; dependencies need their
        // outputs checked (see the module docs).
        drv == root || self.outputs_available(drv, report).await
    }

    /// True iff every output of `drv` is valid in the local store or is in
    /// the report's fetch set. Unknown outputs (floating CA drvs) and store
    /// errors count as unavailable: the drv is then built normally.
    async fn outputs_available(&self, drv: &SharedDrvId, report: &DryRunReport) -> bool {
        let drv_path = drv.store_path();
        let outputs = match self.store.query_derivation_output_map(&drv_path).await {
            Ok(outputs) => outputs,
            Err(e) => {
                warn!("output map query failed for {}: {:#}", drv_path, e);
                return false;
            },
        };
        if outputs.is_empty() {
            return false;
        }
        for path in outputs.values() {
            // The daemon store returns basenames; the report has full paths.
            let path = if path.starts_with('/') {
                path.clone()
            } else {
                format!("/nix/store/{path}")
            };
            if report.will_fetch.contains(&path) {
                continue;
            }
            match self.store.is_valid_path(&path).await {
                Ok(true) => {},
                Ok(false) => return false,
                Err(e) => {
                    warn!("validity check failed for {}: {:#}", path, e);
                    return false;
                },
            }
        }
        true
    }

    /// Send a `Completed(Success)` for `drv` to the recorder.
    async fn record_cache_hit(&self, drv: &SharedDrvId) -> anyhow::Result<()> {
        let Ok(server_id) = graph_compat::to_server_drv_id(drv) else {
            return Ok(());
        };
        let task = RecorderTask {
            derivation: Arc::new(server_id),
            result: DrvBuildState::Completed(DrvBuildResult::Success),
        };
        self.recorder_sender
            .send(task)
            .await
            .context("recorder channel closed while recording cache hit")
    }
}
