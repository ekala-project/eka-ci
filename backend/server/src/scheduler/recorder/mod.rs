// Build event recorder service

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::channels::types::ChannelTask;
use crate::db::DbService;
use crate::db::model::{build_event, drv_id};
use crate::forge::ForgeSenders;
use crate::graph::{GraphCommand, GraphServiceHandle};
use crate::hooks::types::HookTask;
use crate::scheduler::ingress::BuildabilityQueue;
use crate::services::TaskJournal;
use crate::services::websocket::events::ServerEvent;

// Sub-modules
mod forge_notify;
mod hooks;
mod references;
mod request_handler;
mod size_checks;
mod size_eval;
mod state;
mod transitions;

/// `derivation` is `Arc<DrvId>` so `handle_recorder_request` can fan out the
/// drv id into multiple downstream tasks (ingress requeue, github status,
/// websocket event) via cheap `Arc::clone` refcount bumps.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RecorderTask {
    pub derivation: Arc<drv_id::DrvId>,
    pub result: build_event::DrvBuildState,
}

/// This services records the event of a build. Depending on the build result,
/// this service may also enqueue new ingress requests.
pub struct RecorderService {
    db_service: DbService,
    recorder_receiver: mpsc::Receiver<RecorderTask>,
    forges: ForgeSenders,
    websocket_sender: Option<broadcast::Sender<ServerEvent>>,
    graph_command_sender: mpsc::Sender<GraphCommand>,
    graph_handle: GraphServiceHandle,
    hook_sender: Option<mpsc::Sender<HookTask>>,
    /// Where builder threads write `{drv_hash}/build.log`; passed to hooks.
    logs_dir: PathBuf,
    cache_configs: std::sync::Arc<std::collections::HashMap<String, crate::config::CacheConfig>>,
    /// Producer side of the release-channel mpsc. Optional so test
    /// rigs and deployments that do not configure channels can still
    /// build a recorder; `None` simply suppresses all
    /// `ChannelTask::JobsetComplete` emissions.
    channel_sender: Option<mpsc::Sender<ChannelTask>>,
}

/// Encapsulation of the Recorder thread. May want to gracefully recover from
/// any one particular thread going into a bad state
pub(super) struct RecorderWorker {
    /// Buildability re-checks of referrers and unblocked drvs. Pushing
    /// never blocks or drops, so the recorder cannot deadlock with ingress.
    buildability: BuildabilityQueue,
    recorder_receiver: mpsc::Receiver<RecorderTask>,
    db_service: DbService,
    /// GitHub check runs, and GitLab/Gitea jobset statuses.
    forges: ForgeSenders,
    websocket_sender: Option<broadcast::Sender<ServerEvent>>,
    graph_command_sender: mpsc::Sender<GraphCommand>,
    graph_handle: GraphServiceHandle,
    hook_sender: Option<mpsc::Sender<HookTask>>,
    /// Where builder threads write `{drv_hash}/build.log`; passed to hooks.
    logs_dir: PathBuf,
    cache_configs: std::sync::Arc<std::collections::HashMap<String, crate::config::CacheConfig>>,
    channel_sender: Option<mpsc::Sender<ChannelTask>>,
    journal: TaskJournal<RecorderTask>,
    size_checker: size_checks::SizeChecker,
}

impl RecorderService {
    pub fn init(
        db_service: DbService,
        forges: ForgeSenders,
        websocket_sender: Option<broadcast::Sender<ServerEvent>>,
        graph_command_sender: mpsc::Sender<GraphCommand>,
        graph_handle: GraphServiceHandle,
        hook_sender: Option<mpsc::Sender<HookTask>>,
        logs_dir: PathBuf,
        cache_configs: std::sync::Arc<
            std::collections::HashMap<String, crate::config::CacheConfig>,
        >,
        channel_sender: Option<mpsc::Sender<ChannelTask>>,
    ) -> (Self, mpsc::Sender<RecorderTask>) {
        let (recorder_sender, recorder_receiver) = mpsc::channel(1_000);

        let res = Self {
            db_service,
            recorder_receiver,
            forges,
            websocket_sender,
            graph_command_sender,
            graph_handle,
            hook_sender,
            logs_dir,
            cache_configs,
            channel_sender,
        };

        (res, recorder_sender)
    }

