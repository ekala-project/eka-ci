use std::sync::Arc;

use nix_store::NixStore;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::db::model::drv_id;
use crate::graph::GraphServiceHandle;
use crate::scheduler::build::{BuildRequest, BuilderFeatureSnapshot};
use crate::scheduler::recorder::RecorderTask;
use crate::services::TaskJournal;

mod dispatch;
mod drv_queue;
mod queues;
mod rebuild;
mod substitution;
#[cfg(test)]
mod substitution_tests;
mod sweep;
#[cfg(test)]
mod tests;
pub use queues::{BuildabilityQueue, EvalQueue};
pub use sweep::queue_rechecks;

/// This acts as the service which filters incoming drv build requests
/// and determines if the drv is "buildable", already successful,
/// already failed, has a dependency failure, otherwise it will mark it as queued.
pub struct IngressService {
    graph_handle: GraphServiceHandle,
    request_receiver: mpsc::Receiver<IngressTask>,
    buildability: BuildabilityQueue,
    evals: EvalQueue,
}

pub struct IngressWorker {
    /// To receive requests for updating or inserting drvs
    request_receiver: mpsc::Receiver<IngressTask>,
    /// To send buildable requests to builder service
    buildable_sender: mpsc::Sender<BuildRequest>,
    /// To short-circuit cache hits straight to "successful build" without
    /// going through the builder thread.
    recorder_sender: mpsc::Sender<RecorderTask>,
    graph_handle: GraphServiceHandle,
    journal: TaskJournal<IngressTask>,
    builder_features: BuilderFeatureSnapshot,
    /// Buildability re-checks; lossless and never blocks the producers.
    buildability: BuildabilityQueue,
    /// Store queries for the substitution check (output validity).
    store: Arc<dyn NixStore>,
    /// Eval requests from the forge services; lossless and never blocks
    /// the producers (see [`EvalQueue`]).
    evals: EvalQueue,
}

/// Variants carry `Arc<DrvId>` so fan-out senders (recorder, webhooks,
/// nix eval) can `Arc::clone` instead of cloning the inner `String`
/// when the same drv crosses multiple channel hops.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum IngressTask {
    /// This is a Drv which was determined by an evaluation
    /// The actual status is unknown. Could be new, or could have already completed.
    EvalRequest(Arc<drv_id::DrvId>),
    /// This is a Drv which we can safely assume had already added and
    /// a dependency was successfully built, and now we should recheck to
    /// to see if the Drv is now buildable
    CheckBuildable(Arc<drv_id::DrvId>),
    /// Re-run the substitution check for this drv. Normally fired
    /// implicitly during `EvalRequest` handling; exposed as a task so
    /// operators / tests can re-trigger it explicitly (e.g. after a
    /// remote cache becomes reachable).
    ///
    /// Not yet constructed in production code — kept on the public
    /// task surface for forthcoming admin endpoints. Silence the
    /// dead-code lint until a caller lands.
    #[allow(dead_code)]
    CheckSubstitution(Arc<drv_id::DrvId>),
    /// Rebuild a failed drv by resetting it to Queued and clearing failure tracking
    RebuildFailed(Arc<drv_id::DrvId>),
    /// Rebuild all failed drvs in the system
    RebuildAllFailed,
}

impl IngressService {
    /// `evals` is created by the caller so producers constructed before
    /// the scheduler (the forge services) can hold a handle to it.
    pub fn init(
        graph_handle: GraphServiceHandle,
        evals: EvalQueue,
    ) -> (Self, mpsc::Sender<IngressTask>) {
        let (request_sender, request_receiver) = mpsc::channel(50_000);

        let res = Self {
            graph_handle,
            request_receiver,
            buildability: BuildabilityQueue::new(),
            evals,
        };

        (res, request_sender)
    }

    /// Handle for queueing buildability re-checks (see [`BuildabilityQueue`]).
    pub fn buildability_queue(&self) -> BuildabilityQueue {
        self.buildability.clone()
    }

