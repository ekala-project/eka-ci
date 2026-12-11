//! Lossless, deduplicated, never-blocking queue of drvs for ingress.
//!
//! Ingress has two kinds of follow-up work that producers must be able to
//! hand over without ever waiting on ingress:
//!
//! * buildability re-checks ([`super::BuildabilityQueue`]), pushed by the
//!   recorder when a build succeeds and by the periodic sweep;
//! * eval requests ([`super::EvalQueue`]), pushed by the GitHub service
//!   when it dispatches the new/changed packages of a jobset.
//!
//! Both used to go through the bounded ingress channel. `try_send` dropped
//! work whenever the channel was full, and a blocking `send` closed a wait
//! cycle: ingress blocks on the recorder (cache hits), the recorder blocks
//! on the GitHub service (check-run updates), and the serial GitHub
//! service blocked on ingress while dispatching a jobset. Once all three
//! channels were full every builder slot sat waiting to report to the
//! recorder and nothing was built.
//!
//! [`DrvQueue`] never blocks and never drops: pushes go into an in-memory
//! FIFO and a drv already pending is not queued twice. This matches the
//! spec's `ingress_queue: Set[DrvId]` (`inv_buildable_check_pending`).
//!
//! The queue is not journaled. Its contents are lost on a crash and
//! recovered at startup, which re-checks every FailedRetry drv and every
//! Queued drv whose deps have all succeeded or that has a failed dep
//! (see `ingress::sweep::recheck_candidates`).
//!
//! A drv may be pushed any number of times: ingress dispatches it only on
//! a compare-and-set from Queued/FailedRetry, so a re-check of a drv that
//! is already dispatched, building or finished does nothing.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use crate::db::model::drv_id::DrvId;

/// Drvs handled per wake-up, so the ingress channel and the other queue
/// keep being served while a large batch is pending.
pub(super) const DRAIN_BATCH: usize = 512;

#[derive(Default)]
struct Pending {
    order: VecDeque<Arc<DrvId>>,
    members: HashSet<Arc<DrvId>>,
}

/// Cloneable handle to a shared drv queue.
#[derive(Clone, Default)]
pub struct DrvQueue {
    pending: Arc<Mutex<Pending>>,
    notify: Arc<Notify>,
}

impl DrvQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue `drv` unless it is already pending.
    /// Never blocks.
    pub fn push(&self, drv: Arc<DrvId>) {
        let added = {
            let mut pending = self.lock();
            if pending.members.insert(Arc::clone(&drv)) {
                pending.order.push_back(drv);
                true
            } else {
                false
            }
        };
        if added {
            self.notify.notify_one();
        }
    }

    /// Number of pending drvs.
    pub fn len(&self) -> usize {
        self.lock().order.len()
    }

    /// Whether no drv is pending.
    pub fn is_empty(&self) -> bool {
        self.lock().order.is_empty()
    }

    /// Wait until a drv may be pending.
    pub(super) async fn notified(&self) {
        self.notify.notified().await;
    }

    /// Take up to `max` pending drvs, oldest first. A drv taken here is no
    /// longer pending, so pushing it again queues it again.
    pub(super) fn pop_batch(&self, max: usize) -> Vec<Arc<DrvId>> {
        let mut pending = self.lock();
        let n = max.min(pending.order.len());
        let batch: Vec<_> = pending.order.drain(..n).collect();
        for drv in &batch {
            pending.members.remove(drv);
        }
        batch
    }

    /// Wake the consumer again (used when a drain left items behind).
    pub(super) fn renotify(&self) {
        self.notify.notify_one();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        // The critical sections cannot panic halfway through an update, so
        // a poisoned lock still guards consistent data.
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    fn drv(name: &str) -> Arc<DrvId> {
        Arc::new(DrvId::from_str(&format!("/nix/store/{}-{name}.drv", "a".repeat(32))).unwrap())
    }

    #[test]
    fn pending_drv_is_not_queued_twice() {
        let queue = DrvQueue::new();
        queue.push(drv("a"));
        queue.push(drv("b"));
        queue.push(drv("a"));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.pop_batch(10), vec![drv("a"), drv("b")]);
    }

    #[test]
    fn popped_drv_can_be_queued_again() {
        let queue = DrvQueue::new();
        queue.push(drv("a"));
        assert_eq!(queue.pop_batch(10), vec![drv("a")]);
        queue.push(drv("a"));
        assert_eq!(queue.pop_batch(10), vec![drv("a")]);
    }

    #[test]
    fn batches_are_fifo_and_bounded() {
        let queue = DrvQueue::new();
        for name in ["a", "b", "c"] {
            queue.push(drv(name));
        }
        assert_eq!(queue.pop_batch(2), vec![drv("a"), drv("b")]);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.pop_batch(2), vec![drv("c")]);
        assert!(queue.pop_batch(2).is_empty());
    }

    #[test]
    fn push_never_blocks_past_any_bound() {
        let queue = DrvQueue::new();
        for i in 0..100_000 {
            queue.push(drv(&format!("d{i}")));
        }
        assert_eq!(queue.len(), 100_000);
    }

    #[tokio::test]
    async fn push_wakes_a_waiting_consumer() {
        let queue = DrvQueue::new();
        let waiter = queue.clone();
        let handle = tokio::spawn(async move { waiter.notified().await });
        tokio::task::yield_now().await;
        queue.push(drv("a"));
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("consumer was not woken")
            .unwrap();
    }

    #[tokio::test]
    async fn push_before_waiting_is_not_lost() {
        let queue = DrvQueue::new();
        queue.push(drv("a"));
        tokio::time::timeout(std::time::Duration::from_secs(1), queue.notified())
            .await
            .expect("stored wake-up was lost");
    }
}
