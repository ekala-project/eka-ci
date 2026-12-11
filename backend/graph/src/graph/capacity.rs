//! Keeping the LRU cache within capacity without evicting drvs the
//! scheduler still needs.
//!
//! The scheduler only works on resident drvs: a drv that is not in the
//! graph cannot be dispatched, started or recorded, and a referrer whose
//! dependency is not in the graph never looks buildable. So a drv that is
//! not terminal, or that a non-terminal drv depends on, is never evicted;
//! the least recently used drv that is not needed goes instead, and the
//! cache grows if every drv is needed. A plain LRU push used to evict
//! whatever was oldest, pending drvs included, which left their dependents
//! waiting forever.

use std::num::NonZeroUsize;

use shared::types::DrvId;
use tracing::warn;

use super::{BuildGraph, GraphNode};

impl BuildGraph {
    /// Whether evicting `drv_id` would lose state the scheduler needs.
    fn is_needed(&self, drv_id: &DrvId, node: &GraphNode) -> bool {
        self.pinned.contains(drv_id) || node.dependents.iter().any(|d| self.pinned.contains(d))
    }

    /// Evict the least recently used node that is not needed, promoting
    /// needed ones past. Returns `None` if every node is needed.
    fn evict_unneeded(&mut self) -> Option<(DrvId, GraphNode)> {
        for _ in 0..self.nodes.len() {
            let (id, node) = self.nodes.peek_lru()?;
            if !self.is_needed(id, node) {
                let (id, node) = self.nodes.pop_lru()?;
                self.forget_node(&id, &node);
                return Some((id, node));
            }
            let id = id.clone();
            self.nodes.promote(&id);
        }
        None
    }

    /// Make room for one more node. Returns the evicted node, if any; grows
    /// the cache when every node is needed.
    pub(super) fn make_room(&mut self) -> Option<(DrvId, GraphNode)> {
        if self.nodes.len() < self.nodes.cap().get() {
            return None;
        }
        let evicted = self.evict_unneeded();
        if evicted.is_none() {
            self.grow();
        }
        evicted
    }

    /// Evict unneeded nodes until the cache holds at most `capacity`, then
    /// set the capacity (never below the number of needed nodes).
    pub(super) fn trim_to(&mut self, capacity: usize) {
        while self.nodes.len() > capacity {
            if self.evict_unneeded().is_none() {
                break;
            }
        }
        let capacity = capacity.max(self.nodes.len()).max(1);
        if capacity != self.nodes.cap().get() {
            self.nodes
                .resize(NonZeroUsize::new(capacity).expect("capacity is at least 1"));
        }
    }

    fn grow(&mut self) {
        let cap = self.nodes.cap().get();
        let grown = cap + cap / 4 + 1;
        warn!(
            "graph cache is full of drvs still needed for scheduling, growing it from {} to {}",
            cap, grown
        );
        self.nodes
            .resize(NonZeroUsize::new(grown).expect("grown capacity is positive"));
    }
}

#[cfg(test)]
mod tests {
    use shared::types::{DrvBuildResult, DrvBuildState};

    use super::*;
    use crate::graph::test_util::make_test_drv;

    const DONE: DrvBuildState = DrvBuildState::Completed(DrvBuildResult::Success);

    fn insert(graph: &mut BuildGraph, tag: &str, state: DrvBuildState) -> DrvId {
        let drv = make_test_drv(tag, state);
        let id = drv.drv_path.clone();
        graph.insert_node(drv);
        id
    }

    #[test]
    fn pending_drvs_are_never_evicted() {
        let mut graph = BuildGraph::new(2);
        let a = insert(&mut graph, "a", DrvBuildState::Queued);
        let b = insert(&mut graph, "b", DrvBuildState::Building);
        let c = insert(&mut graph, "c", DrvBuildState::Queued);
        for id in [&a, &b, &c] {
            assert!(graph.get_node(id).is_some());
        }
        assert!(graph.capacity() >= 3);
    }

    #[test]
    fn a_dependency_of_a_pending_drv_is_kept() {
        let mut graph = BuildGraph::new(2);
        let dep = insert(&mut graph, "dep", DONE);
        let app = insert(&mut graph, "app", DrvBuildState::Queued);
        graph.add_edge(app.clone(), dep.clone());
        let other = insert(&mut graph, "other", DONE);

        assert!(graph.get_node(&dep).is_some(), "app still needs dep");
        assert!(graph.get_node(&app).is_some());
        assert!(graph.get_node(&other).is_some());
    }

    #[test]
    fn the_oldest_unneeded_drv_is_evicted() {
        let mut graph = BuildGraph::new(2);
        let pending = insert(&mut graph, "pending", DrvBuildState::Queued);
        let old = insert(&mut graph, "old", DONE);
        let new = insert(&mut graph, "new", DONE);

        assert!(graph.get_node(&old).is_none());
        assert!(graph.get_node(&pending).is_some());
        assert!(graph.get_node(&new).is_some());
        assert_eq!(graph.capacity(), 2);
    }

    #[test]
    fn trimming_keeps_needed_drvs() {
        let mut graph = BuildGraph::new(10);
        let dep = insert(&mut graph, "dep", DONE);
        let app = insert(&mut graph, "app", DrvBuildState::Queued);
        graph.add_edge(app.clone(), dep.clone());
        let extra = insert(&mut graph, "extra", DONE);

        graph.trim_to(1);
        assert!(graph.get_node(&extra).is_none());
        assert!(graph.get_node(&dep).is_some());
        assert!(graph.get_node(&app).is_some());
        assert_eq!(graph.capacity(), 2);
    }
}
