//! Tests for ingress dispatch: a drv is dispatched at most once per
//! Queued/FailedRetry -> Buildable transition, and re-checks of drvs that
//! are dispatched, building or finished are no-ops.

use std::str::FromStr;
use std::sync::Arc;

use graph::{CachedNode, GraphService, GraphServiceHandle};
use shared::types::{DrvBuildResult, DrvBuildState as SharedState, DrvId as SharedDrvId};
use tokio::sync::mpsc;

use super::substitution_tests::FakeStore;
use super::{BuildabilityQueue, EvalQueue, IngressWorker, sweep};
use crate::db::DbService;
use crate::db::model::build_event::DrvBuildState;
use crate::scheduler::build::{BuildRequest, BuilderCapabilities, BuilderFeatureSnapshot};
use crate::scheduler::recorder::RecorderTask;
use crate::services::TaskJournal;

const DONE: SharedState = SharedState::Completed(DrvBuildResult::Success);

fn drv(name: &str) -> SharedDrvId {
    const NIX_BASE32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let hash: String = name
        .bytes()
        .map(|b| char::from(NIX_BASE32[usize::from(b) % NIX_BASE32.len()]))
        .chain(std::iter::repeat('0'))
        .take(32)
        .collect();
    SharedDrvId::from_str(&format!("/nix/store/{hash}-{name}.drv")).unwrap()
}

struct Harness {
    worker: IngressWorker,
    graph: GraphServiceHandle,
    builds: mpsc::Receiver<BuildRequest>,
    recorded: mpsc::Receiver<RecorderTask>,
}

async fn harness() -> Harness {
    let db = DbService::new_in_memory().await.unwrap();
    let (graph_tx, graph_rx) = mpsc::channel(8);
    let service = GraphService::new(Box::new(db.clone()), graph_rx, None, 100)
        .await
        .unwrap();
    let graph = service.handle(graph_tx);
    let (buildable_sender, builds) = mpsc::channel(16);
    let (recorder_sender, recorded) = mpsc::channel(16);
    let (_requests, request_receiver) = mpsc::channel(1);
    let x86 = BuilderCapabilities {
        platform: "x86_64-linux".into(),
        supported_features: Vec::new(),
        mandatory_features: Vec::new(),
    };
    let worker = IngressWorker {
        request_receiver,
        buildable_sender,
        recorder_sender,
        graph_handle: graph.clone(),
        journal: TaskJournal::new(db.pool.clone(), "ingress-test"),
        builder_features: BuilderFeatureSnapshot::new(vec![x86]),
        buildability: BuildabilityQueue::new(),
        evals: EvalQueue::new(),
        store: Arc::new(FakeStore::default()),
    };
    Harness {
        worker,
        graph,
        builds,
        recorded,
    }
}

impl Harness {
    /// Add `name` in `state`, depending on `deps`.
    fn add(&self, name: &str, state: SharedState, deps: &[&str]) -> SharedDrvId {
        let id = drv(name);
        let node = CachedNode {
            drv_id: id.clone(),
            system: "x86_64-linux".into(),
            required_system_features: None,
            is_fod: false,
            failed_attempts: u8::from(state == SharedState::FailedRetry),
            build_state: state,
            dependencies: deps.iter().map(|d| drv(d)).collect(),
            dependents: Vec::new().into(),
        };
        self.graph.shared_view().insert(id.clone(), node);
        id
    }

    async fn check(&self, id: &SharedDrvId) {
        let server_id = crate::graph_compat::to_server_drv_id(id).unwrap();
        self.worker.dispatch_if_ready(&server_id).await.unwrap();
    }

    fn state(&self, id: &SharedDrvId) -> SharedState {
        self.graph.get_build_state(id).unwrap()
    }

    fn dispatched(&mut self) -> Vec<String> {
        let mut drvs = Vec::new();
        while let Ok(BuildRequest(drv)) = self.builds.try_recv() {
            drvs.push(drv.drv_path.store_path());
        }
        drvs
    }

    fn recorded(&mut self) -> Vec<DrvBuildState> {
        let mut results = Vec::new();
        while let Ok(task) = self.recorded.try_recv() {
            results.push(task.result);
        }
        results
    }
}

