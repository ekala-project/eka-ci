//! Compare-and-set state transitions on the shared view.
//!
//! Every scheduler state change goes through [`GraphServiceHandle::transition`],
//! which decides the new state from the drv's *current* state under the
//! drv's entry lock. Callers say which states they may move a drv out of,
//! so stale or duplicate work is harmless:
//!
//! * ingress dispatches only a `Queued` or `FailedRetry` drv, so re-checks
//!   of a drv that is already dispatched or building do nothing;
//! * a builder starts only a `Buildable` drv, so duplicate queue entries
//!   never start a second `nix-build` of the same drv;
//! * the recorder applies a failure only to a `Building` drv, and reads the
//!   retry budget from the node instead of a lagging DB row.
//!
//! Before, each of them overwrote the state unconditionally, and the
//! recorder decided from the DB, which lagged the in-memory state.

use dashmap::DashMap;
use shared::types::{DrvBuildState, DrvId};
use tokio::sync::oneshot;

use super::state_sync::StateSync;
use super::{CachedNode, GraphCommand, GraphService, GraphServiceHandle};

/// A state change applied by [`GraphServiceHandle::transition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    pub from: DrvBuildState,
    pub to: DrvBuildState,
}

impl GraphServiceHandle {
    /// Atomically move `drv_id` to the state `decide` picks for its current
    /// one.
    ///
    /// `decide` gets the drv's current state and its failed-attempt count
    /// (which it may update) and returns the new state, or `None` to leave
    /// the drv alone. It runs under the drv's entry lock, so it must not
    /// access the graph; transitions of one drv are serialized, and two
    /// callers can never both move a drv out of the same state.
    ///
    /// Returns `None` if the drv is not in the graph or `decide` declined.
    /// An applied transition is written to the graph's indexes and the DB
    /// in the background; [`Self::persist`] waits for that.
    pub fn transition<F>(&self, drv_id: &DrvId, decide: F) -> Option<Transition>
    where
        F: FnOnce(&DrvBuildState, &mut u8) -> Option<DrvBuildState>,
    {
        apply(&self.shared_view, &self.state_sync, drv_id, decide)
    }

    /// Move `drv_id` from one of `from` to `to`, keeping its retry budget.
    pub fn transition_from(
        &self,
        drv_id: &DrvId,
        from: &[DrvBuildState],
        to: DrvBuildState,
    ) -> Option<Transition> {
        self.transition(drv_id, |state, _| from.contains(state).then_some(to))
    }

    /// Write the current state of `drvs` to the graph's indexes and the DB
    /// now, and wait until it is durable.
    pub async fn persist(&self, drvs: Vec<DrvId>) -> anyhow::Result<()> {
        let (response, rx) = oneshot::channel();
        self.command_sender
            .send(GraphCommand::PersistStates { drvs, response })
            .await?;
        rx.await??;
        Ok(())
    }
}

impl GraphService {
    /// [`GraphServiceHandle::transition`], for the service's own changes
    /// (failure propagation and clearing).
    pub(super) fn transition<F>(&self, drv_id: &DrvId, decide: F) -> Option<Transition>
    where
        F: FnOnce(&DrvBuildState, &mut u8) -> Option<DrvBuildState>,
    {
        apply(&self.shared_view, &self.state_sync, drv_id, decide)
    }
}

/// The compare-and-set itself: decide under the entry lock, apply, and
/// queue the drv for the write-behind.
fn apply<F>(
    shared_view: &DashMap<DrvId, CachedNode>,
    state_sync: &StateSync,
    drv_id: &DrvId,
    decide: F,
) -> Option<Transition>
where
    F: FnOnce(&DrvBuildState, &mut u8) -> Option<DrvBuildState>,
{
    let transition = {
        let mut node = shared_view.get_mut(drv_id)?;
        let mut attempts = node.failed_attempts;
        let to = decide(&node.build_state, &mut attempts)?;
        node.failed_attempts = attempts;
        let from = std::mem::replace(&mut node.build_state, to.clone());
        Transition { from, to }
    };
    state_sync.mark(drv_id.clone());
    Some(transition)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dashmap::DashMap;
    use shared::types::DrvBuildResult;
    use tokio::sync::mpsc;

    use super::*;
    use crate::graph::GraphNode;
    use crate::graph::test_util::make_test_drv;
    use crate::service::CachedNode;
    use crate::service::state_sync::StateSync;

    fn handle_with(state: DrvBuildState) -> (GraphServiceHandle, DrvId) {
        let drv = make_test_drv("x", state);
        let id = drv.drv_path.clone();
        let shared_view = Arc::new(DashMap::new());
        let node = CachedNode::from_graph_node(&GraphNode::from_drv(drv));
        shared_view.insert(id.clone(), node);
        let (command_sender, _rx) = mpsc::channel(1);
        let handle = GraphServiceHandle {
            shared_view,
            command_sender,
            state_sync: StateSync::default(),
        };
        (handle, id)
    }

    #[test]
    fn only_the_first_of_two_racing_transitions_applies() {
        use DrvBuildState::*;
        let (handle, id) = handle_with(Buildable);
        let first = handle.transition_from(&id, &[Buildable], Building);
        let second = handle.transition_from(&id, &[Buildable], Building);
        assert_eq!(
            first,
            Some(Transition {
                from: Buildable,
                to: Building
            })
        );
        assert_eq!(second, None, "a duplicate must not start a second build");
        assert_eq!(handle.get_build_state(&id), Some(Building));
    }

    #[test]
    fn a_declined_transition_changes_nothing() {
        let done = DrvBuildState::Completed(DrvBuildResult::Success);
        let (handle, id) = handle_with(done.clone());
        let queued = [DrvBuildState::Queued, DrvBuildState::FailedRetry];
        assert!(
            handle
                .transition_from(&id, &queued, DrvBuildState::Buildable)
                .is_none()
        );
        assert_eq!(handle.get_build_state(&id), Some(done));
        assert!(handle.state_sync.is_empty());
    }

    #[test]
    fn decide_can_spend_the_retry_budget() {
        let (handle, id) = handle_with(DrvBuildState::Building);
        let fail = |state: &DrvBuildState, attempts: &mut u8| {
            (*state == DrvBuildState::Building).then(|| {
                *attempts += 1;
                DrvBuildState::FailedRetry
            })
        };
        handle.transition(&id, fail).unwrap();
        assert_eq!(handle.get_node(&id).unwrap().failed_attempts, 1);
        assert!(!handle.state_sync.is_empty());
    }

    #[test]
    fn a_missing_drv_is_not_transitioned() {
        let (handle, _) = handle_with(DrvBuildState::Queued);
        let other = make_test_drv("y", DrvBuildState::Queued).drv_path;
        let queued = [DrvBuildState::Queued];
        assert!(
            handle
                .transition_from(&other, &queued, DrvBuildState::Buildable)
                .is_none()
        );
    }
}
