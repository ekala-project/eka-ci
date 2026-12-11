//! Tests for the cache-hit BFS in `substitution.rs`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use nix_store::{NixStore, PathInfo};
use shared::types::{DrvBuildState as SharedState, DrvId as SharedDrvId};
use tokio::sync::mpsc;

use super::{BuildabilityQueue, IngressWorker};
use crate::db::DbService;
use crate::nix::DryRunReport;
use crate::scheduler::build::BuilderFeatureSnapshot;
use crate::scheduler::recorder::RecorderTask;
use crate::services::TaskJournal;
use graph::{CachedNode, GraphService};

/// In-memory store: output maps per drv and a set of valid paths.
#[derive(Default)]
pub(super) struct FakeStore {
    pub(super) outputs: HashMap<String, HashMap<String, String>>,
    pub(super) valid: HashSet<String>,
}

#[async_trait::async_trait]
impl NixStore for FakeStore {
    async fn is_valid_path(&self, store_path: &str) -> Result<bool> {
        Ok(self.valid.contains(store_path))
    }
    async fn query_references(&self, _: &str) -> Result<Vec<String>> {
        unimplemented!()
    }
    async fn query_requisites(&self, _: &str) -> Result<Vec<String>> {
        unimplemented!()
    }
    async fn query_derivation_output_map(&self, drv: &str) -> Result<HashMap<String, String>> {
        Ok(self.outputs.get(drv).cloned().unwrap_or_default())
    }
    async fn query_path_info(&self, _: &str) -> Result<PathInfo> {
        unimplemented!()
    }
    async fn store_ping(&self) -> Result<()> {
        Ok(())
    }
}

const NAMES: [&str; 5] = ["root", "fetched", "local", "unbuilt", "behind"];

/// Store hash for `name`: its index in [`NAMES`], zero-padded.
fn hash(name: &str) -> String {
    let i = NAMES.iter().position(|n| *n == name).unwrap();
    format!("{i:0>32}")
}

fn drv(name: &str) -> SharedDrvId {
    format!("/nix/store/{}-{name}.drv", hash(name))
        .parse()
        .unwrap()
}

/// Output path of `name`'s drv (a different hash than the drv's own).
fn out(name: &str) -> String {
    format!("/nix/store/{}-{name}", hash(name).replacen('0', "z", 1))
}

fn node(id: &SharedDrvId, deps: &[&SharedDrvId]) -> CachedNode {
    CachedNode {
        drv_id: id.clone(),
        system: "x86_64-linux".into(),
        required_system_features: None,
        is_fod: false,
        build_state: SharedState::Queued,
        dependencies: deps.iter().map(|d| (*d).clone()).collect(),
        dependents: Vec::new().into(),
        failed_attempts: 0,
    }
}

/// `root` is substitutable. Its deps: `fetched` (output in the fetch set),
/// `local` (output valid locally), and `unbuilt` (no output anywhere, like
/// an uncached toolchain), which in turn depends on `behind` (valid).
#[tokio::test]
async fn cache_hit_marks_only_deps_with_available_outputs() {
    let [root, fetched, local, unbuilt, behind] = NAMES.map(drv);

    let db = DbService::new_in_memory().await.unwrap();
    let (graph_tx, graph_rx) = mpsc::channel(8);
    let graph = GraphService::new(Box::new(db.clone()), graph_rx, None, 100)
        .await
        .unwrap();
    let graph_handle = graph.handle(graph_tx);
    let view = graph_handle.shared_view();
    view.insert(root.clone(), node(&root, &[&fetched, &local, &unbuilt]));
    view.insert(fetched.clone(), node(&fetched, &[]));
    view.insert(local.clone(), node(&local, &[]));
    view.insert(unbuilt.clone(), node(&unbuilt, &[&behind]));
    view.insert(behind.clone(), node(&behind, &[]));

    let outputs = NAMES
        .iter()
        .map(|n| {
            // Like the daemon store: output paths come back as basenames.
            let base = out(n).trim_start_matches("/nix/store/").to_string();
            (drv(n).store_path(), HashMap::from([("out".into(), base)]))
        })
        .collect();
    let store = FakeStore {
        outputs,
        valid: HashSet::from([out("local"), out("behind")]),
    };

    let (recorder_tx, mut recorder_rx) = mpsc::channel(16);
    let (buildable_tx, _buildable_rx) = mpsc::channel(1);
    let (_req_tx, request_receiver) = mpsc::channel(1);
    let worker = IngressWorker {
        request_receiver,
        buildable_sender: buildable_tx,
        recorder_sender: recorder_tx,
        graph_handle,
        journal: TaskJournal::new(db.pool.clone(), "ingress-test"),
        builder_features: BuilderFeatureSnapshot::new(Vec::new()),
        buildability: BuildabilityQueue::new(),
        evals: super::EvalQueue::new(),
        store: Arc::new(store),
    };

    // What nix prints for a substitutable root: only its runtime closure.
    let report = DryRunReport {
        will_build: HashSet::new(),
        will_fetch: HashSet::from([out("root"), out("fetched")]),
    };
    let root_server = crate::graph_compat::to_server_drv_id(&root).unwrap();
    worker
        .handle_check_substitution_task_with_report(&root_server, &report)
        .await
        .unwrap();
    drop(worker);

    let mut marked = HashSet::new();
    while let Some(RecorderTask { derivation, .. }) = recorder_rx.recv().await {
        marked.insert(derivation.store_path());
    }
    let expected: HashSet<_> = [&root, &fetched, &local]
        .iter()
        .map(|d| d.store_path())
        .collect();
    assert_eq!(marked, expected);
}
