// Core graph operations

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use dashmap::DashMap;
use shared::types::{Drv, DrvBuildState, DrvId};
use tracing::{debug, warn};

use super::{CachedNode, GraphService};
use crate::graph::{BuildGraph, GraphNode};
use crate::traits::{GraphDatabase, GraphMetricsCollector};

/// Clean up service-side tracking for a node the LRU cache evicted
/// (the graph's own indexes are cleaned by `BuildGraph::insert_node`).
fn forget_evicted(
    (evicted_id, evicted_node): (DrvId, GraphNode),
    graph: &BuildGraph,
    shared_view: &Arc<DashMap<DrvId, CachedNode>>,
    last_accessed: &mut HashMap<DrvId, Instant>,
    ref_counts: &mut HashMap<DrvId, usize>,
    metrics: Option<&dyn GraphMetricsCollector>,
) {
    if let Some(metrics) = metrics {
        metrics.increment_evictions();
    }

    // Decrement ref_counts for each dependency of the evicted node.
    // Without this, ref_counts grows unbounded with stale entries
    // for deps whose only referrer was the evicted node.
    for dep_id in &evicted_node.dependencies {
        if let Some(count) = ref_counts.get_mut(dep_id) {
            *count = count.saturating_sub(1);
            if *count == 0 && !graph.nodes.contains(dep_id) {
                ref_counts.remove(dep_id);
            }
        }
    }

    last_accessed.remove(&evicted_id);
    ref_counts.remove(&evicted_id);
    shared_view.remove(&evicted_id);
}

/// Re-attach the DB-recorded blockers of a just-loaded TransitiveFailure node.
async fn restore_failure_tracking(
    drv_id: &DrvId,
    graph: &mut BuildGraph,
    db: &dyn GraphDatabase,
) -> Result<()> {
    let is_transitive_failure = graph
        .get_node(drv_id)
        .is_some_and(|node| node.build_state == DrvBuildState::TransitiveFailure);
    if is_transitive_failure {
        let failed_deps = db.get_failed_dependencies(drv_id).await?;
        graph.restore_blocking_failures(drv_id, &failed_deps);
    }
    Ok(())
}

/// Ensure a node is loaded in the cache, reloading from DB if evicted
/// Returns true if the node was reloaded, false if it was already in cache
pub(super) async fn ensure_loaded(
    drv_id: &DrvId,
    graph: &mut BuildGraph,
    shared_view: &Arc<DashMap<DrvId, CachedNode>>,
    last_accessed: &mut HashMap<DrvId, Instant>,
    ref_counts: &mut HashMap<DrvId, usize>,
    db: &dyn GraphDatabase,
    metrics: Option<&dyn GraphMetricsCollector>,
) -> Result<bool> {
    if graph.nodes.contains(drv_id) {
        if let Some(metrics) = metrics {
            metrics.increment_cache_hits();
        }
        return Ok(false);
    }

    debug!("Cache miss: reloading {:?} from database", drv_id);
    let reload_start = Instant::now();
    if let Some(metrics) = metrics {
        metrics.increment_cache_misses();
        metrics.increment_cache_reloads();
    }

    let (drv, deps, dependents) = read_from_db(drv_id, db).await?;

    if let Some(evicted) = graph.insert_node(drv) {
        forget_evicted(
            evicted,
            graph,
            shared_view,
            last_accessed,
            ref_counts,
            metrics,
        );
    }
    last_accessed.insert(drv_id.clone(), Instant::now());

    let neighbours = readd_edges(drv_id, deps, dependents, graph, ref_counts);

    // A reloaded TransitiveFailure node gets its blockers back from the
    // DB so that clearing any of them still unblocks it.
    restore_failure_tracking(drv_id, graph, db).await?;

    mirror_loaded(drv_id, &neighbours, graph, shared_view);

    if let Some(metrics) = metrics {
        metrics.observe_cache_reload_duration(reload_start.elapsed().as_secs_f64());
    }
    Ok(true)
}

/// Mirror a just-loaded node into the shared view, and refresh its
/// neighbours' mirrored edge lists.
fn mirror_loaded(
    drv_id: &DrvId,
    neighbours: &[DrvId],
    graph: &BuildGraph,
    shared_view: &DashMap<DrvId, CachedNode>,
) {
    if let Some(node) = graph.get_node(drv_id) {
        shared_view.insert(drv_id.clone(), CachedNode::from_graph_node(node));
    }
    refresh_cached_edges(graph, shared_view, neighbours);
}

/// Read a drv (in its normalized loaded state), its dependencies and its
/// dependents from the DB.
async fn read_from_db(
    drv_id: &DrvId,
    db: &dyn GraphDatabase,
) -> Result<(Drv, Vec<DrvId>, Vec<DrvId>)> {
    let Some(mut drv) = db.get_drv(drv_id).await? else {
        anyhow::bail!("Drv not found in database: {:?}", drv_id);
    };
    drv.build_state = BuildGraph::normalize_loaded_state(drv.build_state);
    let deps = db.get_drv_refs(drv_id).await?;
    let dependents = db.get_drv_dependents(drv_id).await?;
    Ok((drv, deps, dependents))
}