    pub fn run(
        self,
        buildability: BuildabilityQueue,
        cancellation_token: CancellationToken,
    ) -> JoinHandle<()> {
        let pool = self.db_service.pool.clone();
        let worker = RecorderWorker::new(
            self.db_service.clone(),
            buildability,
            self.recorder_receiver,
            self.forges,
            self.websocket_sender,
            self.graph_command_sender,
            self.graph_handle,
            self.hook_sender,
            self.logs_dir,
            self.cache_configs,
            self.channel_sender,
            pool,
        );

        tokio::spawn(async move {
            worker.ingest_requests(cancellation_token).await;
        })
    }
}

/// Whether a journaled task still applies after a restart. Only results
/// that do not depend on a build are replayed: a failure or interruption
/// belongs to a build that died with the process, its drv was reset to
/// `Queued` and will be built again, and applying the old result to that
/// next build would fail a drv that has not failed.
fn replays_after_restart(task: &RecorderTask) -> bool {
    matches!(
        task.result,
        build_event::DrvBuildState::Completed(build_event::DrvBuildResult::Success)
            | build_event::DrvBuildState::UnsatisfiableRequirements
    )
}

impl RecorderWorker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        db_service: DbService,
        buildability: BuildabilityQueue,
        recorder_receiver: mpsc::Receiver<RecorderTask>,
        forges: ForgeSenders,
        websocket_sender: Option<broadcast::Sender<ServerEvent>>,
        graph_command_sender: mpsc::Sender<GraphCommand>,
        graph_handle: GraphServiceHandle,
        hook_sender: Option<mpsc::Sender<HookTask>>,
        logs_dir: PathBuf,
        cache_configs: std::sync::Arc<
            std::collections::HashMap<String, crate::config::CacheConfig>,
        >,
        channel_sender: Option<mpsc::Sender<ChannelTask>>,
        pool: sqlx::SqlitePool,
    ) -> Self {
        let size_checker = size_checks::SizeChecker::new(pool.clone(), forges.github.clone());
        Self {
            db_service,
            buildability,
            recorder_receiver,
            forges,
            websocket_sender,
            graph_command_sender,
            graph_handle,
            hook_sender,
            logs_dir,
            cache_configs,
            channel_sender,
            journal: TaskJournal::new(pool, "recorder"),
            size_checker,
        }
    }

    /// Replay un-acknowledged tasks from a previous crash (only those that
    /// still apply, see [`replays_after_restart`]).
    async fn recover_journal(&self) {
        let recovered = match self.journal.recover().await {
            Ok(recovered) => recovered,
            Err(e) => {
                warn!("failed to recover recorder journal: {:?}", e);
                return;
            },
        };
        for (jid, task) in recovered {
            if !replays_after_restart(&task) {
                info!("dropping recovered recorder task: {:?}", &task);
            } else {
                info!("replaying recovered recorder task: {:?}", &task);
                if let Err(e) = self.handle_recorder_request(&task).await {
                    warn!(
                        "Failed to handle recovered recorder request {:?}: {:?}",
                        &task, e
                    );
                    continue;
                }
            }
            if let Err(e) = self.journal.acknowledge(jid).await {
                warn!("failed to ack recovered recorder journal entry: {:?}", e);
            }
        }
    }

    async fn ingest_requests(mut self, cancellation_token: CancellationToken) {
        self.recover_journal().await;

        while let Some(request) = cancellation_token
            .run_until_cancelled(self.recorder_receiver.recv())
            .await
        {
            let task = match request {
                Some(task) => task,
                None => {
                    warn!("Recorder receiver channel closed, shutting down");
                    break;
                },
            };
            debug!("Received recorder task {:?}", &task);

            let jid = match self.journal.persist(&task).await {
                Ok(id) => Some(id),
                Err(e) => {
                    warn!("failed to journal recorder task {:?}: {:?}", &task, e);
                    None
                },
            };

            if let Err(e) = self.handle_recorder_request(&task).await {
                warn!("Failed to handle recorder request {:?}: {:?}", &task, e);
            } else if let Some(id) = jid {
                if let Err(e) = self.journal.acknowledge(id).await {
                    warn!("failed to ack recorder journal entry: {:?}", e);
                }
            }
        }

        info!("RecorderWorker service shutdown gracefully");
    }
}
