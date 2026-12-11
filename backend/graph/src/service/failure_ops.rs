//! Failure propagation, late blocking and clearing for [`GraphService`].

use std::collections::{HashSet, VecDeque};

use anyhow::Result;
use shared::types::{DrvBuildResult, DrvBuildState, DrvId};
use tracing::warn;

use super::GraphService;

/// States a failure never overwrites. A drv that succeeded has its
/// outputs; a failed or unsatisfiable one keeps its own verdict.
fn is_propagation_immune(state: &DrvBuildState) -> bool {
    matches!(
        state,
        DrvBuildState::Completed(_) | DrvBuildState::UnsatisfiableRequirements
    )
}

/// States of a dependency that will never succeed on its own: the drv
/// itself failed (a permanent failure, a non-retryable interruption, or
/// unsatisfiable requirements).
fn is_root_failure(state: &DrvBuildState) -> bool {
    matches!(
        state,
        DrvBuildState::Completed(DrvBuildResult::Failure)
            | DrvBuildState::Interrupted(_)
            | DrvBuildState::UnsatisfiableRequirements
    )
}

impl GraphService {
    /// The current state of `drv`: the shared view for a resident drv,
    /// the DB otherwise.
    async fn current_state(&self, drv: &DrvId) -> Result<Option<DrvBuildState>> {
        if let Some(node) = self.shared_view.get(drv) {
            return Ok(Some(node.build_state.clone()));
        }
        Ok(self.db.get_drv(drv).await?.map(|d| d.build_state))
    }

    /// Direct dependents of `drv`, from the graph or the DB.
    async fn dependents_of(&self, drv: &DrvId) -> Result<Vec<DrvId>> {
        match self.graph.get_node(drv) {
            Some(node) => Ok(node.dependents.clone()),
            None => self.db.get_drv_dependents(drv).await,
        }
    }

    /// `seeds` and their transitive dependents that need them, with their
    /// current states, excluding `failed_drv` itself.
    ///
    /// A drv that already succeeded (e.g. a cache hit whose build inputs
    /// were never built) does not need the failure, and neither does
    /// anything reached only through it, so the walk stops there. Walking
    /// through it used to fail drvs that were building with every
    /// dependency succeeded.
    ///
    /// Walks the in-memory `dependents` adjacency, falling back to the DB
    /// for drvs that are not resident, so failure still reaches drvs whose
    /// only path to `failed_drv` goes through an evicted node.
    async fn collect_needing(
        &self,
        failed_drv: &DrvId,
        seeds: Vec<DrvId>,
    ) -> Result<Vec<(DrvId, DrvBuildState)>> {
        let success = DrvBuildState::Completed(DrvBuildResult::Success);
        let mut visited: HashSet<DrvId> = HashSet::from([failed_drv.clone()]);
        let mut queue: VecDeque<DrvId> = seeds.into();
        let mut needing = Vec::new();

        while let Some(current) = queue.pop_front() {
            if !visited.insert(current.clone()) {
                continue;
            }
            let Some(state) = self.current_state(&current).await? else {
                continue;
            };
            if state == success {
                continue;
            }
            queue.extend(self.dependents_of(&current).await?);
            needing.push((current, state));
        }

        Ok(needing)
    }

    /// The permanent failures blocking `drv` through its direct deps: a
    /// failed dep itself, or the recorded blockers of a transitively failed
    /// dep (so blockers are always failed drvs).
    async fn failed_roots(&self, drv: &DrvId) -> Result<Vec<DrvId>> {
        let deps = self
            .graph
            .get_node(drv)
            .map(|node| node.dependencies.clone())
            .unwrap_or_default();
        let mut roots = HashSet::new();
        for dep in deps {
            match self.current_state(&dep).await? {
                Some(state) if is_root_failure(&state) => {
                    roots.insert(dep);
                },
                Some(DrvBuildState::TransitiveFailure) => {
                    let blockers = match self.graph.get_node(&dep) {
                        Some(node) => node.blocking_failures.iter().cloned().collect(),
                        None => self.db.get_failed_dependencies(&dep).await?,
                    };
                    if blockers.is_empty() {
                        warn!(
                            "{} is blocked but has no recorded blocker",
                            dep.store_path()
                        );
                    }
                    roots.extend(blockers);
                },
                _ => {},
            }
        }
        Ok(roots.into_iter().collect())
    }
}

