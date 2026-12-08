//! Queue the builds of a jobset's new or changed packages.
//!
//! Shared by every forge: GitHub calls it after creating its per-package
//! check runs, GitLab and Gitea after recording the jobset.
//!
//! Everything here pushes into the ingress [`EvalQueue`], which never
//! blocks. The forge services are serial, and ingress waits on them
//! indirectly (ingress -> recorder -> forge service), so a blocking send to
//! ingress from a forge service can deadlock the whole scheduler.

use std::sync::Arc;
use std::time::Duration;

use tracing::debug;

use super::EvalQueue;
use crate::db::github::NewOrChangedJob;
use crate::db::model::DrvId;
use crate::graph::GraphServiceHandle;

/// Rounds of periodic re-dispatch, and the delay between them. Each round
/// re-runs `dry_run_realise`, which picks up dependencies built since.
const REDISPATCH_ROUNDS: usize = 30;
const REDISPATCH_INTERVAL: Duration = Duration::from_secs(180);

/// Queue an eval request for every changed job, preceded by one for each
/// of their direct dependencies, then keep re-dispatching the unfinished
/// ones in the background.
pub fn dispatch_changed_builds(
    graph_handle: &GraphServiceHandle,
    eval_queue: &EvalQueue,
    changed_jobs: &[NewOrChangedJob],
) {
    let drv_ids: Vec<Arc<DrvId>> = changed_jobs
        .iter()
        .map(|j| Arc::new(j.drv_path.clone()))
        .collect();

    dispatch_dependencies(graph_handle, eval_queue, &drv_ids);
    for drv_id in &drv_ids {
        eval_queue.push(Arc::clone(drv_id));
    }
    debug!(
        "Queued eval requests for {} changed packages and their deps ({} pending)",
        drv_ids.len(),
        eval_queue.len(),
    );

    spawn_redispatch_loop(graph_handle.clone(), eval_queue.clone(), drv_ids);
}

/// Queue the dependencies of the changed packages for substitution
/// checking. `batch_traverse` inserted them into the graph, but they are
/// still `Queued`; ingress must check whether they are cached so
/// `is_buildable` works for the changed packages. The queue is FIFO and
/// deduplicated, so queueing them first keeps that order.
fn dispatch_dependencies(
    graph_handle: &GraphServiceHandle,
    eval_queue: &EvalQueue,
    drv_ids: &[Arc<DrvId>],
) {
    for drv_id in drv_ids {
        let Ok(shared_id) = crate::graph_compat::to_shared_drv_id(drv_id) else {
            continue;
        };
        let Some(node) = graph_handle.get_node(&shared_id) else {
            continue;
        };
        for dep in node.dependencies.iter() {
            if let Ok(server_dep) = crate::graph_compat::to_server_drv_id(dep) {
                eval_queue.push(Arc::new(server_dep));
            }
        }
    }
}

/// Periodically re-queue the changed packages that have not finished yet,
/// to catch those whose deps become available progressively. Stops once
/// every package is in a terminal state.
fn spawn_redispatch_loop(
    graph_handle: GraphServiceHandle,
    eval_queue: EvalQueue,
    drv_ids: Vec<Arc<DrvId>>,
) {
    crate::services::spawn_logged("re-dispatch-loop", async move {
        for round in 0..REDISPATCH_ROUNDS {
            tokio::time::sleep(REDISPATCH_INTERVAL).await;
            let mut pending = 0usize;
            for drv_id in drv_ids.iter().filter(|d| !is_terminal(&graph_handle, d)) {
                eval_queue.push(Arc::clone(drv_id));
                pending += 1;
            }
            if pending == 0 {
                break;
            }
            debug!(
                "Re-dispatch round {} for {} of {} changed packages",
                round + 1,
                pending,
                drv_ids.len()
            );
        }
    });
}

/// Whether the graph holds `drv_id` in a terminal state. A drv the graph
/// does not know about is treated as unfinished, so ingress decides.
fn is_terminal(graph_handle: &GraphServiceHandle, drv_id: &DrvId) -> bool {
    crate::graph_compat::to_shared_drv_id(drv_id)
        .ok()
        .and_then(|id| graph_handle.get_build_state(&id))
        .is_some_and(|state| state.is_terminal())
}
