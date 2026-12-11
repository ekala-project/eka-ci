// Graph service for managing build dependency graph

mod cached_node;
mod commands;
mod dispatch;
mod failure_ops;
#[cfg(test)]
mod failure_tests;
pub mod handle;
mod metrics;
mod operations;
mod state_sync;
#[cfg(test)]
mod state_tests;
mod transition;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

pub use cached_node::CachedNode;
pub use commands::GraphCommand;
use dashmap::DashMap;
pub use handle::GraphServiceHandle;
use shared::types::DrvId;
use state_sync::StateSync;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::info;
pub use transition::Transition;

use crate::eviction::EvictionCandidateSelector;
use crate::graph::BuildGraph;
use crate::traits::{GraphDatabase, GraphMetricsCollector};

/// The graph service that owns the mutable graph state
pub struct GraphService {
    graph: BuildGraph,
    shared_view: Arc<DashMap<DrvId, CachedNode>>,
    command_receiver: mpsc::Receiver<GraphCommand>,
    db: Box<dyn GraphDatabase>,
    /// Track last access time for LRU eviction policy
    last_accessed: HashMap<DrvId, Instant>,
    /// Reference counts: how many in-cache nodes depend on this node
    ref_counts: HashMap<DrvId, usize>,
    /// Metrics for observability
    metrics: Option<Box<dyn GraphMetricsCollector>>,
    /// Eviction candidate selector
    eviction_selector: EvictionCandidateSelector,
    /// Last time we ran dry-run eviction check
    last_dry_run_check: Instant,
    /// Shared-view state changes still to be written to `graph` and `db`.
    state_sync: StateSync,
}

impl GraphService {
    /// Create a new GraphService, initializing the graph from the database
    pub async fn new(
        db: Box<dyn GraphDatabase>,
        command_receiver: mpsc::Receiver<GraphCommand>,
        metrics: Option<Box<dyn GraphMetricsCollector>>,
        lru_capacity: usize,
    ) -> anyhow::Result<Self> {
        info!(
            "Initializing BuildGraph from database with LRU capacity: {}",
            lru_capacity
        );
        let graph = BuildGraph::from_database(db.as_ref(), lru_capacity).await?;
        info!("BuildGraph initialized with {} nodes", graph.node_count());

        // The graph reset Building/Buildable drvs to Queued (no build
        // survives a restart); make the DB agree, so a drv is not shown as
        // building forever and a later reload does not resurrect the state.
        let reset = db.reset_transient_states().await?;
        if reset > 0 {
            info!("Reset {} building/buildable drvs to queued", reset);
        }

        let (shared_view, last_accessed, ref_counts) = Self::mirror(&graph);
        let service = Self {
            graph,
            shared_view,
            command_receiver,
            db,
            last_accessed,
            ref_counts,
            metrics,
            eviction_selector: EvictionCandidateSelector::with_defaults(),
            last_dry_run_check: Instant::now(),
            state_sync: StateSync::default(),
        };
        service.refresh_metrics();
        Ok(service)
    }

    /// Build the shared view and tracking maps for a freshly loaded graph.
    #[allow(clippy::type_complexity)]
    fn mirror(
        graph: &BuildGraph,
    ) -> (
        Arc<DashMap<DrvId, CachedNode>>,
        HashMap<DrvId, Instant>,
        HashMap<DrvId, usize>,
    ) {
        let shared_view = Arc::new(DashMap::new());
        let now = Instant::now();
        let mut last_accessed = HashMap::new();
        let mut ref_counts = HashMap::new();
        for (drv_id, node) in graph.nodes.iter() {
            shared_view.insert(drv_id.clone(), CachedNode::from_graph_node(node));
            last_accessed.insert(drv_id.clone(), now);
            for dep_id in &node.dependencies {
                *ref_counts.entry(dep_id.clone()).or_insert(0) += 1;
            }
        }
        (shared_view, last_accessed, ref_counts)
    }

    /// Get a handle to interact with the service
    pub fn handle(&self, command_sender: mpsc::Sender<GraphCommand>) -> GraphServiceHandle {
        GraphServiceHandle {
            shared_view: Arc::clone(&self.shared_view),
            command_sender,
            state_sync: self.state_sync.clone(),
        }
    }

    /// Run the service, processing commands and writing state changes
    /// behind until the channel closes or cancellation.
    pub async fn run(mut self, cancellation_token: CancellationToken) {
        info!("GraphService started");

        let mut command_count: u64 = 0;
        loop {
            tokio::select! {
                _ = cancellation_token.cancelled() => break,
                command = self.command_receiver.recv() => {
                    let Some(command) = command else { break };
                    self.process_command(command, &mut command_count).await;
                },
                _ = self.state_sync.notified() => self.sync_pending_batch().await,
            }
        }

        // Persist the transitions made since the last sync.
        self.sync_all_pending().await;
        info!("GraphService stopped");
    }

    /// Handle one command, then run the periodic housekeeping.
    async fn process_command(&mut self, command: GraphCommand, command_count: &mut u64) {
        if let Err(e) = self.handle_command(command).await {
            tracing::error!("Error handling graph command: {:?}", e);
        }
        *command_count += 1;

        // Periodically check eviction candidates (dry-run mode)
        metrics::maybe_dry_run_eviction_check(
            &self.graph,
            &self.last_accessed,
            &self.ref_counts,
            &self.eviction_selector,
            &mut self.last_dry_run_check,
        );

        // Periodically prune orphaned tracking-map entries that were not
        // cleaned up during normal eviction (e.g. deps whose referrer was
        // evicted but the dep itself was never inserted as a node).
        if command_count.is_multiple_of(5000) {
            self.prune_stale_tracking_entries();
        }
    }

    /// Update the Prometheus metrics from the current graph.
    fn refresh_metrics(&self) {
        metrics::update_metrics(
            &self.graph,
            &self.ref_counts,
            &self.eviction_selector,
            &self.last_accessed,
            self.metrics.as_deref(),
        );
    }

    /// Remove `last_accessed` and `ref_counts` entries for drv IDs that
    /// are no longer present in the graph's LRU cache.
    fn prune_stale_tracking_entries(&mut self) {
        let before_la = self.last_accessed.len();
        let before_rc = self.ref_counts.len();

        self.last_accessed
            .retain(|id, _| self.graph.nodes.contains(id));
        self.ref_counts
            .retain(|id, _| self.graph.nodes.contains(id));

        let pruned_la = before_la.saturating_sub(self.last_accessed.len());
        let pruned_rc = before_rc.saturating_sub(self.ref_counts.len());

        if pruned_la > 0 || pruned_rc > 0 {
            info!(
                "Pruned stale graph tracking entries: {} last_accessed, {} ref_counts",
                pruned_la, pruned_rc
            );
        }
    }
}
