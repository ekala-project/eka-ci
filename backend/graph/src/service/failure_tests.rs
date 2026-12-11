//! End-to-end GraphService tests: failure propagation must still reach
//! drvs whose dependency chain passes through evicted nodes, with the DB
//! as the source of truth.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use shared::types::{Drv, DrvBuildResult, DrvBuildState, DrvId};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{GraphCommand, GraphService, GraphServiceHandle};
use crate::graph::test_util::make_test_drv;
use crate::traits::GraphDatabase;

#[derive(Default)]
pub(super) struct MockState {
    pub(super) drvs: Vec<Drv>,
    pub(super) refs: Vec<(DrvId, DrvId)>,
    pub(super) transitive: HashSet<(DrvId, DrvId)>,
}

/// In-memory stand-in for the `Drv`/`DrvRefs`/`TransitiveFailure` tables.
#[derive(Clone, Default)]
pub(super) struct MockDb(Arc<Mutex<MockState>>);

impl MockDb {
    pub(super) fn state(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.0.lock().unwrap()
    }

    pub(super) fn drv_state(&self, id: &DrvId) -> Option<DrvBuildState> {
        let state = self.state();
        let drv = state.drvs.iter().find(|d| &d.drv_path == id)?;
        Some(drv.build_state.clone())
    }
}

#[async_trait]
impl GraphDatabase for MockDb {
    async fn get_drv(&self, drv_path: &DrvId) -> anyhow::Result<Option<Drv>> {
        let state = self.state();
        Ok(state.drvs.iter().find(|d| &d.drv_path == drv_path).cloned())
    }

    async fn update_drv_status(&self, drv_id: &DrvId, new: &DrvBuildState) -> anyhow::Result<()> {
        let mut state = self.state();
        if let Some(drv) = state.drvs.iter_mut().find(|d| &d.drv_path == drv_id) {
            drv.build_state = new.clone();
        }
        Ok(())
    }

    async fn reset_transient_states(&self) -> anyhow::Result<u64> {
        let mut reset = 0;
        for drv in &mut self.state().drvs {
            if matches!(
                drv.build_state,
                DrvBuildState::Building | DrvBuildState::Buildable
            ) {
                drv.build_state = DrvBuildState::Queued;
                reset += 1;
            }
        }
        Ok(reset)
    }

    async fn get_all_drvs(&self) -> anyhow::Result<Vec<Drv>> {
        Ok(self.state().drvs.clone())
    }

    async fn get_all_refs(&self) -> anyhow::Result<Vec<(DrvId, DrvId)>> {
        Ok(self.state().refs.clone())
    }

    async fn get_drv_refs(&self, drv_id: &DrvId) -> anyhow::Result<Vec<DrvId>> {
        let state = self.state();
        let refs = state.refs.iter().filter(|(r, _)| r == drv_id);
        Ok(refs.map(|(_, dep)| dep.clone()).collect())
    }

    async fn get_drv_dependents(&self, drv_id: &DrvId) -> anyhow::Result<Vec<DrvId>> {
        let state = self.state();
        let refs = state.refs.iter().filter(|(_, dep)| dep == drv_id);
        Ok(refs.map(|(r, _)| r.clone()).collect())
    }

    async fn insert_transitive_failures(
        &self,
        failed_drv: &DrvId,
        referrers: &[DrvId],
    ) -> anyhow::Result<()> {
        for referrer in referrers {
            self.state()
                .transitive
                .insert((failed_drv.clone(), referrer.clone()));
            self.update_drv_status(referrer, &DrvBuildState::TransitiveFailure)
                .await?;
        }
        Ok(())
    }

    async fn clear_transitive_failures(&self, drv: &DrvId) -> anyhow::Result<Vec<DrvId>> {
        let mut state = self.state();
        let cleared: Vec<DrvId> = state
            .transitive
            .iter()
            .filter(|(failed, _)| failed == drv)
            .map(|(_, referrer)| referrer.clone())
            .collect();
        state.transitive.retain(|(failed, _)| failed != drv);
        Ok(cleared)
    }

    async fn get_failed_dependencies(&self, drv: &DrvId) -> anyhow::Result<Vec<DrvId>> {
        let state = self.state();
        let rows = state.transitive.iter().filter(|(_, r)| r == drv);
        Ok(rows.map(|(failed, _)| failed.clone()).collect())
    }
}

struct Chain {
    lib: DrvId,
    mid: DrvId,
    app: DrvId,
}

