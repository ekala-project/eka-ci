//! GraphService tests for state tracking: the shared view is the authority,
//! changes are written behind, and nothing overwrites a live state with a
//! stale one.

use shared::types::{Drv, DrvBuildResult, DrvBuildState, DrvId};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::failure_tests::MockDb;
use super::{GraphCommand, GraphService, GraphServiceHandle};
use crate::graph::test_util::make_test_drv;

const DONE: DrvBuildState = DrvBuildState::Completed(DrvBuildResult::Success);

struct Harness {
    db: MockDb,
    handle: GraphServiceHandle,
    tx: mpsc::Sender<GraphCommand>,
}

async fn start(drvs: Vec<Drv>, refs: Vec<(DrvId, DrvId)>, capacity: usize) -> Harness {
    let db = MockDb::default();
    {
        let mut state = db.state();
        state.drvs = drvs;
        state.refs = refs;
    }
    let (tx, rx) = mpsc::channel(16);
    let service = GraphService::new(Box::new(db.clone()), rx, None, capacity)
        .await
        .unwrap();
    let handle = service.handle(tx.clone());
    tokio::spawn(service.run(CancellationToken::new()));
    Harness { db, handle, tx }
}

impl Harness {
    async fn insert(&self, drvs: Vec<Drv>, refs: Vec<(DrvId, DrvId)>) {
        {
            // The eval service writes the DB before the graph.
            let mut state = self.db.state();
            for drv in &drvs {
                if !state.drvs.iter().any(|d| d.drv_path == drv.drv_path) {
                    state.drvs.push(drv.clone());
                }
            }
            state.refs.extend(refs.iter().cloned());
        }
        let (response, rx) = oneshot::channel();
        let cmd = GraphCommand::InsertDrvs {
            drvs,
            refs,
            response,
        };
        self.tx.send(cmd).await.unwrap();
        rx.await.unwrap();
    }

    async fn propagate(&self, failed_drv: &DrvId) -> Vec<DrvId> {
        let (response, rx) = oneshot::channel();
        let cmd = GraphCommand::PropagateFailure {
            failed_drv: failed_drv.clone(),
            response,
        };
        self.tx.send(cmd).await.unwrap();
        rx.await.unwrap()
    }

    fn state(&self, id: &DrvId) -> Option<DrvBuildState> {
        self.handle.get_build_state(id)
    }
}

fn drv(tag: &str, state: DrvBuildState) -> (Drv, DrvId) {
    let drv = make_test_drv(tag, state);
    let id = drv.drv_path.clone();
    (drv, id)
}

#[tokio::test]
async fn restart_resets_transient_states_in_memory_and_db() {
    let (building, building_id) = drv("building", DrvBuildState::Building);
    let (buildable, buildable_id) = drv("buildable", DrvBuildState::Buildable);
    let (retry, retry_id) = drv("retry", DrvBuildState::FailedRetry);
    let h = start(vec![building, buildable, retry], vec![], 10).await;

    for id in [&building_id, &buildable_id] {
        assert_eq!(h.state(id), Some(DrvBuildState::Queued));
        assert_eq!(h.db.drv_state(id), Some(DrvBuildState::Queued));
    }
    // FailedRetry keeps its state and the attempt it used.
    assert_eq!(h.state(&retry_id), Some(DrvBuildState::FailedRetry));
    assert_eq!(h.handle.get_node(&retry_id).unwrap().failed_attempts, 1);
}

#[tokio::test]
async fn reinserting_a_resident_drv_keeps_its_live_state_and_edges() {
    let (dep, dep_id) = drv("dep", DONE);
    let (app, app_id) = drv("app", DrvBuildState::Queued);
    let edge = (app_id.clone(), dep_id.clone());
    let h = start(vec![dep, app.clone()], vec![edge.clone()], 10).await;
    let to_building = [DrvBuildState::Queued];
    h.handle
        .transition_from(&app_id, &to_building, DrvBuildState::Building)
        .unwrap();

    // A later eval reads the (lagging) DB row and inserts it again.
    h.insert(vec![app], vec![edge]).await;

    assert_eq!(h.state(&app_id), Some(DrvBuildState::Building));
    assert_eq!(h.handle.get_dependents_from_view(&dep_id), vec![app_id]);
}