#[tokio::test]
async fn a_ready_drv_is_dispatched_once_however_often_it_is_rechecked() {
    let mut h = harness().await;
    h.add("dep", DONE, &[]);
    let app = h.add("app", SharedState::Queued, &["dep"]);

    h.check(&app).await;
    h.check(&app).await;
    assert_eq!(h.state(&app), SharedState::Buildable);
    assert_eq!(h.dispatched(), vec![app.store_path()]);

    // Re-checks while it builds or after it finished do nothing either.
    for state in [SharedState::Building, DONE] {
        h.graph.transition(&app, |_, _| Some(state.clone()));
        h.check(&app).await;
        assert_eq!(h.state(&app), state);
        assert!(h.dispatched().is_empty());
    }
}

#[tokio::test]
async fn a_drv_waiting_on_its_dependencies_is_not_dispatched() {
    let mut h = harness().await;
    h.add("dep", SharedState::Building, &[]);
    let app = h.add("app", SharedState::Queued, &["dep"]);

    h.check(&app).await;
    assert_eq!(h.state(&app), SharedState::Queued);
    assert!(h.dispatched().is_empty());
    assert!(h.recorded().is_empty());
}

#[tokio::test]
async fn a_retry_is_dispatched_with_its_budget_spent() {
    let mut h = harness().await;
    let retry = h.add("retry", SharedState::FailedRetry, &[]);

    h.check(&retry).await;
    assert_eq!(h.state(&retry), SharedState::Buildable);
    assert_eq!(h.graph.get_node(&retry).unwrap().failed_attempts, 1);
    assert_eq!(h.dispatched(), vec![retry.store_path()]);
}

#[tokio::test]
async fn a_queued_drv_with_a_failed_dependency_is_sent_to_be_blocked() {
    let mut h = harness().await;
    h.add("lib", SharedState::Completed(DrvBuildResult::Failure), &[]);
    let app = h.add("app", SharedState::Queued, &["lib"]);

    h.check(&app).await;
    assert_eq!(h.recorded(), vec![DrvBuildState::TransitiveFailure]);
    assert!(h.dispatched().is_empty());
}

#[tokio::test]
async fn a_drv_no_builder_can_build_is_unsatisfiable() {
    let mut h = harness().await;
    let arm = drv("arm");
    let mut node = CachedNode {
        drv_id: arm.clone(),
        system: "aarch64-linux".into(),
        required_system_features: None,
        is_fod: false,
        build_state: SharedState::Queued,
        dependencies: Vec::new().into(),
        dependents: Vec::new().into(),
        failed_attempts: 0,
    };
    h.graph.shared_view().insert(arm.clone(), node.clone());
    h.check(&arm).await;
    assert_eq!(h.recorded(), vec![DrvBuildState::UnsatisfiableRequirements]);

    node.system = "x86_64-linux".into();
    node.required_system_features = Some("kvm".into());
    h.graph.shared_view().insert(arm.clone(), node);
    h.check(&arm).await;
    assert_eq!(h.recorded(), vec![DrvBuildState::UnsatisfiableRequirements]);
    assert!(h.dispatched().is_empty());
}

#[tokio::test]
async fn an_eval_request_for_a_dispatched_drv_does_nothing() {
    let mut h = harness().await;
    let app = h.add("app", SharedState::Buildable, &[]);
    let server_id = crate::graph_compat::to_server_drv_id(&app).unwrap();

    // Returns before the substitution check (no nix call).
    h.worker.handle_eval_task(&server_id).await.unwrap();
    assert_eq!(h.state(&app), SharedState::Buildable);
    assert!(h.dispatched().is_empty());
}

#[tokio::test]
async fn the_sweep_rechecks_only_drvs_that_need_it() {
    let h = harness().await;
    h.add("done", DONE, &[]);
    h.add(
        "failed",
        SharedState::Completed(DrvBuildResult::Failure),
        &[],
    );
    let ready = h.add("ready", SharedState::Queued, &["done"]);
    let retry = h.add("retry", SharedState::FailedRetry, &["done"]);
    let blocked = h.add("blocked", SharedState::Queued, &["failed"]);
    h.add("waiting", SharedState::Queued, &["ready"]);
    h.add("dispatched", SharedState::Buildable, &["done"]);
    h.add("building", SharedState::Building, &["done"]);

    let mut candidates: Vec<_> = sweep::recheck_candidates(&h.graph)
        .iter()
        .map(|d| d.store_path())
        .collect();
    candidates.sort();
    let mut expected: Vec<_> = [ready, retry, blocked]
        .iter()
        .map(|d| d.store_path())
        .collect();
    expected.sort();
    assert_eq!(candidates, expected);
}
