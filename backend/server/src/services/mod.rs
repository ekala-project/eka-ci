use std::sync::Arc;

use anyhow::{Context, Result};
use prometheus::Registry;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::channel;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::ai::AiClient;
use crate::auth::{JwtService, OAuthConfig};
use crate::channels::ChannelService;
use crate::ci::RepoReader;
use crate::client::UnixService;
use crate::config::Config;
use crate::db::DbService;
use crate::git::GitService;
use crate::gitea::GiteaService;
use crate::github::{self, GitHubService};
use crate::gitlab::GitLabService;
use crate::graph::{GraphCommand, GraphService, GraphServiceHandle};
use crate::metrics::{ChangeSummaryMetrics, GraphMetrics, NixEvalMetrics, WebhookMetrics};
use crate::nix::{EvalService, EvalTask};
use crate::scheduler::{BuildabilityQueue, SchedulerService};
use crate::search_index::SearchIndexService;
use crate::services::checks::ChecksExecutor;
use crate::services::skills::SkillsExecutor;
use crate::web::WebService;

mod async_service;
pub use async_service::AsyncService;

pub mod task_journal;
pub use task_journal::TaskJournal;

mod shutdown;
pub mod spawn;
pub use spawn::spawn_logged;

mod checks;
pub mod skills;
mod startup_summary;

pub mod websocket;
pub use websocket::WebSocketService;

