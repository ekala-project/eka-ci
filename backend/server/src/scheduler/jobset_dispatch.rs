//! Queue the builds of a jobset's new or changed packages.
//!
//! Shared by every forge: GitHub calls it after creating its per-package
//! check runs, GitLab and Gitea after recording the jobset.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::IngressTask;
use crate::db::github::NewOrChangedJob;
use crate::db::model::DrvId;
use crate::graph::GraphServiceHandle;

/// Rounds of periodic re-dispatch, and the delay between them. Each round
/// re-runs `dry_run_realise`, which picks up dependencies built since.
const REDISPATCH_ROUNDS: usize = 30;
const REDISPATCH_INTERVAL: Duration = Duration::from_secs(180);

/// Send an ingress request for every changed job, preceded by one for each
/// of their direct dependencies, then keep re-dispatching in the background.
pub async fn dispatch_changed_builds(
    graph_handle: &GraphServiceHandle,
    ingress_sender: &mpsc::Sender<IngressTask>,
    changed_jobs: &[NewOrChangedJob],
) {
    debug!(
        "Dispatching {} ingress EvalRequests for new/changed packages",
        changed_jobs.len(),
    );
    let drv_ids: Vec<Arc<DrvId>> = changed_jobs
        .iter()
        .map(|j| Arc::new(j.drv_path.clone()))
        .collect();

    dispatch_dependencies(graph_handle, ingress_sender, &drv_ids).await;

    for drv_id in &drv_ids {
        let task = IngressTask::EvalRequest(Arc::clone(drv_id));
        if let Err(e) = ingress_sender.send(task).await {
            warn!(
                "Failed to send IngressTask for {}: {:?}",
                drv_id.store_path(),
                e
            );
            break;
        }
    }

    spawn_redispatch_loop(ingress_sender.clone(), drv_ids);
}

/// Dispatch the dependencies of the changed packages for substitution
/// checking. `batch_traverse` inserted them into the graph, but they are
/// still `Queued`; ingress must check whether they are cached so
/// `is_buildable` works for the changed packages.
async fn dispatch_dependencies(
    graph_handle: &GraphServiceHandle,
    ingress_sender: &mpsc::Sender<IngressTask>,
    drv_ids: &[Arc<DrvId>],
) {
    let mut dispatched = HashSet::new();
    for drv_id in drv_ids {
        let Ok(shared_id) = crate::graph_compat::to_shared_drv_id(drv_id) else {
            continue;
        };
        let Some(node) = graph_handle.get_node(&shared_id) else {
            continue;
        };
        for dep in node.dependencies.iter() {
            if !dispatched.insert(dep.clone()) {
                continue;
            }
            let Ok(server_dep) = crate::graph_compat::to_server_drv_id(dep) else {
                continue;
            };
            let task = IngressTask::EvalRequest(Arc::new(server_dep));
            if let Err(e) = ingress_sender.send(task).await {
                warn!("Failed to send dep IngressTask: {:?}", e);
            }
        }
    }
    debug!(
        "Dispatched {} unique dep EvalRequests for changed packages",
        dispatched.len(),
    );
}

/// Periodically re-dispatch changed packages to catch those whose
/// dependencies complete progressively through builds.
fn spawn_redispatch_loop(sender: mpsc::Sender<IngressTask>, drv_ids: Vec<Arc<DrvId>>) {
    crate::services::spawn_logged("re-dispatch-loop", async move {
        for round in 0..REDISPATCH_ROUNDS {
            tokio::time::sleep(REDISPATCH_INTERVAL).await;
            let mut any_queued = false;
            for drv_id in &drv_ids {
                let task = IngressTask::EvalRequest(Arc::clone(drv_id));
                if sender.send(task).await.is_ok() {
                    any_queued = true;
                }
            }
            if !any_queued {
                break;
            }
            debug!(
                "Re-dispatch round {} for {} changed packages",
                round + 1,
                drv_ids.len()
            );
        }
    });
}
