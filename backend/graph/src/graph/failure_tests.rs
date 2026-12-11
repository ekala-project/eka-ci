//! Tests for failure tracking staying bounded by the LRU capacity.

use shared::types::{DrvBuildResult, DrvBuildState, DrvId};

use super::BuildGraph;
use super::test_util::make_test_drv;

const FAILED: DrvBuildState = DrvBuildState::Completed(DrvBuildResult::Failure);
/// Filler state for drvs inserted to push others out: terminal and needed
/// by nothing, so it is evictable (pending drvs never are).
const DONE: DrvBuildState = DrvBuildState::Completed(DrvBuildResult::Success);

fn insert(graph: &mut BuildGraph, tag: &str, state: DrvBuildState) -> DrvId {
    let drv = make_test_drv(tag, state);
    let id = drv.drv_path.clone();
    graph.insert_node(drv);
    id
}

/// Number of drv ids held across every `by_state` bucket.
fn indexed_count(graph: &BuildGraph) -> usize {
    graph.by_state.values().map(|set| set.len()).sum()
}

#[test]
fn test_failure_tracking_bounded_by_capacity() {
    const CAPACITY: usize = 8;
    let mut graph = BuildGraph::new(CAPACITY);

    // Every iteration adds a failed drv with one dependent and propagates,
    // far more pairs than the cache can hold.
    for i in 0..500 {
        let failed = insert(&mut graph, &format!("f{i}"), FAILED);
        let dependent = insert(&mut graph, &format!("d{i}"), DrvBuildState::Queued);
        graph.add_edge(dependent.clone(), failed.clone());
        assert_eq!(graph.propagate_failure(&failed), vec![dependent]);

        assert!(graph.node_count() <= CAPACITY);
        assert_eq!(indexed_count(&graph), graph.node_count());
        assert!(graph.get_drvs_by_state(&FAILED).len() <= CAPACITY);
        assert!(graph.failure_tracking_len() <= CAPACITY);
        assert!(graph.tracked_failure_count() <= CAPACITY);
        assert!(graph.pinned_count() <= CAPACITY);
    }
}

#[test]
fn test_evicted_blocked_drv_leaves_failure_tracking() {
    let mut graph = BuildGraph::new(2);
    let failed = insert(&mut graph, "fail", FAILED);
    let blocked = insert(&mut graph, "blocked", DrvBuildState::Queued);
    graph.add_edge(blocked.clone(), failed.clone());
    graph.propagate_failure(&failed);
    assert_eq!(graph.failure_tracking_len(), 1);

    // Pushes out `failed` (LRU), then `blocked`.
    insert(&mut graph, "x1", DONE);
    insert(&mut graph, "x2", DONE);

    assert!(graph.get_node(&blocked).is_none());
    assert_eq!(graph.failure_tracking_len(), 0);
    assert_eq!(graph.tracked_failure_count(), 0);
    assert!(graph.get_drvs_by_state(&FAILED).is_empty());
    assert!(
        graph
            .get_drvs_by_state(&DrvBuildState::TransitiveFailure)
            .is_empty()
    );
}

#[test]
fn test_clear_failure_after_failed_drv_evicted() {
    let mut graph = BuildGraph::new(2);
    let failed = insert(&mut graph, "fail", FAILED);
    let blocked = insert(&mut graph, "blocked", DrvBuildState::Queued);
    graph.add_edge(blocked.clone(), failed.clone());
    graph.propagate_failure(&failed);

    // Evict only the failed drv; its resident dependent stays blocked and
    // must still be unblocked when the failure is cleared.
    insert(&mut graph, "x1", DONE);
    assert!(graph.get_node(&failed).is_none());
    assert_eq!(
        graph.get_node(&blocked).unwrap().build_state,
        DrvBuildState::TransitiveFailure
    );

    assert_eq!(graph.clear_failure(&failed), vec![blocked.clone()]);
    assert_eq!(
        graph.get_node(&blocked).unwrap().build_state,
        DrvBuildState::Queued
    );
    assert_eq!(graph.tracked_failure_count(), 0);
}

#[test]
fn test_reloaded_blocked_drv_restores_blockers() {
    let mut graph = BuildGraph::new(2);
    let failed = insert(&mut graph, "fail", FAILED);
    let blocked = insert(&mut graph, "blocked", DrvBuildState::Queued);
    graph.add_edge(blocked.clone(), failed.clone());
    graph.propagate_failure(&failed);

    insert(&mut graph, "x1", DONE);
    insert(&mut graph, "x2", DONE);
    assert!(graph.get_node(&blocked).is_none());

    // Reload as the DB holds it (TransitiveFailure) and restore blockers.
    insert(&mut graph, "blocked", DrvBuildState::TransitiveFailure);
    graph.restore_blocking_failures(&blocked, std::slice::from_ref(&failed));
    assert_eq!(
        graph.get_failed_dependencies(&blocked),
        vec![failed.clone()]
    );

    assert_eq!(graph.clear_failure(&failed), vec![blocked.clone()]);
    assert_eq!(
        graph.get_node(&blocked).unwrap().build_state,
        DrvBuildState::Queued
    );
}

#[test]
fn test_reinsert_replaces_state_index() {
    let mut graph = BuildGraph::new(10);
    let id = insert(&mut graph, "aaa", FAILED);
    insert(&mut graph, "aaa", DrvBuildState::Queued);

    assert!(graph.get_drvs_by_state(&FAILED).is_empty());
    assert_eq!(graph.get_drvs_by_state(&DrvBuildState::Queued), vec![id]);
    assert_eq!(indexed_count(&graph), 1);
}

#[test]
fn test_retry_moves_drv_out_of_failed_index() {
    let mut graph = BuildGraph::new(10);
    let id = insert(&mut graph, "aaa", FAILED);
    graph.update_state(&id, DrvBuildState::Queued);

    assert!(graph.get_drvs_by_state(&FAILED).is_empty());
    assert_eq!(graph.pinned_count(), 1);
}

#[test]
fn test_second_blocker_keeps_drv_failed_after_first_clears() {
    let mut graph = BuildGraph::new(10);
    let f1 = insert(&mut graph, "f1", FAILED);
    let f2 = insert(&mut graph, "f2", FAILED);
    let top = insert(&mut graph, "top", DrvBuildState::Queued);
    graph.add_edge(top.clone(), f1.clone());
    graph.add_edge(top.clone(), f2.clone());
    graph.propagate_failure(&f1);
    graph.propagate_failure(&f2);

    assert!(graph.clear_failure(&f1).is_empty());
    assert_eq!(
        graph.get_node(&top).unwrap().build_state,
        DrvBuildState::TransitiveFailure
    );
    assert_eq!(graph.clear_failure(&f2), vec![top]);
}
