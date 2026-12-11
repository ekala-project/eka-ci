//! The periodic safety-net sweep and the startup re-check, plus a report
//! of why nothing can build when the scheduler stalls.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use shared::types::{DrvBuildState as SharedState, DrvId as SharedDrvId};
use tracing::{info, warn};

use super::{BuildabilityQueue, IngressWorker};
use crate::graph::GraphServiceHandle;
use crate::graph_compat;

/// Example drvs named in a stall report.
const STALL_EXAMPLES: usize = 5;

/// Drvs that need a re-check: a `Queued` or `FailedRetry` drv whose
/// dependencies have all succeeded (to dispatch), and a `Queued` drv with
/// a failed dependency (to block). Dispatched and building drvs are not
/// included: they are already on their way.
pub fn recheck_candidates(graph_handle: &GraphServiceHandle) -> Vec<SharedDrvId> {
    graph_handle
        .shared_view()
        .iter()
        .filter(|e| match e.value().build_state {
            SharedState::Queued => {
                graph_handle.is_buildable(e.key()) || graph_handle.has_failed_dependency(e.key())
            },
            SharedState::FailedRetry => graph_handle.is_buildable(e.key()),
            _ => false,
        })
        .map(|e| e.key().clone())
        .collect()
}

/// Queue a re-check of every candidate; returns how many were not already
/// pending.
pub fn queue_rechecks(
    graph_handle: &GraphServiceHandle,
    buildability: &BuildabilityQueue,
) -> usize {
    let pending_before = buildability.len();
    for shared_id in recheck_candidates(graph_handle) {
        match graph_compat::to_server_drv_id(&shared_id) {
            Ok(server_id) => buildability.push(Arc::new(server_id)),
            Err(e) => warn!("re-check of {:?} skipped: {:?}", shared_id, e),
        }
    }
    buildability.len().saturating_sub(pending_before)
}

impl IngressWorker {
    /// Periodic safety net: queue a re-check of every drv that should be
    /// dispatched or blocked (see [`recheck_candidates`]). Re-checks are
    /// never lost, so in steady state this only finds drvs nothing else
    /// re-checks: the leaves of a newly traversed closure.
    ///
    /// `Buildable` drvs are not swept: they are in the build queue already.
    /// Sweeping them re-sent every dispatched drv to the builders once a
    /// minute (tens of thousands at a time), and the duplicates started
    /// second builds of drvs that were already building.
    pub(super) async fn sweep_buildable_drvs(&self) {
        let queued = queue_rechecks(&self.graph_handle, &self.buildability);
        if queued > 0 {
            info!("buildability sweep queued {} re-checks", queued);
        }
        self.report_if_stalled();
    }

    /// When drvs are still queued but none is dispatched or building, log
    /// what they are waiting on. Such a stall used to be invisible.
    fn report_if_stalled(&self) {
        if !self.buildability.is_empty() || !self.evals.is_empty() {
            return;
        }
        let Some(queued) = stalled_drvs(&self.graph_handle) else {
            return;
        };
        let report = StallReport::of(&self.graph_handle, &queued);
        warn!(
            "scheduler stalled: {} queued drvs and nothing dispatched or building; their \
             unfinished dependencies by state: {:?}; {} dependencies missing from the graph \
             (e.g. {:?})",
            queued.len(),
            report.blockers_by_state,
            report.missing.len(),
            report
                .missing
                .iter()
                .take(STALL_EXAMPLES)
                .collect::<Vec<_>>(),
        );
    }
}

/// The `Queued` drvs, if there are some and no drv is dispatched,
/// building or waiting for its retry.
fn stalled_drvs(graph_handle: &GraphServiceHandle) -> Option<Vec<SharedDrvId>> {
    let mut queued = Vec::new();
    for entry in graph_handle.shared_view().iter() {
        match entry.value().build_state {
            SharedState::Queued => queued.push(entry.key().clone()),
            SharedState::Buildable | SharedState::Building | SharedState::FailedRetry => {
                return None;
            },
            _ => {},
        }
    }
    (!queued.is_empty()).then_some(queued)
}

/// What stalled drvs are waiting on.
struct StallReport {
    blockers_by_state: BTreeMap<String, usize>,
    missing: HashSet<String>,
}

impl StallReport {
    fn of(graph_handle: &GraphServiceHandle, queued: &[SharedDrvId]) -> Self {
        let mut report = Self {
            blockers_by_state: BTreeMap::new(),
            missing: HashSet::new(),
        };
        for drv in queued {
            for (dep, state) in graph_handle.blocking_deps(drv) {
                match state {
                    Some(state) => {
                        *report
                            .blockers_by_state
                            .entry(format!("{state:?}"))
                            .or_default() += 1;
                    },
                    None => {
                        report.missing.insert(dep.store_path());
                    },
                }
            }
        }
        report
    }
}
