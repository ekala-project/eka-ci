// GitHub service orchestration and task processing

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use octocrab::Octocrab;
use octocrab::models::CheckRunId;
use tokio::sync::{Mutex, mpsc};
use tracing::{error, info, warn};

use crate::db::DbService;
use crate::github::GitHubApps;
use crate::graph::GraphServiceHandle;
use crate::metrics::ChangeSummaryMetrics;
use crate::scheduler::EvalQueue;
use crate::services::{AsyncService, TaskJournal};

/// Debounce window before the aggregated change-summary check is posted.
pub(crate) const CHANGE_SUMMARY_DEBOUNCE: Duration = Duration::from_secs(5 * 60);

// Sub-modules
pub mod actions;
mod auto_merge;
pub mod build_report;
mod change_summary;
mod checks;
mod concluded;
mod gate_kind;
pub mod graphql_batch;
mod installations;
mod jobsets;
mod log_tail;
mod passthru_filter;
mod size_warning;
mod task_handler;
mod types;

pub(crate) use concluded::request_auto_merge_check;
pub use types::{CICheckInfo, Commit, GitHubTask, JobDifference, Owner};

/// This service will be response for pushing/posting events to GitHub
pub struct GitHubService {
    // Channels to individual services
    // We may in the future need to recover an individual service, so retaining
    // a handle to the other service channels will be prequisite
    db_service: DbService,
    /// Registered GitHub Apps; routes each repository to its app.
    github_apps: GitHubApps,
    github_receiver: Option<mpsc::Receiver<GitHubTask>>,
    github_sender: mpsc::Sender<GitHubTask>,
    github_configure_checks: Mutex<HashMap<Commit, CheckRunId>>,
    github_eval_checks: Mutex<HashMap<(Commit, String), CheckRunId>>,
    /// Dedup guard so a single debounce timer fires per head SHA.
    change_summary_pending: Mutex<HashSet<Commit>>,
    /// Graph handle used to compute rebuild-impact for change summaries.
    graph_handle: GraphServiceHandle,
    /// Computes and posts change-summary checks in the background.
    change_summary: change_summary::ChangeSummaryRunner,
    /// Ingress eval queue for dispatching build requests after jobset
    /// diff. Pushing never blocks: this service is serial, and ingress
    /// waits on it indirectly (ingress -> recorder -> GitHub service).
    eval_queue: Option<EvalQueue>,
    /// Eval sender for dispatching passthru.tests evaluations.
    eval_sender: Option<mpsc::Sender<crate::nix::EvalTask>>,
    /// Rate limiter to avoid flooding the GitHub API endpoint.
    rate_limiter: ApiRateLimiter,
    /// Batches check run updates for GraphQL flush (separate rate limit budget).
    pub(crate) batcher: Arc<graphql_batch::CheckRunBatcher>,
    journal: TaskJournal<GitHubTask>,
    /// Server-configured fallback merge method for auto/comment merges.
    default_merge_method: String,
    /// Build log directory (`Config.logs_dir`); logs live at
    /// `{logs_dir}/{drv_hash}/build.log`.
    logs_dir: std::path::PathBuf,
}

/// Upper bound on a single GitHub task. Generous: some tasks (jobset
/// creation, check-run resyncs) issue many rate-limited API calls.
const GITHUB_TASK_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Attempts per task when GitHub rejects it for rate limiting. Each retry
/// waits for the backoff GitHub asked for; the total is bounded by
/// [`GITHUB_TASK_TIMEOUT`], after which the task stays journaled.
const MAX_RATE_LIMITED_ATTEMPTS: u32 = 4;

/// Rate limiter that enforces a minimum interval between API calls.
/// GitHub's own limits (headers, 429/403 backoff) are enforced by the
/// client's [`crate::github::rate_limit`] layer.
pub(crate) struct ApiRateLimiter {
    min_interval: Duration,
    last_call: Mutex<tokio::time::Instant>,
}

impl ApiRateLimiter {
    fn new(requests_per_second: f64) -> Self {
        let min_interval = Duration::from_secs_f64(1.0 / requests_per_second);
        Self {
            min_interval,
            last_call: Mutex::new(tokio::time::Instant::now()),
        }
    }

