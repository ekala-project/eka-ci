use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;

use lru::LruCache;
use shared::types::{Drv, DrvBuildResult, DrvBuildState, DrvId};

mod capacity;
mod failure;
#[cfg(test)]
mod failure_tests;
#[cfg(test)]
pub(crate) mod test_util;
#[cfg(test)]
mod tests;

/// A node in the build graph representing a single derivation
#[derive(Debug, Clone)]
pub struct GraphNode {
    pub drv_id: DrvId,
    pub system: String,
    pub required_system_features: Option<String>,
    pub is_fod: bool,
    pub build_state: DrvBuildState,

    /// Direct dependencies (drvs that this drv depends on)
    pub dependencies: Vec<DrvId>,

    /// Direct dependents (drvs that depend on this drv)
    pub dependents: Vec<DrvId>,

    /// Set of failed dependencies blocking this drv
    pub blocking_failures: HashSet<DrvId>,
}

impl GraphNode {
    /// Create a new graph node from a Drv
    pub fn from_drv(drv: Drv) -> Self {
        Self {
            drv_id: drv.drv_path,
            system: drv.system,
            required_system_features: drv.required_system_features,
            is_fod: drv.is_fod,
            build_state: drv.build_state,
            dependencies: Vec::new(),
            dependents: Vec::new(),
            blocking_failures: HashSet::new(),
        }
    }
}

/// In-memory directed acyclic graph (DAG) of derivation dependencies and build states
#[derive(Debug)]
pub struct BuildGraph {
    /// All nodes in the graph, indexed by drv_id with LRU eviction policy
    pub(crate) nodes: LruCache<DrvId, GraphNode>,

    /// Index of drvs by their build state for fast queries.
    ///
    /// Only holds drvs that are currently in `nodes`: entries are removed
    /// when a node is evicted or replaced (see [`Self::forget_node`]).
    /// Permanently failed drvs are found through the
    /// `Completed(Failure)` bucket, so there is no separate failed set.
    by_state: HashMap<DrvBuildState, HashSet<DrvId>>,

    /// Map from failed drv to the in-memory drvs it transitively blocks.
    ///
    /// Values only ever contain drvs that are present in `nodes` (an
    /// evicted blocked drv is removed from every set it appears in, and
    /// empty sets are dropped), so the map is bounded by the graph's LRU
    /// capacity. A key may outlive the eviction of the failed drv itself
    /// so that a later `clear_failure` still unblocks its in-memory
    /// dependents. The `TransitiveFailure` DB table remains the source of
    /// truth; reloaded nodes recover their blockers from it.
    transitive_failure_map: HashMap<DrvId, HashSet<DrvId>>,

    /// Set of pinned nodes that should never be evicted (non-terminal states)
    pinned: HashSet<DrvId>,
}

impl BuildGraph {
    /// Create a new empty build graph with LRU cache
    pub fn new(capacity: usize) -> Self {
        Self {
            nodes: LruCache::new(NonZeroUsize::new(capacity).unwrap()),
            by_state: HashMap::new(),
            transitive_failure_map: HashMap::new(),
            pinned: HashSet::new(),
        }
    }

    /// Check if a state is terminal (can be evicted)
    fn is_terminal_state(state: &DrvBuildState) -> bool {
        matches!(
            state,
            DrvBuildState::Completed(_)
                | DrvBuildState::TransitiveFailure
                | DrvBuildState::Interrupted(_)
                | DrvBuildState::UnsatisfiableRequirements
        )
    }

    /// The state a drv read from the DB starts in. No build survives a
    /// restart or an eviction, so `Building` and `Buildable` (dispatched)
    /// become `Queued` and the drv is checked and dispatched again.
    /// `FailedRetry` is kept so the retry budget is not reset.
    pub(crate) fn normalize_loaded_state(state: DrvBuildState) -> DrvBuildState {
        match state {
            DrvBuildState::Building | DrvBuildState::Buildable => DrvBuildState::Queued,
            other => other,
        }
    }

    /// Add a drv to the state and pinned indexes for `state`.
    fn index_state(&mut self, drv_id: &DrvId, state: &DrvBuildState) {
        self.by_state
            .entry(state.clone())
            .or_default()
            .insert(drv_id.clone());

        // Pin non-terminal states, unpin terminal ones
        if Self::is_terminal_state(state) {
            self.pinned.remove(drv_id);
        } else {
            self.pinned.insert(drv_id.clone());
        }
    }

    /// Remove a drv from the state index bucket for `state`, dropping the
    /// bucket once it is empty.
    fn unindex_state(&mut self, drv_id: &DrvId, state: &DrvBuildState) {
        if let Some(set) = self.by_state.get_mut(state) {
            set.remove(drv_id);
            if set.is_empty() {
                self.by_state.remove(state);
            }
        }
    }