pub async fn start_services(config: Config) -> Result<()> {
    let config_summary = startup_summary::StartupSummary::capture(&config);

    let db_service = DbService::new(&config.db_path)
        .await
        .context("attempted to create DB pool")?;

    let db_pool = db_service.pool.clone();

    // Seed operator-declared admins so a fresh database is never left
    // without anyone able to approve PRs or use the admin API.
    db_service
        .seed_admins(&config.admins)
        .await
        .context("failed to seed admins from config")?;
    if !config.admins.is_empty() {
        info!("Seeded {} admin(s) from config", config.admins.len());
    } else if config.require_approval {
        warn!(
            "require_approval is enabled (the default) but no [[admins]] are configured: PRs \
             only build for users already approved in the database. Add [[admins]] or set \
             require_approval = false."
        );
    }

    // Prune stale RebuildImpactCache rows on startup. The cache is a
    // memoisation layer for `/v1/commits/{sha}/rebuild-impact`; rows
    // older than 7 days are very unlikely to be queried again and
    // letting the table grow unbounded would slowly bloat the SQLite
    // file. Cleanup is best-effort: a failure here logs at WARN but
    // does not abort startup.
    match crate::change_summary::cache::cleanup_old_entries(
        &db_pool,
        crate::change_summary::cache::DEFAULT_CACHE_TTL_DAYS,
    )
    .await
    {
        Ok(0) => {},
        Ok(n) => info!("Pruned {n} stale RebuildImpactCache rows on startup"),
        Err(err) => warn!("RebuildImpactCache startup cleanup failed: {err:?}"),
    }

    // Wrap GitHub App configs in Arc for sharing across services
    let github_app_configs = Arc::new(config.github_apps.clone());

    // Register every configured GitHub App (or the deprecated env-var
    // app). Each app's client is used for the repositories it serves.
    let ordered_app_configs = config
        .github_app_order
        .iter()
        .filter_map(|id| config.github_apps.get(id).cloned())
        .collect();
    let maybe_github_apps = github::GitHubApps::register(ordered_app_configs)
        .await
        .context("failed to register GitHub app")?;

    // Create shared metrics registry for all services
    let metrics_registry = Arc::new(Registry::new());

    // Create GraphService for in-memory build state tracking
    let (graph_command_sender, graph_command_receiver) = channel::<GraphCommand>(50_000);

    // Create GraphMetrics and register with shared registry
    let graph_metrics =
        GraphMetrics::new(&metrics_registry).context("failed to create GraphMetrics")?;

    let graph_service = GraphService::new(
        Box::new(db_service.clone()),
        graph_command_receiver,
        Some(Box::new((*graph_metrics).clone())),
        config.graph_lru_capacity,
    )
    .await
    .context("failed to initialize GraphService")?;
    let graph_handle = graph_service.handle(graph_command_sender.clone());

    // Register ChangeSummaryMetrics on the shared registry so the
    // change-summary endpoints + GitHub posting handler can observe.
    let change_summary_metrics = ChangeSummaryMetrics::new(&metrics_registry)
        .context("failed to register change-summary metrics")?;

    // Create a standalone ingress channel for the GitHub service to
    // dispatch build requests after computing jobset diffs. The receiver
    // side is forwarded into the scheduler's ingress service below.
    let (github_ingress_sender, github_ingress_receiver) =
        channel::<crate::scheduler::IngressTask>(1000);

    // Create a pre-allocated eval sender for the GitHub service to
    // dispatch passthru.tests evaluations. The actual eval_sender is
    // created later (line ~233), so we use a separate channel here and
    // forward messages into the real eval channel below.
    let (github_eval_sender, github_eval_receiver) = channel::<EvalTask>(100);

    // GitLab and Gitea queue merge/pull request builds through the same
    // ingress bridge as the GitHub service.
    let forge_ingress_sender = github_ingress_sender.clone();

    // Create GitHubService
    let maybe_github_service = if let Some(ref github_apps) = maybe_github_apps {
        Some(
            GitHubService::new(
                db_service.clone(),
                github_apps.clone(),
                graph_handle.clone(),
                Some(change_summary_metrics.clone()),
                Some(github_ingress_sender),
                Some(github_eval_sender),
                config.logs_dir.clone(),
            )
            .await?
            .with_default_merge_method(config.default_merge_method.clone()),
        )
    } else {
        None
    };

    let forge_domains = crate::forge::ConfiguredDomains::from_config(&config);
    // Create GitLabService with configuration
    let gitlab_service = GitLabService::new(
        db_service.clone(),
        graph_handle.clone(),
        Some(change_summary_metrics.clone()),
        &config.gitlab_instances,
        Some(forge_ingress_sender.clone()),
    )
    .await?;

    // Create GiteaService with configuration
    let gitea_service = GiteaService::new(
        db_service.clone(),
        graph_handle.clone(),
        Some(change_summary_metrics.clone()),
        &config.gitea_instances,
        Some(forge_ingress_sender),
    )
    .await?
    .with_default_merge_method(config.default_merge_method.clone());

    info!(
        "GraphService initialized with {} drvs",
        graph_handle.node_count()
    );

    // Create WebSocket service for real-time updates
    let websocket_service = WebSocketService::new();
    let websocket_sender = Some(websocket_service.event_sender());

    let maybe_github_sender = maybe_github_service.as_ref().map(|x| x.get_sender());
    let gitlab_sender = Some(gitlab_service.get_sender());
    let gitea_sender = Some(gitea_service.get_sender());
    // Statuses are only routed to forges with configured instances.
    let forge_senders = crate::forge::ForgeSenders {
        github: maybe_github_sender.clone(),
        gitlab: gitlab_sender
            .clone()
            .filter(|_| !config.gitlab_instances.is_empty()),
        gitea: gitea_sender
            .clone()
            .filter(|_| !config.gitea_instances.is_empty()),
    };

    // Wrap cache configs in Arc for sharing across services
    let cache_configs = Arc::new(config.caches.clone());

    // ChannelService must be constructed before SchedulerService so its
    // sender can be plumbed into RecorderService. The RecorderService
    // emits `ChannelTask::JobsetComplete` whenever a jobset reaches a
    // fully-terminal state, which is how an in-flight channel
    // evaluation gets the signal to re-snapshot and finalise.
    // Construct SearchIndexService (if configured) before ChannelService
    // so its sender can be plumbed into ChannelService for post-promotion
    // index generation dispatch.
    let search_index_service = config
        .search_index
        .as_ref()
        .map(|si_config| SearchIndexService::new(si_config.clone(), db_pool.clone()));
    let search_index_sender = search_index_service.as_ref().map(|s| s.get_sender());

    let channels_registry = Arc::new(config.channels.clone());
    let channel_service = ChannelService::new(
        db_service.clone(),
        channels_registry.clone(),
        maybe_github_apps.clone(),
        maybe_github_sender.clone(),
        search_index_sender.clone(),
    );
    let channel_sender = channel_service.get_sender();

    let cancellation_token = CancellationToken::new();

    let (eval_sandbox, check_sandbox) = build_sandboxes(&config).await?;

    let scheduler_service = SchedulerService::new(
        db_service.clone(),
        config.logs_dir.clone(),
        config.remote_builders,
        forge_senders.clone(),
        config.build_no_output_timeout_seconds,
        config.build_max_duration_seconds,
        websocket_sender,
        graph_command_sender.clone(),
        graph_handle.clone(),
        metrics_registry.clone(),
        cache_configs,
        config.security.max_hook_timeout_seconds,
        config.security.audit_hooks,
        Some(channel_sender.clone()),
        cancellation_token.clone(),
        eval_sandbox.clone(),
    )
    .await?;

    // Forward GitHub service ingress requests to the scheduler's
    // ingress service. This bridge lets the GitHub service dispatch
    // build requests for new/changed packages after jobset diff
    // without holding a direct reference to the scheduler.
    {
        let ingress_fwd = scheduler_service.ingress_request_sender();
        let cancel = cancellation_token.clone();
        spawn_logged("github-ingress-forwarder", async move {
            let mut rx = github_ingress_receiver;
            while let Some(task) = cancel.run_until_cancelled(rx.recv()).await.flatten() {
                if ingress_fwd.send(task).await.is_err() {
                    break;
                }
            }
        });
    }

    let (eval_sender, eval_receiver) = channel::<EvalTask>(1000);

    // M4: register eval-jobs observability metrics on the shared
    // Prometheus registry so `/v1/metrics` exposes truncation counters
    // and output-size histograms to operators.
    let nix_eval_metrics = NixEvalMetrics::new(&scheduler_service.metrics_registry())
        .context("failed to register eval-jobs metrics")?;

    let eval_service = EvalService::new(
        eval_sender.clone(),
        eval_receiver,
        db_service.clone(),
        forge_senders.clone(),
        graph_command_sender.clone(),
        Some(nix_eval_metrics),
        eval_sandbox,
    );

    // Forward GitHub service eval requests (passthru.tests) to the
    // eval service. This bridge lets the GitHub service dispatch eval
    // tasks without holding a direct reference to the eval service.
    {
        let eval_fwd = eval_sender.clone();
        let cancel = cancellation_token.clone();
        spawn_logged("github-eval-forwarder", async move {
            let mut rx = github_eval_receiver;
            while let Some(task) = cancel.run_until_cancelled(rx.recv()).await.flatten() {
                if eval_fwd.send(task).await.is_err() {
                    break;
                }
            }
        });
    }

    // Create ChecksExecutor service
    let checks_service = ChecksExecutor::new(
        db_service.clone(),
        maybe_github_sender.clone(),
        check_sandbox,
    );
    let check_sender = checks_service.get_sender();

    // Create SkillsExecutor service (if models are configured)
    let ai_client = AiClient::from_registry(&config.models)
        .await
        .context("failed to build AI client from model registry")?;
    let ai_client = Arc::new(ai_client);

    let skills_service = if ai_client.has_models() {
        let svc = SkillsExecutor::new(
            db_service.clone(),
            maybe_github_sender.clone(),
            ai_client.clone(),
        );
        Some(svc)
    } else {
        None
    };
    let skill_sender = skills_service.as_ref().map(|s| s.get_sender());

    let maybe_github_sender = maybe_github_service.as_ref().map(|x| x.get_sender());
    let repo_service = RepoReader::new(
        eval_sender.clone(),
        Some(check_sender.clone()),
        skill_sender.clone(),
        forge_senders.clone(),
        db_service.clone(),
    )?;
    let repo_sender = repo_service.get_sender();

    let git_service = GitService::new(repo_sender.clone(), db_service.pool.clone())?;
    let eval_reconciler = maybe_github_apps.clone().map(|github_apps| {
        crate::github::EvalReconciler::new(
            github_apps,
            db_service.clone(),
            git_service.get_sender(),
            crate::github::ApprovalPolicy {
                pull_requests: config.require_approval,
                merge_queue: config.merge_queue_require_approval,
            },
            github_app_configs.clone(),
            crate::github::Channels {
                configs: channels_registry.clone(),
                sender: Some(channel_sender.clone()),
            },
        )
    });

    // Create JWT service and OAuth config for authentication.
    // M2: the JWT secret is stored as `Redacted<String>` so that it
    // cannot leak through `Debug` formatting of `Config`; expose the
    // raw string here because `JwtService::new` takes `&str`.
    let jwt_service = JwtService::new(config.oauth.jwt_secret.expose());
    let oauth_config = OAuthConfig {
        client_id: config.oauth.client_id.clone(),
        client_secret: config.oauth.client_secret.clone(),
        redirect_url: config.oauth.redirect_url.clone(),
        admin_github_ids: Arc::new(config.admins.iter().map(|a| a.github_id).collect()),
    };

    // Initialize GitHub API client for permission checking
    let github_client = Arc::new(crate::auth::GitHubApiClient::new());

    // Register WebhookMetrics with the scheduler's metrics registry so
    // `/v1/metrics` scrapes include webhook signature counters.
    let webhook_metrics = WebhookMetrics::new(&scheduler_service.metrics_registry())
        .context("failed to register webhook metrics")?;

    let web_service = WebService::bind_to_address(
        &config.web.address,
        git_service.get_sender(),
        maybe_github_sender.clone(),
        gitlab_sender,
        gitea_sender,
        forge_domains,
        Some(scheduler_service.ingress_request_sender()),
        maybe_github_apps,
        scheduler_service.metrics_registry(),
        config.require_approval,
        config.merge_queue_require_approval,
        db_service.clone(),
        graph_handle.clone(),
        jwt_service,
        oauth_config,
        config.logs_dir.clone(),
        config.static_dir.clone(),
        websocket_service.clone(),
        github_app_configs.clone(),
        config.security.webhook_secret.clone(),
        config.security.allow_insecure_webhooks,
        webhook_metrics,
        github_client,
        config.default_merge_method.clone(),
        config.web.allowed_origins.clone(),
        Some(change_summary_metrics.clone()),
        channels_registry.clone(),
        Some(channel_sender.clone()),
        config.search_index.clone(),
        search_index_sender.clone(),
        config.mcp.clone(),
        config.metrics.clone(),
    )
    .await
    .context("failed to start web service")?;

    let unix_service = UnixService::bind_to_path(
        &config.unix.socket_path,
        eval_sender.clone(),
        repo_sender.clone(),
        db_service.clone(),
        git_service.get_sender(),
        scheduler_service.ingress_request_sender(),
        maybe_github_sender.clone(),
    )
    .await
    .context("failed to start unix service")?;

    // Use `bind_addr` instead of the `addr` + `port` given by the user, to ensure the printed
    // address is always correct (even for funny things like setting the port to 0).
    info!(
        "Serving Eka CI web service on http://{}",
        web_service.bind_addr(),
    );
    info!(
        "Listening for client connection on {}",
        unix_service
            .bind_addr()
            .as_pathname()
            .map_or("<<unnamed socket>>".to_owned(), |path| path
                .display()
                .to_string())
    );

    // Bind before spawning services so a bad [grpc] listen aborts cleanly.
    let grpc_handle = crate::grpc::start(config.grpc.as_ref(), &cancellation_token).await?;

    // Note: AsyncService::run() already spawns internally, so we don't wrap in tokio::spawn
    let token = &cancellation_token;
    let mut handles = shutdown::ServiceHandles::default();
    handles.push(
        "GraphService",
        tokio::spawn(graph_service.run(token.clone())),
    );
    handles.push("GitService", git_service.run(token.clone()));
    handles.push("RepoReader", repo_service.run(token.clone()));
    handles.push("EvalService", eval_service.run(token.clone()));
    handles.push("ChecksExecutor", checks_service.run(token.clone()));
    handles.push_opt(
        "SkillsExecutor",
        skills_service.map(|s| s.run(token.clone())),
    );
    handles.push("UnixService", tokio::spawn(unix_service.run(token.clone())));
    handles.push("WebService", tokio::spawn(web_service.run(token.clone())));
    handles.push_opt(
        "GitHubService",
        maybe_github_service.map(|s| s.run(token.clone())),
    );
    handles.push_opt(
        "EvalReconciler",
        eval_reconciler.map(|r| r.run(token.clone())),
    );
    handles.push("GitLabService", gitlab_service.run(token.clone()));
    handles.push("GiteaService", gitea_service.run(token.clone()));
    handles.push("ChannelService", channel_service.run(token.clone()));
    handles.push_opt(
        "SearchIndexService",
        search_index_service.map(|s| s.run(token.clone())),
    );
    handles.push_opt("GrpcServer", grpc_handle);

    let mut sigterm = signal(SignalKind::terminate()).context("failed to get sigterm handle")?;
    let mut sigint = signal(SignalKind::interrupt()).context("failed to get sigint handle")?;

    enqueue_buildable_builds(&graph_handle, &scheduler_service.buildability_queue()).await?;

    config_summary.log();

    tokio::select! {
        biased;
        _ = sigterm.recv() => {
            info!("Received SIGTERM, gracefully shutting down");
        }
        _ = sigint.recv() => {
            info!("Received SIGINT, gracefully shutting down");
        }
    }

    cancellation_token.cancel();

    // Wait for the services to shutdown, aborting any that ignore the
    // cancellation token past the deadline.
    handles.push(
        "SchedulerService",
        tokio::spawn(scheduler_service.shutdown()),
    );
    handles.join(shutdown::SHUTDOWN_DEADLINE).await;

    db_pool.close().await;

    info!("Database service pool closed");
    info!("Shutdown complete");

    Ok(())
}