    /// Wait until enough time has passed since the last call.
    async fn acquire(&self) {
        let mut last = self.last_call.lock().await;
        let elapsed = last.elapsed();
        if elapsed < self.min_interval {
            tokio::time::sleep(self.min_interval - elapsed).await;
        }
        *last = tokio::time::Instant::now();
    }
}

/// Check if an error is a GitHub rate-limit rejection: a 429, or a 403
/// whose message names a (primary or secondary) rate limit.
pub(crate) fn is_rate_limited(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|e| e.downcast_ref::<octocrab::Error>())
        .any(|e| match e {
            octocrab::Error::GitHub { source, .. } => {
                is_rate_limit_status(source.status_code, &source.message)
            },
            _ => false,
        })
}

fn is_rate_limit_status(status: http::StatusCode, message: &str) -> bool {
    status == http::StatusCode::TOO_MANY_REQUESTS
        || (status == http::StatusCode::FORBIDDEN
            && message.to_ascii_lowercase().contains("rate limit"))
}

impl GitHubService {
    pub async fn new(
        db_service: DbService,
        github_apps: GitHubApps,
        graph_handle: GraphServiceHandle,
        change_summary_metrics: Option<Arc<ChangeSummaryMetrics>>,
        eval_queue: Option<EvalQueue>,
        eval_sender: Option<mpsc::Sender<crate::nix::EvalTask>>,
        logs_dir: std::path::PathBuf,
    ) -> anyhow::Result<Self> {
        installations::sync_installations(&db_service, &github_apps).await;

        let pool = db_service.pool.clone();
        let change_summary = change_summary::ChangeSummaryRunner::new(
            db_service.clone(),
            graph_handle.clone(),
            change_summary_metrics,
        );
        let (github_sender, github_receiver) = mpsc::channel(1_000);
        Ok(Self {
            db_service,
            github_apps,
            github_receiver: Some(github_receiver),
            github_sender,
            github_configure_checks: Mutex::new(HashMap::new()),
            github_eval_checks: Mutex::new(HashMap::new()),
            change_summary_pending: Mutex::new(HashSet::new()),
            change_summary,
            graph_handle,
            eval_queue,
            eval_sender,
            // ~10 req/sec keeps well under GitHub's 5000/hr app limit
            // while still being responsive for check_run updates.
            rate_limiter: ApiRateLimiter::new(10.0),
            batcher: Arc::new(graphql_batch::CheckRunBatcher::new()),
            journal: TaskJournal::new(pool, "github"),
            default_merge_method: crate::auto_merge::DEFAULT_MERGE_METHOD.to_string(),
            logs_dir,
        })
    }

    /// Set the fallback merge method (server `default_merge_method`).
    pub fn with_default_merge_method(mut self, method: String) -> Self {
        self.default_merge_method = method;
        self
    }

    pub fn get_sender(&self) -> mpsc::Sender<GitHubTask> {
        self.github_sender.clone()
    }

    #[allow(dead_code)] // Called via AsyncService trait dispatch
    pub fn take_receiver(&mut self) -> Option<mpsc::Receiver<GitHubTask>> {
        self.github_receiver.take()
    }

    /// Installation client of the GitHub App serving `owner/repo`.
    fn octocrab_for_repo(&self, owner: &str, repo: &str) -> Result<Octocrab> {
        self.github_apps.for_repo(owner, repo, None)
    }
}

// ============================================================================
// AsyncService trait implementation
// ============================================================================

impl AsyncService<GitHubTask> for GitHubService {
    fn get_sender(&self) -> mpsc::Sender<GitHubTask> {
        self.github_sender.clone()
    }

    fn take_receiver(&mut self) -> Option<mpsc::Receiver<GitHubTask>> {
        self.github_receiver.take()
    }

    fn task_journal(&self) -> Option<&TaskJournal<GitHubTask>> {
        Some(&self.journal)
    }

