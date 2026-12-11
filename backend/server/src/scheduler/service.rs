use std::path::PathBuf;
use std::sync::Arc;

/// Re-export NixStore types for use by other server components.
pub use nix_store::{DaemonNixStore, NixStore};
use prometheus::Registry;
use prometheus::process_collector::ProcessCollector;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::build::{BuildQueue, BuildRequest, Builder, CircuitBreakerRegistry};
use super::ingress::{BuildabilityQueue, EvalQueue, IngressService, IngressTask};
use super::recorder::{RecorderService, RecorderTask};
use crate::channels::types::ChannelTask;
use crate::config::RemoteBuilder;
use crate::db::DbService;
use crate::forge::ForgeSenders;
use crate::graph::{GraphCommand, GraphServiceHandle};
use crate::hooks::HookExecutor;
use crate::metrics::BuildMetrics;
use crate::services::AsyncService;
use crate::services::websocket::events::ServerEvent;

/// SchedulerService spins up three smaller services:
///   RequestIngress:
///         Handles taking in many drv build requests and determines
///         if the drv is "buildable", has a failed dependency, otherwise it's just queued
///   BuildQueue:
///         Receives a stream of "buildable" drvs and builds them.
///         Upon completion of a build, passes build status to RecorderService
///   RecorderService:
///         "Records" build status to the database.
///         Upon recording a successful build, it pushes a check request for
///         each downstream drv to RequestIngress service to see if the drv
///         is now "buildable"
#[allow(dead_code)]
pub struct SchedulerService {
    // Handle to the db service, useful for persisting and querying build state
    db_service: DbService,

    // Prometheus metrics registry
    metrics_registry: Arc<Registry>,

    /// Shared NixStore for daemon-protocol store queries.
    /// Components that need fast store access (evaluator, ingress)
    /// can clone this Arc.
    store: Arc<dyn NixStore>,

    // Channels to individual services
    // We may in the future need to recover an individual service, so retaining
    // a handle to the other service channels will be prequisite
    ingress_sender: mpsc::Sender<IngressTask>,
    buildability: BuildabilityQueue,
    builder_sender: mpsc::Sender<BuildRequest>,
    recorder_sender: mpsc::Sender<RecorderTask>,

    ingress_thread: JoinHandle<()>,
    builder_thread: JoinHandle<()>,
    recorder_thread: JoinHandle<()>,
    hook_thread: Option<JoinHandle<()>>,
}