/// Re-add a reloaded drv's edges and count its references. Returns its
/// neighbours, whose mirrored edge lists changed.
fn readd_edges(
    drv_id: &DrvId,
    deps: Vec<DrvId>,
    dependents: Vec<DrvId>,
    graph: &mut BuildGraph,
    ref_counts: &mut HashMap<DrvId, usize>,
) -> Vec<DrvId> {
    let mut neighbours = Vec::with_capacity(deps.len() + dependents.len());
    for dep_id in deps {
        graph.add_edge(drv_id.clone(), dep_id.clone());
        *ref_counts.entry(dep_id.clone()).or_insert(0) += 1;
        neighbours.push(dep_id);
    }
    for dependent_id in dependents {
        graph.add_edge(dependent_id.clone(), drv_id.clone());
        *ref_counts.entry(drv_id.clone()).or_insert(0) += 1;
        neighbours.push(dependent_id);
    }
    neighbours
}

/// Force a drv's state in the graph index and the DB (the caller has
/// already set the shared view).
pub(super) async fn update_state(
    drv_id: &DrvId,
    new_state: DrvBuildState,
    graph: &mut BuildGraph,
    db: &dyn GraphDatabase,
) -> Result<()> {
    graph.update_state(drv_id, new_state.clone());
    db.update_drv_status(drv_id, &new_state).await?;
    Ok(())
}

/// Insert new drvs and edges into the graph.
///
/// A drv that is already resident keeps its node: its state in memory is
/// current, while the row the caller read from the DB may lag behind (state
/// changes are written behind) or predate a restart. Replacing the node
/// used to resurrect stale states, e.g. a drv shown `Building` with no
/// build, and dropped its edges and blockers.
pub(super) async fn insert_drvs(
    service: &mut GraphService,
    drvs: Vec<Drv>,
    refs: Vec<(DrvId, DrvId)>,
) -> Result<()> {
    let now = Instant::now();
    for mut drv in drvs {
        let drv_id = drv.drv_path.clone();
        if service.graph.nodes.promote(&drv_id) {
            continue;
        }
        drv.build_state = BuildGraph::normalize_loaded_state(drv.build_state);
        if let Some(evicted) = service.graph.insert_node(drv) {
            forget_evicted(
                evicted,
                &service.graph,
                &service.shared_view,
                &mut service.last_accessed,
                &mut service.ref_counts,
                service.metrics.as_deref(),
            );
        }
        service.last_accessed.insert(drv_id.clone(), now);
        if let Some(node) = service.graph.get_node(&drv_id) {
            service
                .shared_view
                .insert(drv_id, CachedNode::from_graph_node(node));
        }
    }
    // Edges first: they make the dependencies of pending drvs "needed", so
    // loading the missing ones below cannot evict them.
    let missing = insert_edges(service, refs);
    load_missing_references(service, missing).await;
    Ok(())
}

/// Load referenced drvs that are not resident (evicted, traversed by an
/// earlier eval, or pushed out while this batch was inserted). Without
/// them the referrer has a dependency the graph does not know and is never
/// buildable. Loading re-adds their edges from the DB.
async fn load_missing_references(service: &mut GraphService, missing: HashSet<DrvId>) {
    for reference in missing {
        if service.graph.nodes.contains(&reference) {
            continue;
        }
        if let Err(e) = service.load(&reference).await {
            warn!("dependency {} is unknown: {:#}", reference.store_path(), e);
        }
    }
}

/// Add `refs` to the graph and mirror the touched nodes' edges. Returns
/// the references that are not resident.
fn insert_edges(service: &mut GraphService, refs: Vec<(DrvId, DrvId)>) -> HashSet<DrvId> {
    let mut touched = HashSet::new();
    let mut missing = HashSet::new();
    for (referrer, reference) in refs {
        if !service.graph.nodes.contains(&reference) {
            missing.insert(reference.clone());
        }
        let known = service
            .graph
            .get_node(&referrer)
            .is_some_and(|node| node.dependencies.contains(&reference));
        if known {
            continue;
        }
        service.graph.add_edge(referrer.clone(), reference.clone());
        *service.ref_counts.entry(reference.clone()).or_insert(0) += 1;
        touched.insert(referrer);
        touched.insert(reference);
    }
    let touched: Vec<DrvId> = touched.into_iter().collect();
    refresh_cached_edges(&service.graph, &service.shared_view, &touched);
    missing
}

/// Copy the graph's edge lists of `drvs` into their shared-view nodes.
pub(super) fn refresh_cached_edges(
    graph: &BuildGraph,
    shared_view: &DashMap<DrvId, CachedNode>,
    drvs: &[DrvId],
) {
    for drv in drvs {
        let (Some(node), Some(mut cached)) = (graph.get_node(drv), shared_view.get_mut(drv)) else {
            continue;
        };
        cached.dependencies = node.dependencies.clone().into();
        cached.dependents = node.dependents.clone().into();
    }
}