    /// Override the default run() to spawn a GraphQL batch flush loop
    /// alongside the task processing loop.
    fn run(
        mut self,
        cancel_token: tokio_util::sync::CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let receiver = self.take_receiver().expect("receiver was already taken");

            // Spawn the batcher flush loop
            let batcher = self.batcher.clone();
            let flush_cancel = cancel_token.clone();
            let github_apps = self.github_apps.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(5));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = flush_cancel.cancelled() => break,
                        _ = interval.tick() => {
                            batcher
                                .flush(|owner, repo| github_apps.for_repo(owner, repo, None))
                                .await;
                        }
                    }
                }
            });

            self.serve(receiver, cancel_token).await;
        })
    }

    async fn handle_task(&self, task: GitHubTask) -> Result<()> {
        // The service is serial, so one hung task would stall every PR.
        // Bound it; a timed-out task stays journaled and is replayed (a
        // bounded number of times) on the next start.
        tokio::time::timeout(GITHUB_TASK_TIMEOUT, self.handle_task_with_retry(&task))
            .await
            .with_context(|| {
                format!(
                    "GitHub task {} timed out after {GITHUB_TASK_TIMEOUT:?}",
                    task_variant_name(&task)
                )
            })?
    }

    async fn handle_failure(&mut self, error: anyhow::Error) {
        error!("GitHubService task failed: {:?}", error);
    }

    async fn handle_closure(&mut self) {
        info!("GitHubService shutting down");
    }
}

impl GitHubService {
    /// Queue a follow-up task on this service's own channel without
    /// blocking. The service is serial and the only consumer of its
    /// channel, so awaiting a send while the channel is full would block it
    /// forever. When the channel is full the send moves to a background
    /// task, so the follow-up may run after tasks queued later.
    pub(super) fn enqueue_self(&self, task: GitHubTask) {
        let name = task_variant_name(&task);
        if !crate::services::send_or_spawn("github-enqueue-self", &self.github_sender, task) {
            warn!("GitHub task channel closed, dropping {name}");
        }
    }

    async fn handle_task_with_retry(&self, task: &GitHubTask) -> Result<()> {
        let mut attempt = 1;
        loop {
            match self.handle_github_task(task).await {
                Err(e) if is_rate_limited(&e) && attempt < MAX_RATE_LIMITED_ATTEMPTS => {
                    // The client layer already holds requests for any
                    // backoff it saw in the headers; this covers 403s
                    // recognised only by their message.
                    let wait = self
                        .github_apps
                        .ensure_rate_limit_backoff(std::time::Instant::now());
                    warn!(
                        "GitHub task {} rate limited (attempt {attempt}), retrying in {wait:?}",
                        task_variant_name(task)
                    );
                    attempt += 1;
                },
                result => return result,
            }
        }
    }
}

/// The enum variant of `task` (e.g. `CreateJobSet`), for log messages
/// where the full `Debug` output would be too large.
fn task_variant_name(task: &GitHubTask) -> String {
    let debug = format!("{task:?}");
    debug
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_status_classification() {
        use http::StatusCode;
        assert!(is_rate_limit_status(StatusCode::TOO_MANY_REQUESTS, ""));
        assert!(is_rate_limit_status(
            StatusCode::FORBIDDEN,
            "You have exceeded a secondary rate limit. Please wait a few minutes."
        ));
        assert!(is_rate_limit_status(
            StatusCode::FORBIDDEN,
            "API rate limit exceeded for installation ID 1."
        ));
        assert!(!is_rate_limit_status(
            StatusCode::FORBIDDEN,
            "Resource not accessible by integration"
        ));
        assert!(!is_rate_limit_status(StatusCode::NOT_FOUND, "rate limit"));
    }

    #[test]
    fn task_variant_name_strips_fields() {
        let task = GitHubTask::CreateChangeSummaryCheck {
            ci_check_info: Arc::new(CICheckInfo {
                commit: "abc".into(),
                base_commit: None,
                owner: "o".into(),
                repo_name: "r".into(),
                branch: None,
                forge: Default::default(),
            }),
            job: "core-pkgs".into(),
        };
        assert_eq!(task_variant_name(&task), "CreateChangeSummaryCheck");
    }
}