/// Propagate the failure of `failed_drv` to the drvs that need it.
/// Returns the drvs marked `TransitiveFailure`.
pub(super) async fn propagate_failure(
    service: &mut GraphService,
    failed_drv: &DrvId,
) -> Result<Vec<DrvId>> {
    let seeds = service.dependents_of(failed_drv).await?;
    mark_needing(service, failed_drv, seeds).await
}

/// Block a `Queued` drv whose dependencies include a failure, together
/// with the drvs that need it, on the root failures. Returns the drvs
/// marked `TransitiveFailure` (empty if `drv` is not `Queued` or has no
/// failed dependency).
///
/// Propagation only reaches the dependents a drv has when it fails: a drv
/// first seen later (a new eval whose closure holds a drv that already
/// failed) would otherwise wait forever for a dependency that cannot build.
pub(super) async fn block_on_failed_dependencies(
    service: &mut GraphService,
    drv: &DrvId,
) -> Result<Vec<DrvId>> {
    if service.shared_view.get(drv).map(|n| n.build_state.clone()) != Some(DrvBuildState::Queued) {
        return Ok(Vec::new());
    }
    let mut marked = Vec::new();
    for root in service.failed_roots(drv).await? {
        for blocked in mark_needing(service, &root, vec![drv.clone()]).await? {
            if !marked.contains(&blocked) {
                marked.push(blocked);
            }
        }
    }
    Ok(marked)
}

/// Mark `seeds` and the drvs that need them `TransitiveFailure`, blocked
/// by `failed_drv`, skipping immune states. Returns the marked drvs.
async fn mark_needing(
    service: &mut GraphService,
    failed_drv: &DrvId,
    seeds: Vec<DrvId>,
) -> Result<Vec<DrvId>> {
    let needing = service.collect_needing(failed_drv, seeds).await?;
    let mut marked = Vec::new();
    let mut resident = Vec::new();
    for (drv, state) in needing {
        if is_propagation_immune(&state) {
            continue;
        }
        if !service.graph.nodes.contains(&drv) {
            marked.push(drv);
            continue;
        }
        if mark_blocked(service, &drv) {
            resident.push(drv.clone());
            marked.push(drv);
        }
    }
    service
        .graph
        .mark_transitively_failed(failed_drv, &resident);

    // Non-resident drvs get their state here; resident ones are also
    // written behind by the state sync.
    if !marked.is_empty() {
        service
            .db
            .insert_transitive_failures(failed_drv, &marked)
            .await?;
    }
    Ok(marked)
}

/// Compare-and-set a resident drv to `TransitiveFailure` unless its state
/// is immune. Returns whether it is now blocked.
fn mark_blocked(service: &GraphService, drv: &DrvId) -> bool {
    service
        .transition(drv, |state, _| {
            (!is_propagation_immune(state)).then_some(DrvBuildState::TransitiveFailure)
        })
        .is_some()
}

/// Clear the failure of `formerly_failed` (it succeeded or is rebuilt).
/// Returns the drvs that no longer have any blocker and are `Queued` again.
pub(super) async fn clear_failure(
    service: &mut GraphService,
    formerly_failed: &DrvId,
) -> Result<Vec<DrvId>> {
    let candidates = service.graph.clear_failure(formerly_failed);
    let unblocked: Vec<DrvId> = candidates
        .into_iter()
        .filter(|drv| {
            service
                .transition(drv, |state, _| {
                    (*state == DrvBuildState::TransitiveFailure).then_some(DrvBuildState::Queued)
                })
                .is_some()
        })
        .collect();

    // Persist clearing of transitive failures to database
    service
        .db
        .clear_transitive_failures(formerly_failed)
        .await?;

    Ok(unblocked)
}