    pub fn run(
        self,
        buildable_sender: mpsc::Sender<BuildRequest>,
        recorder_sender: mpsc::Sender<RecorderTask>,
        cancellation_token: CancellationToken,
        pool: sqlx::SqlitePool,
        builder_features: BuilderFeatureSnapshot,
        store: Arc<dyn NixStore>,
    ) -> JoinHandle<()> {
        let worker = IngressWorker {
            request_receiver: self.request_receiver,
            buildable_sender,
            recorder_sender,
            graph_handle: self.graph_handle,
            journal: TaskJournal::new(pool, "ingress"),
            builder_features,
            buildability: self.buildability,
            store,
            evals: self.evals,
        };
        tokio::spawn(async move {
            worker.ingest_requests(cancellation_token).await;
        })
    }
}

impl IngressWorker {
    /// Replay un-acknowledged tasks from a previous crash.
    async fn recover_journal(&self) {
        let recovered = match self.journal.recover().await {
            Ok(recovered) => recovered,
            Err(e) => {
                warn!("failed to recover ingress journal: {:?}", e);
                return;
            },
        };
        for (jid, task) in recovered {
            info!("replaying recovered ingress task: {:?}", &task);
            if let Err(e) = self.handle_ingress_request(&task).await {
                warn!(
                    "Failed to handle recovered ingress request {:?}: {:?}",
                    &task, e
                );
            } else if let Err(e) = self.journal.acknowledge(jid).await {
                warn!("failed to ack recovered ingress journal entry: {:?}", e);
            }
        }
    }

    async fn ingest_requests(mut self, cancellation_token: CancellationToken) {
        self.recover_journal().await;

        // Periodic safety-net sweep for drvs that should be dispatched or
        // blocked but have no pending re-check (see `sweep_buildable_drvs`).
        let mut sweep_interval = tokio::time::interval(std::time::Duration::from_secs(60));
        // Don't pile up ticks while we're busy processing tasks.
        sweep_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip the immediate first tick.
        sweep_interval.tick().await;

        loop {
            tokio::select! {
                request = self.request_receiver.recv() => {
                    let Some(task) = request else {
                        warn!("Ingress receiver channel closed, shutting down");
                        break;
                    };
                    self.handle_journaled_request(task).await;
                },
                _ = self.buildability.notified() => {
                    self.drain_buildable().await;
                },
                _ = self.evals.notified() => {
                    self.drain_evals().await;
                },
                _ = sweep_interval.tick() => {
                    self.sweep_buildable_drvs().await;
                },
                _ = cancellation_token.cancelled() => {
                    break;
                },
            }
        }

        info!("IngressWorker service shutdown gracefully");
    }

    /// Persist → handle → acknowledge one ingress channel task.
    async fn handle_journaled_request(&self, task: IngressTask) {
        let jid = match self.journal.persist(&task).await {
            Ok(id) => Some(id),
            Err(e) => {
                warn!("failed to journal ingress task {:?}: {:?}", &task, e);
                None
            },
        };

        if let Err(e) = self.handle_ingress_request(&task).await {
            warn!("Failed to handle ingress request {:?}: {:?}", &task, e);
        } else if let Some(id) = jid {
            if let Err(e) = self.journal.acknowledge(id).await {
                warn!("failed to ack ingress journal entry: {:?}", e);
            }
        }
    }

    async fn handle_ingress_request(&self, task: &IngressTask) -> anyhow::Result<()> {
        use IngressTask::*;

        match task {
            EvalRequest(drv) => self.handle_eval_task(drv).await?,
            CheckBuildable(drv) => self.dispatch_if_ready(drv).await?,
            CheckSubstitution(drv) => {
                // Standalone re-check: if cached, short-circuit; otherwise no-op.
                // Errors here are non-fatal (substitution check is best-effort).
                if let Err(e) = self.handle_check_substitution_task(drv).await {
                    warn!(
                        "substitution check failed for {}: {:?}",
                        drv.store_path(),
                        e
                    );
                }
            },
            RebuildFailed(drv) => self.handle_rebuild_failed_task(drv).await?,
            RebuildAllFailed => self.handle_rebuild_all_failed_task().await?,
        }

        // `drv` above is `&Arc<DrvId>`; handlers accept `&DrvId` via Arc deref coercion.

        Ok(())
    }
}