/// `app -> mid -> lib`, loaded so that `mid` (the only link between `lib`
/// and `app`) is evicted at startup by a capacity-2 cache.
async fn start_chain_service() -> (
    MockDb,
    GraphServiceHandle,
    mpsc::Sender<GraphCommand>,
    Chain,
) {
    // Only drvs no pending drv needs are evicted, so `mid` and `app` are
    // terminal (blocked by an earlier failure). TransitiveFailure is not
    // immune, so a new failure of `lib` still crosses `mid` to `app`.
    let mid = make_test_drv("mid", DrvBuildState::TransitiveFailure);
    let lib = make_test_drv("lib", DrvBuildState::Queued);
    let app = make_test_drv("app", DrvBuildState::TransitiveFailure);
    let chain = Chain {
        lib: lib.drv_path.clone(),
        mid: mid.drv_path.clone(),
        app: app.drv_path.clone(),
    };

    let db = MockDb::default();
    {
        let mut state = db.state();
        state.drvs = vec![mid, lib, app];
        state.refs = vec![
            (chain.mid.clone(), chain.lib.clone()),
            (chain.app.clone(), chain.mid.clone()),
        ];
    }

    let (tx, rx) = mpsc::channel(16);
    let service = GraphService::new(Box::new(db.clone()), rx, None, 2)
        .await
        .unwrap();
    let handle = service.handle(tx.clone());
    tokio::spawn(service.run(CancellationToken::new()));
    (db, handle, tx, chain)
}

async fn send<T>(
    tx: &mpsc::Sender<GraphCommand>,
    cmd: GraphCommand,
    rx: oneshot::Receiver<T>,
) -> T {
    tx.send(cmd).await.unwrap();
    rx.await.unwrap()
}

#[tokio::test]
async fn test_propagation_crosses_evicted_node() {
    let (db, handle, tx, chain) = start_chain_service().await;
    assert!(handle.get_node(&chain.mid).is_none(), "mid must be evicted");

    let failed = DrvBuildState::Completed(DrvBuildResult::Failure);
    handle.update_state(&chain.lib, failed).await.unwrap();

    let (resp, rx) = oneshot::channel();
    let cmd = GraphCommand::PropagateFailure {
        failed_drv: chain.lib.clone(),
        response: resp,
    };
    let blocked: HashSet<DrvId> = send(&tx, cmd, rx).await.into_iter().collect();

    let expected = HashSet::from([chain.mid.clone(), chain.app.clone()]);
    assert_eq!(blocked, expected);
    assert_eq!(
        handle.get_node(&chain.app).unwrap().build_state,
        DrvBuildState::TransitiveFailure
    );
    assert_eq!(
        db.drv_state(&chain.mid),
        Some(DrvBuildState::TransitiveFailure)
    );
    assert_eq!(
        db.drv_state(&chain.app),
        Some(DrvBuildState::TransitiveFailure)
    );
}

#[tokio::test]
async fn test_reloaded_node_recovers_blockers_and_unblocks() {
    let (_db, handle, tx, chain) = start_chain_service().await;
    let failed = DrvBuildState::Completed(DrvBuildResult::Failure);
    handle.update_state(&chain.lib, failed).await.unwrap();
    let (resp, rx) = oneshot::channel();
    let cmd = GraphCommand::PropagateFailure {
        failed_drv: chain.lib.clone(),
        response: resp,
    };
    send(&tx, cmd, rx).await;

    // Reloading the evicted `mid` restores its blocker from the DB.
    let (resp, rx) = oneshot::channel();
    let cmd = GraphCommand::GetFailedDependencies {
        drv_id: chain.mid.clone(),
        response: resp,
    };
    assert_eq!(send(&tx, cmd, rx).await, vec![chain.lib.clone()]);

    let success = DrvBuildState::Completed(DrvBuildResult::Success);
    handle.update_state(&chain.lib, success).await.unwrap();
    let (resp, rx) = oneshot::channel();
    let cmd = GraphCommand::ClearFailure {
        formerly_failed: chain.lib.clone(),
        response: resp,
    };
    let unblocked: HashSet<DrvId> = send(&tx, cmd, rx).await.into_iter().collect();

    let resident: HashMap<DrvId, bool> = [&chain.mid, &chain.app]
        .into_iter()
        .map(|id| (id.clone(), handle.get_node(id).is_some()))
        .collect();
    for (id, is_resident) in resident {
        assert_eq!(unblocked.contains(&id), is_resident, "{id:?}");
    }
    assert!(unblocked.contains(&chain.mid));
}