#[tokio::test]
async fn transitions_are_written_behind_and_persist_waits_for_them() {
    let (x, x_id) = drv("x", DrvBuildState::Queued);
    let h = start(vec![x], vec![], 10).await;
    let queued = [DrvBuildState::Queued];
    h.handle
        .transition_from(&x_id, &queued, DrvBuildState::Buildable)
        .unwrap();
    h.handle.persist(vec![x_id.clone()]).await.unwrap();
    assert_eq!(h.db.drv_state(&x_id), Some(DrvBuildState::Buildable));
}

#[tokio::test]
async fn failure_does_not_propagate_through_a_succeeded_drv() {
    let (toolchain, toolchain_id) = drv("toolchain", DrvBuildState::Building);
    let (wrapper, wrapper_id) = drv("wrapper", DONE);
    let (app, app_id) = drv("app", DrvBuildState::Queued);
    let (other, other_id) = drv("other", DrvBuildState::Queued);
    let refs = vec![
        (wrapper_id.clone(), toolchain_id.clone()),
        (app_id.clone(), wrapper_id.clone()),
        (other_id.clone(), toolchain_id.clone()),
    ];
    let h = start(vec![toolchain, wrapper, app, other], refs, 10).await;
    let failed = DrvBuildState::Completed(DrvBuildResult::Failure);
    h.handle
        .transition(&toolchain_id, |_, _| Some(failed.clone()))
        .unwrap();

    assert_eq!(h.propagate(&toolchain_id).await, vec![other_id.clone()]);
    assert_eq!(h.state(&wrapper_id), Some(DONE));
    assert_eq!(h.state(&app_id), Some(DrvBuildState::Queued));
    assert_eq!(h.state(&other_id), Some(DrvBuildState::TransitiveFailure));
    assert_eq!(h.db.drv_state(&app_id), Some(DrvBuildState::Queued));
}

#[tokio::test]
async fn inserting_a_referrer_loads_its_evicted_dependency() {
    let (dep, dep_id) = drv("dep", DONE);
    let (filler, _) = drv("filler", DONE);
    let h = start(vec![dep, filler], vec![], 1).await;
    assert!(h.handle.get_node(&dep_id).is_none(), "dep must be evicted");

    let (app, app_id) = drv("app", DrvBuildState::Queued);
    h.insert(vec![app], vec![(app_id.clone(), dep_id.clone())])
        .await;

    assert_eq!(h.state(&dep_id), Some(DONE));
    assert!(h.handle.is_buildable(&app_id));
    assert_eq!(h.handle.get_dependents_from_view(&dep_id), vec![app_id]);
}

#[tokio::test]
async fn a_late_dependent_of_a_failed_drv_is_blocked_with_its_dependents() {
    let failed = DrvBuildState::Completed(DrvBuildResult::Failure);
    let (lib, lib_id) = drv("lib", failed);
    let h = start(vec![lib], vec![], 10).await;

    // A new eval brings `mid` (needs lib) and `app` (needs mid).
    let (mid, mid_id) = drv("mid", DrvBuildState::Queued);
    let (app, app_id) = drv("app", DrvBuildState::Queued);
    let refs = vec![
        (mid_id.clone(), lib_id.clone()),
        (app_id.clone(), mid_id.clone()),
    ];
    h.insert(vec![mid, app], refs).await;
    assert!(h.handle.has_failed_dependency(&mid_id));

    let blocked = h
        .handle
        .block_on_failed_dependencies(&mid_id)
        .await
        .unwrap();
    let blocked: std::collections::HashSet<_> = blocked.into_iter().collect();
    assert_eq!(blocked, [mid_id.clone(), app_id.clone()].into());
    assert_eq!(h.state(&app_id), Some(DrvBuildState::TransitiveFailure));
    assert_eq!(
        h.db.drv_state(&mid_id),
        Some(DrvBuildState::TransitiveFailure)
    );

    // Already blocked: nothing more to do.
    assert!(
        h.handle
            .block_on_failed_dependencies(&mid_id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_batch_into_a_full_cache_keeps_the_dependencies_of_pending_drvs() {
    let h = start(vec![], vec![], 2).await;
    // `dep` is inserted first and needed by nothing yet, so inserting the
    // rest of the batch pushes it out before the edges are known.
    let (dep, dep_id) = drv("dep", DONE);
    let (filler, _) = drv("filler", DONE);
    let (app, app_id) = drv("app", DrvBuildState::Queued);
    h.insert(
        vec![dep, filler, app],
        vec![(app_id.clone(), dep_id.clone())],
    )
    .await;

    assert_eq!(h.state(&dep_id), Some(DONE));
    assert!(h.handle.is_buildable(&app_id));
}
