//! The two [`DrvQueue`]s ingress drains alongside its channel.
//!
//! They are distinct types so a handle for one cannot be wired in where the
//! other is expected: an eval request runs the substitution check, a
//! buildability re-check does not.

use std::ops::Deref;

use tracing::warn;

use super::IngressWorker;
use super::drv_queue::{DRAIN_BATCH, DrvQueue};

/// Buildability re-checks: drvs that may have become buildable because a
/// dependency finished. Handled as `IngressTask::CheckBuildable`.
#[derive(Clone, Default)]
pub struct BuildabilityQueue(DrvQueue);

/// Eval requests: drvs whose state is unknown and which should first be
/// checked for substitution. Handled as `IngressTask::EvalRequest`.
#[derive(Clone, Default)]
pub struct EvalQueue(DrvQueue);

impl BuildabilityQueue {
    pub fn new() -> Self {
        Self::default()
    }
}

impl EvalQueue {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Deref for BuildabilityQueue {
    type Target = DrvQueue;

    fn deref(&self) -> &DrvQueue {
        &self.0
    }
}

impl Deref for EvalQueue {
    type Target = DrvQueue;

    fn deref(&self) -> &DrvQueue {
        &self.0
    }
}

impl IngressWorker {
    /// Handle one batch of pending buildability re-checks.
    pub(super) async fn drain_buildable(&self) {
        let batch = self.buildability.pop_batch(DRAIN_BATCH);
        for drv in &batch {
            if let Err(e) = self.handle_check_buildable_task(drv).await {
                warn!("buildability check of {}: {:?}", drv.store_path(), e);
            }
        }
        if !self.buildability.is_empty() {
            self.buildability.renotify();
        }
    }

    /// Handle one batch of pending eval requests.
    pub(super) async fn drain_evals(&self) {
        let batch = self.evals.pop_batch(DRAIN_BATCH);
        for drv in &batch {
            if let Err(e) = self.handle_eval_task(drv).await {
                warn!("eval request for {}: {:?}", drv.store_path(), e);
            }
        }
        if !self.evals.is_empty() {
            self.evals.renotify();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;

    use super::*;
    use crate::db::model::drv_id::DrvId;

    fn drv(name: &str) -> Arc<DrvId> {
        Arc::new(DrvId::from_str(&format!("/nix/store/{}-{name}.drv", "a".repeat(32))).unwrap())
    }

    #[test]
    fn the_queues_are_independent() {
        let buildability = BuildabilityQueue::new();
        let evals = EvalQueue::new();
        evals.push(drv("a"));
        assert!(buildability.is_empty());
        // The same drv may be pending in both: an eval request and a
        // buildability re-check are different work.
        buildability.push(drv("a"));
        assert_eq!(evals.pop_batch(10), vec![drv("a")]);
        assert_eq!(buildability.pop_batch(10), vec![drv("a")]);
    }

    #[test]
    fn clones_share_one_queue() {
        let producer = EvalQueue::new();
        let consumer = producer.clone();
        producer.push(drv("a"));
        assert_eq!(consumer.pop_batch(10), vec![drv("a")]);
    }
}
