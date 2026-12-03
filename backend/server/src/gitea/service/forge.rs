//! Forge-neutral pipeline tasks on Gitea: commit statuses and jobsets.
//!
//! Gitea has no check-runs REST API, so every result is a commit status.

use anyhow::{Result, bail};
use tracing::{debug, warn};

use super::GiteaService;
use crate::forge::jobset::{JobsetDeps, create_forge_jobset, record_head_job_count};
use crate::forge::{CommitStatus, ForgeTarget, ForgeTask};
use crate::gitea::types::GiteaTask;
use crate::github::CICheckInfo;

impl GiteaService {
    pub(super) async fn handle_forge_task(&self, ci: &CICheckInfo, task: &ForgeTask) -> Result<()> {
        match task {
            ForgeTask::PostStatus { sha, status } => self.report_status(ci, sha, status).await,
            ForgeTask::Configured { job_count } => {
                record_head_job_count(ci, *job_count, &self.db_service.pool).await?;
                let status = CommitStatus::configure_complete(*job_count);
                self.report_status(ci, &ci.commit, &status).await
            },
            ForgeTask::CreateJobSet(request) => {
                let deps = JobsetDeps {
                    db_service: &self.db_service,
                    graph_handle: &self.graph_handle,
                    ingress_sender: self.ingress_sender.as_ref(),
                };
                if let Some(status) = create_forge_jobset(&deps, ci, request).await? {
                    self.report_status(ci, &ci.commit, &status).await?;
                }
                Ok(())
            },
        }
    }

    /// Post `status`; once a head's builds all succeeded, re-check auto-merge
    /// (no other event would: the merge comment may well have arrived
    /// while builds were still running).
    async fn report_status(
        &self,
        ci: &CICheckInfo,
        sha: &str,
        status: &CommitStatus,
    ) -> Result<()> {
        self.post_status(ci, sha, status).await?;
        if status.is_build_success() {
            self.request_auto_merge_check(ci, sha).await;
        }
        Ok(())
    }

    /// Queue `CheckAutoMerge` for the open pull request whose head is
    /// `sha`. The handler re-validates every gate, so over-triggering is
    /// safe. `try_send`: this runs on the service's own consumer, which
    /// must never wait on its own full queue.
    async fn request_auto_merge_check(&self, ci: &CICheckInfo, sha: &str) {
        let ForgeTarget::Gitea { domain } = &ci.forge else {
            return;
        };
        let pool = &self.db_service.pool;
        let lookup =
            crate::db::gitea::get_pr_by_head_sha(sha, domain, &ci.owner, &ci.repo_name, pool);
        let pr = match lookup.await {
            Ok(Some(pr)) if pr.state == "open" => pr,
            Ok(_) => return,
            Err(e) => {
                warn!("Failed to look up the PR for head {sha}: {e:#}");
                return;
            },
        };
        debug!("PR #{} head {sha} built; checking auto-merge", pr.pr_number);
        let task = GiteaTask::CheckAutoMerge {
            domain: domain.clone(),
            owner: ci.owner.clone(),
            repo_name: ci.repo_name.clone(),
            pr_number: pr.pr_number,
        };
        if let Err(e) = self.gitea_sender.try_send(task) {
            warn!(
                "Failed to queue CheckAutoMerge for PR #{}: {e}",
                pr.pr_number
            );
        }
    }

    /// Post a commit status on the pull request's base repository. API
    /// failures are logged: a lost status must not stall the pipeline.
    async fn post_status(&self, ci: &CICheckInfo, sha: &str, status: &CommitStatus) -> Result<()> {
        let ForgeTarget::Gitea { domain } = &ci.forge else {
            bail!("commit {} is not on Gitea", ci.commit);
        };
        let Some(client) = self.get_client(domain).await else {
            warn!("No Gitea client for domain {}", domain);
            return Ok(());
        };
        let request = status.gitea_request();
        let result = client
            .create_commit_status(&ci.owner, &ci.repo_name, sha, request)
            .await;
        match result {
            Ok(_) => debug!(
                "Posted Gitea status {}={} on {} in {}/{}",
                status.context,
                status.state.as_str(),
                sha,
                ci.owner,
                ci.repo_name
            ),
            Err(e) => warn!(
                "Failed to post Gitea status {} on {} in {}/{}: {:#}",
                status.context, sha, ci.owner, ci.repo_name, e
            ),
        }
        Ok(())
    }
}