    /// Move an in-memory node to `new_state`, keeping all indexes in sync.
    /// Returns the previous state, or `None` if the node is not in memory.
    pub(crate) fn set_state(
        &mut self,
        drv_id: &DrvId,
        new_state: DrvBuildState,
    ) -> Option<DrvBuildState> {
        let node = self.nodes.peek_mut(drv_id)?;
        let old_state = std::mem::replace(&mut node.build_state, new_state.clone());
        self.unindex_state(drv_id, &old_state);
        self.index_state(drv_id, &new_state);
        Some(old_state)
    }

    /// Drop every secondary index entry for a node that is leaving the
    /// LRU cache (evicted or about to be replaced).
    fn forget_node(&mut self, drv_id: &DrvId, node: &GraphNode) {
        self.unindex_state(drv_id, &node.build_state);
        self.pinned.remove(drv_id);
        self.forget_blocked(drv_id, &node.blocking_failures);
    }

    /// Insert a new node into the graph
    /// Returns the evicted node (if any) for metrics tracking
    pub fn insert_node(&mut self, drv: Drv) -> Option<(DrvId, GraphNode)> {
        let drv_id = drv.drv_path.clone();
        let state = drv.build_state.clone();

        let evicted = if let Some(old) = self.nodes.peek(&drv_id).cloned() {
            // Re-inserting an existing drv replaces its node: drop the old
            // node's index entries first so nothing stale is left behind.
            self.forget_node(&drv_id, &old);
            None
        } else {
            self.make_room()
        };

        self.index_state(&drv_id, &state);
        self.nodes.push(drv_id, GraphNode::from_drv(drv));
        evicted
    }

    /// Add a dependency edge: referrer depends on reference
    /// referrer -> reference (referrer needs reference to build)
    pub fn add_edge(&mut self, referrer: DrvId, reference: DrvId) {
        // Add to referrer's dependencies (use peek_mut to avoid LRU update)
        if let Some(node) = self.nodes.peek_mut(&referrer) {
            if !node.dependencies.contains(&reference) {
                node.dependencies.push(reference.clone());
            }
        }

        // Add to reference's dependents (use peek_mut to avoid LRU update)
        if let Some(node) = self.nodes.peek_mut(&reference) {
            if !node.dependents.contains(&referrer) {
                node.dependents.push(referrer);
            }
        }
    }

    /// Get a node by drv_id (doesn't update LRU)
    pub fn get_node(&self, drv_id: &DrvId) -> Option<&GraphNode> {
        self.nodes.peek(drv_id)
    }

    /// Get the count of pinned nodes
    pub fn pinned_count(&self) -> usize {
        self.pinned.len()
    }

    /// Get all drvs in a particular state
    pub fn get_drvs_by_state(&self, state: &DrvBuildState) -> Vec<DrvId> {
        self.by_state
            .get(state)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Update the build state of a drv
    pub fn update_state(&mut self, drv_id: &DrvId, new_state: DrvBuildState) {
        self.set_state(drv_id, new_state);
    }

    /// Get the direct dependencies of a drv
    pub fn get_dependencies(&self, drv_id: &DrvId) -> Vec<DrvId> {
        self.nodes
            .peek(drv_id)
            .map(|node| node.dependencies.clone())
            .unwrap_or_default()
    }

    /// Get the direct dependents (referrers) of a drv
    pub fn get_dependents(&self, drv_id: &DrvId) -> Vec<DrvId> {
        self.nodes
            .peek(drv_id)
            .map(|node| node.dependents.clone())
            .unwrap_or_default()
    }

    /// Check if a drv is buildable (all dependencies completed successfully).
    ///
    /// Only used by unit tests that exercise the authoritative `BuildGraph`
    /// dependency logic. Production code paths read from the lock-free
    /// `GraphServiceHandle::is_buildable` mirror (`graph/service.rs`), which
    /// is populated from `BuildGraph` but queried via `DashMap` to stay off
    /// the service's message-passing loop.
    #[cfg(test)]
    pub fn is_buildable(&self, drv_id: &DrvId) -> bool {
        let Some(node) = self.nodes.peek(drv_id) else {
            return false;
        };

        // Check if all dependencies are successfully completed
        node.dependencies.iter().all(|dep_id| {
            self.nodes.peek(dep_id).is_some_and(|dep| {
                dep.build_state == DrvBuildState::Completed(DrvBuildResult::Success)
            })
        })
    }

    /// Get all transitive dependents of a drv using BFS
    pub fn get_all_transitive_dependents(&self, drv_id: &DrvId) -> Vec<DrvId> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();

        queue.push_back(drv_id.clone());
        visited.insert(drv_id.clone());

        while let Some(current) = queue.pop_front() {
            let Some(node) = self.nodes.peek(&current) else {
                continue;
            };

            for dependent_id in &node.dependents {
                if visited.insert(dependent_id.clone()) {
                    queue.push_back(dependent_id.clone());
                }
            }
        }

        // Remove the starting node itself
        visited.remove(drv_id);
        visited.into_iter().collect()
    }