impl SchedulerService {
    pub async fn new(
        db_service: DbService,
        logs_dir: PathBuf,
        remote_builders: Vec<RemoteBuilder>,
        forges: ForgeSenders,
        build_no_output_timeout_seconds: u64,
        build_max_duration_seconds: u64,
        websocket_sender: Option<broadcast::Sender<ServerEvent>>,
        graph_command_sender: mpsc::Sender<GraphCommand>,
        graph_handle: GraphServiceHandle,
        metrics_registry: Arc<Registry>,
        cache_configs: Arc<std::collections::HashMap<String, crate::config::CacheConfig>>,
        max_hook_timeout_seconds: u64,
        audit_hooks: bool,
        channel_sender: Option<mpsc::Sender<ChannelTask>>,
        cancellation_token: CancellationToken,
        eval_sandbox: sandbox::eval::EvalSandbox,
        eval_queue: EvalQueue,
    ) -> anyhow::Result<Self> {
        // Create build metrics using shared registry
        let build_metrics = BuildMetrics::new(&metrics_registry)?;

        // Register process metrics collector
        let process_collector = ProcessCollector::for_self();
        metrics_registry.register(Box::new(process_collector))?;

        // Initialize HookExecutor service
        let hook_executor = HookExecutor::new(
            logs_dir.clone(),
            max_hook_timeout_seconds,
            audit_hooks,
            db_service.pool.clone(),
        );
        let hook_sender = hook_executor.get_sender();

        let (ingress_service, ingress_sender) =
            IngressService::init(graph_handle.clone(), eval_queue);
        let buildability = ingress_service.buildability_queue();
        let (recorder_service, recorder_sender) = RecorderService::init(
            db_service.clone(),
            forges,
            websocket_sender,
            graph_command_sender,
            graph_handle.clone(),
            Some(hook_sender),
            logs_dir.clone(),
            cache_configs,
            channel_sender,
        );

        // Shared reconstitution tracker prevents duplicate iets eval-jobs
        // invocations when many GC'd drvs from the same eval are rebuilt
        let reconstitution_tracker = Arc::new(
            crate::nix::reconstitute::ReconstitutionTracker::new(eval_sandbox),
        );
        let circuit_breaker = CircuitBreakerRegistry::new();

        let mut builders = Builder::local_from_env(
            logs_dir.clone(),
            recorder_sender.clone(),
            build_metrics.clone(),
            build_no_output_timeout_seconds,
            build_max_duration_seconds,
            graph_handle.clone(),
            db_service.pool.clone(),
            reconstitution_tracker.clone(),
            circuit_breaker.clone(),
        )
        .await?;
        let fod_builders = Builder::local_from_env_fod(
            logs_dir.clone(),
            recorder_sender.clone(),
            build_metrics.clone(),
            build_no_output_timeout_seconds,
            build_max_duration_seconds,
            graph_handle.clone(),
            db_service.pool.clone(),
            reconstitution_tracker.clone(),
            circuit_breaker.clone(),
        )
        .await?;
        for remote in remote_builders {
            for remote_platform in &remote.platforms {
                circuit_breaker
                    .register(&format!("'{} {}'", remote.uri, remote.platforms.join(",")))
                    .await;
                let remote_builder = Builder::from_remote_builder(
                    remote_platform.to_string(),
                    &remote,
                    logs_dir.clone(),
                    recorder_sender.clone(),
                    build_metrics.clone(),
                    build_no_output_timeout_seconds,
                    build_max_duration_seconds,
                    graph_handle.clone(),
                    db_service.pool.clone(),
                    reconstitution_tracker.clone(),
                    circuit_breaker.clone(),
                );
                builders.push(remote_builder);
            }
        }

        // Capture builder capabilities before builders are consumed
        let feature_entries: Vec<_> = builders
            .iter()
            .chain(fod_builders.iter())
            .map(|b| super::build::BuilderCapabilities {
                platform: b.platform.clone(),
                supported_features: b.supported_features.clone(),
                mandatory_features: b.mandatory_features.clone(),
            })
            .collect();
        let builder_features = super::build::BuilderFeatureSnapshot::new(feature_entries);

        let (builder_service, builder_sender) =
            BuildQueue::init(builders, fod_builders, build_metrics).await;
        // Ingress now needs the recorder channel as well, so it can short-circuit
        // cache-hit drvs straight to "successful build" without queuing them on
        // the builder.
        // Create DaemonNixStore for daemon-protocol store queries.
        // Pool size = number of CPUs + 1 to avoid contention.
        let cpu_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let store: Arc<dyn NixStore> = Arc::new(DaemonNixStore::new(cpu_count + 1));

        let ingress_thread = ingress_service.run(
            builder_sender.clone(),
            recorder_sender.clone(),
            cancellation_token.clone(),
            db_service.pool.clone(),
            builder_features,
            store.clone(),
        );
        let recorder_thread =
            recorder_service.run(buildability.clone(), cancellation_token.clone());
        let builder_thread = builder_service.run(cancellation_token.clone());

        let hook_thread = Some(hook_executor.run(cancellation_token));

        Ok(Self {
            db_service,
            metrics_registry,
            store,
            ingress_sender,
            buildability,
            builder_sender,
            recorder_sender,
            ingress_thread,
            builder_thread,
            recorder_thread,
            hook_thread,
        })
    }

    /// Producer channel for sending build requests for eventual scheduling
    pub fn ingress_request_sender(&self) -> mpsc::Sender<IngressTask> {
        self.ingress_sender.clone()
    }

    /// Queue for buildability re-checks (see [`BuildabilityQueue`]).
    pub fn buildability_queue(&self) -> BuildabilityQueue {
        self.buildability.clone()
    }

    /// Get the Prometheus metrics registry for exposing via HTTP
    pub fn metrics_registry(&self) -> Arc<Registry> {
        self.metrics_registry.clone()
    }

    /// Get the shared NixStore instance for daemon-protocol store queries.
    pub fn store(&self) -> Arc<dyn NixStore> {
        self.store.clone()
    }

    /// Wait for all internal service threads to complete.
    /// Should be called after the cancellation token has been cancelled.
    pub async fn shutdown(self) {
        let (ingress, builder, recorder) = tokio::join!(
            self.ingress_thread,
            self.builder_thread,
            self.recorder_thread,
        );
        let hook = match self.hook_thread {
            Some(hook_thread) => hook_thread.await,
            None => Ok(()),
        };
        for (name, result) in [
            ("ingress", ingress),
            ("builder", builder),
            ("recorder", recorder),
            ("hook", hook),
        ] {
            if let Err(e) = result {
                tracing::error!("scheduler {} thread exited with error: {:?}", name, e);
            }
        }
        tracing::info!("SchedulerService shutdown gracefully");
    }
}
