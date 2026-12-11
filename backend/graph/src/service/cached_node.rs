// Cached node data for lockfree concurrent access

use std::sync::Arc;

use shared::types::{Drv, DrvBuildState, DrvId};

/// A graph node as mirrored in the shared view.
///
/// `build_state` here is the authority for scheduling: every scheduler
/// transition is a compare-and-set on it (see
/// [`super::GraphServiceHandle::transition`]), and the graph service copies
/// it to its own indexes and to the DB behind the scenes.
#[derive(Debug, Clone)]
pub struct CachedNode {
    pub drv_id: DrvId,
    pub system: String,
    pub required_system_features: Option<String>,
    pub is_fod: bool,
    pub build_state: DrvBuildState,
    /// Immutable shared reference to dependencies for cheap cloning
    pub dependencies: Arc<[DrvId]>,
    /// Direct dependents (referrers), so finding the drvs a build unblocks
    /// does not scan the whole view.
    pub dependents: Arc<[DrvId]>,
    /// Failed build attempts counted against the retry budget (a drv is
    /// built at most twice). Held in memory only: a drv loaded in
    /// `FailedRetry` has used one attempt, any other drv none.
    pub failed_attempts: u8,
}

impl CachedNode {
    pub(super) fn from_graph_node(node: &crate::graph::GraphNode) -> Self {
        let failed_attempts = u8::from(node.build_state == DrvBuildState::FailedRetry);
        Self {
            drv_id: node.drv_id.clone(),
            system: node.system.clone(),
            required_system_features: node.required_system_features.clone(),
            is_fod: node.is_fod,
            build_state: node.build_state.clone(),
            dependencies: node.dependencies.clone().into(),
            dependents: node.dependents.clone().into(),
            failed_attempts,
        }
    }

    /// Convert CachedNode to Drv
    /// Note: prefer_local_build is always false as it's not persisted in DB
    pub fn to_drv(&self) -> Drv {
        Drv {
            drv_path: self.drv_id.clone(),
            system: self.system.clone(),
            prefer_local_build: false,
            required_system_features: self.required_system_features.clone(),
            is_fod: self.is_fod,
            build_state: self.build_state.clone(),
            output_size: None,
            closure_size: None,
            pname: None,
            version: None,
            license_json: None,
            maintainers_json: None,
            meta_position: None,
            broken: None,
            insecure: None,
        }
    }
}