    /// Multi-source reverse-reachability BFS.
    ///
    /// Computes the union of transitive dependents reachable from any drv in
    /// `seeds`, traversing the `dependents` adjacency. Uses a single shared
    /// `visited` set so each node is visited at most once across the whole
    /// fan-out — significantly cheaper than running independent BFSes when
    /// seeds share descendants.
    ///
    /// The seeds themselves are included in the returned set when they are
    /// present in the graph; callers wanting "strict descendants only" should
    /// subtract the seed set.
    ///
    /// Seeds whose `DrvId` is not in the graph are silently skipped (they
    /// contribute nothing to the BFS). This matches the semantics of
    /// [`Self::get_all_transitive_dependents`].
    ///
    /// Used by [`crate::change_summary`] for the "blast radius" computation.
    pub fn reverse_reachable_from_set(&self, seeds: &[DrvId]) -> HashSet<DrvId> {
        let mut visited: HashSet<DrvId> = HashSet::new();
        let mut queue: VecDeque<DrvId> = VecDeque::new();

        for seed in seeds {
            // Only enqueue seeds that exist in the graph; missing seeds are a
            // no-op (matches `get_all_transitive_dependents`).
            if self.nodes.peek(seed).is_some() && visited.insert(seed.clone()) {
                queue.push_back(seed.clone());
            }
        }

        while let Some(current) = queue.pop_front() {
            let Some(node) = self.nodes.peek(&current) else {
                continue;
            };

            for dependent_id in &node.dependents {
                if visited.insert(dependent_id.clone()) {
                    queue.push_back(dependent_id.clone());
                }
            }
        }

        visited
    }

    /// Per-seed blast radius: for each seed, the count of strict transitive
    /// dependents reachable from that seed.
    ///
    /// Runs an independent BFS for each seed because seeds can share
    /// descendants — a shared-visited multi-source BFS would under-count
    /// individual seeds' radii. The seed itself is excluded from its own
    /// count (so a leaf drv has radius `0`).
    ///
    /// Seeds whose `DrvId` is not in the graph map to `0`.
    ///
    /// Used to identify "critical path" packages — those whose change forces
    /// the largest dependent set rebuild.
    pub fn blast_radius_per_seed(&self, seeds: &[DrvId]) -> HashMap<DrvId, usize> {
        let mut out = HashMap::with_capacity(seeds.len());
        for seed in seeds {
            // Reuse the existing per-seed BFS; it already excludes the seed.
            let count = if self.nodes.peek(seed).is_some() {
                self.get_all_transitive_dependents(seed).len()
            } else {
                0
            };
            // Last writer wins on duplicate seeds — count is deterministic
            // either way since BFS is pure.
            out.insert(seed.clone(), count);
        }
        out
    }

    /// Get count of nodes in the graph
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Get the capacity of the LRU cache
    pub fn capacity(&self) -> usize {
        self.nodes.cap().get()
    }

    /// Get capacity utilization as a percentage (0.0 - 1.0)
    pub fn utilization(&self) -> f64 {
        self.nodes.len() as f64 / self.nodes.cap().get() as f64
    }

    /// Estimate memory usage of the graph in bytes
    pub fn estimate_memory_bytes(&self) -> usize {
        let mut total = 0;

        for (_id, node) in &self.nodes {
            // Base node size estimate
            total += 300;

            // DrvId storage in vectors
            total += node.dependencies.len() * 80;
            total += node.dependents.len() * 80;

            // Blocking failures HashSet
            total += node.blocking_failures.len() * 80;
        }

        // by_state index overhead
        for set in self.by_state.values() {
            total += set.len() * 80;
        }

        // transitive_failure_map
        total += self.tracked_failure_count() * 80; // Keys
        total += self.failure_tracking_len() * 80; // Value sets

        total
    }

    /// Initialize the graph from database on startup
    /// Normalizes transient states and recomputes transitive failures
    pub async fn from_database(
        db: &dyn crate::traits::GraphDatabase,
        capacity: usize,
    ) -> anyhow::Result<Self> {
        // Load all drvs using trait method
        let drvs = db.get_all_drvs().await?;

        // Load everything first and trim to capacity once the edges are
        // known, so a drv a pending drv depends on is never left out.
        let mut graph = BuildGraph::new(capacity.max(drvs.len()).max(1));

        // Normalize transient states for crash recovery. FailedRetry is
        // preserved so that the retry budget is not reset — a drv that
        // already used its first attempt keeps that history across restarts.
        for mut drv in drvs {
            drv.build_state = Self::normalize_loaded_state(drv.build_state);

            // Set prefer_local_build to false (it's skipped in FromRow)
            drv.prefer_local_build = false;

            graph.insert_node(drv);
        }

        // Load all edges using trait method
        let refs = db.get_all_refs().await?;

        for (referrer_id, reference_id) in refs {
            graph.add_edge(referrer_id, reference_id);
        }

        // Recompute transitive failures from permanent failures
        let failed_drvs =
            graph.get_drvs_by_state(&DrvBuildState::Completed(DrvBuildResult::Failure));
        for failed_drv in failed_drvs {
            graph.propagate_failure(&failed_drv);
        }

        graph.trim_to(capacity);
        Ok(graph)
    }
}

impl Default for BuildGraph {
    fn default() -> Self {
        Self::new(100_000)
    }
}