async fn build_sandboxes(
    config: &crate::config::Config,
) -> Result<(sandbox::eval::EvalSandbox, sandbox::check::CheckSandbox)> {
    let policy = config
        .sandbox
        .network_policy()
        .context("invalid [sandbox] network policy")?;
    let sandbox = sandbox::Sandbox::locate(config.sandbox.helper_path.as_deref())
        .context("sandbox unavailable")?
        .with_network_policy(policy);
    sandbox
        .preflight_network()
        .await
        .context("sandbox preflight failed")?;
    let sandbox = Arc::new(sandbox);
    Ok((
        sandbox::eval::EvalSandbox::new(sandbox.clone(), config.eval.sandbox_config()),
        sandbox::check::CheckSandbox::new(sandbox, config.checks.limits())
            .with_dev_shell_limits(config.eval.shell_limits()),
    ))
}

/// Re-check every drv that may be ready to build after a restart.
///
/// Buildability re-checks are held in memory (see `BuildabilityQueue`), so
/// any pending at shutdown or crash are gone. Re-check every Buildable drv
/// and every Queued drv whose deps have all succeeded (the spec's
/// `crash_recovery`), instead of leaving the latter to the periodic sweep.
async fn enqueue_buildable_builds(
    graph_handle: &GraphServiceHandle,
    buildability: &BuildabilityQueue,
) -> Result<()> {
    let buildable = graph_handle.get_buildable_drvs().await?;
    let queued_ready: Vec<_> = graph_handle
        .shared_view()
        .iter()
        .filter(|e| {
            e.value().build_state == shared::types::DrvBuildState::Queued
                && graph_handle.is_buildable(e.key())
        })
        .map(|e| e.key().clone())
        .collect();

    info!(
        "Checking {} buildable and {} ready queued drvs for build candidates",
        buildable.len(),
        queued_ready.len()
    );
    for shared_drv_id in buildable.into_iter().chain(queued_ready) {
        let server_drv_id = crate::graph_compat::to_server_drv_id(&shared_drv_id)?;
        buildability.push(std::sync::Arc::new(server_drv_id));
    }

    Ok(())
}
