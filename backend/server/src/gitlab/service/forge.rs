//! Forge-neutral pipeline tasks on GitLab: commit statuses and jobsets.

use anyhow::{Result, bail};
use tracing::{debug, warn};

use super::GitLabService;
use crate::forge::jobset::{JobsetDeps, create_forge_jobset, record_head_job_count};
use crate::forge::{CommitStatus, ForgeTarget, ForgeTask};
use crate::github::CICheckInfo;
use crate::gitlab::types::GitLabTask;

impl GitLabService {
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
    /// (no other event would: approvals and the merge comment may well
    /// have arrived while builds were still running).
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

    /// Queue `CheckAutoMerge` for the open merge request whose head is
    /// `sha`. The handler re-validates every gate, so over-triggering is
    /// safe. `try_send`: this runs on the service's own consumer, which
    /// must never wait on its own full queue.
    async fn request_auto_merge_check(&self, ci: &CICheckInfo, sha: &str) {
        let ForgeTarget::GitLab { domain, project_id } = &ci.forge else {
            return;
        };
        let pool = &self.db_service.pool;
        let mr = match crate::db::gitlab::get_mr_by_head_sha(sha, domain, *project_id, pool).await {
            Ok(Some(mr)) if mr.state == "opened" => mr,
            Ok(_) => return,
            Err(e) => {
                warn!("Failed to look up the MR for head {sha}: {e:#}");
                return;
            },
        };
        debug!("MR !{} head {sha} built; checking auto-merge", mr.mr_iid);
        let task = GitLabTask::CheckAutoMerge {
            domain: domain.clone(),
            project_id: *project_id,
            mr_iid: mr.mr_iid,
        };
        if let Err(e) = self.gitlab_sender.try_send(task) {
            warn!("Failed to queue CheckAutoMerge for MR !{}: {e}", mr.mr_iid);
        }
    }

    /// Post a commit status on the merge request's target project. API
    /// failures are logged: a lost status must not stall the pipeline.
    async fn post_status(&self, ci: &CICheckInfo, sha: &str, status: &CommitStatus) -> Result<()> {
        let ForgeTarget::GitLab { domain, project_id } = &ci.forge else {
            bail!("commit {} is not on GitLab", ci.commit);
        };
        let Some(client) = self.get_client(domain).await else {
            warn!("No GitLab client for domain {}", domain);
            return Ok(());
        };
        let request = status.gitlab_request();
        match client.create_commit_status(*project_id, sha, request).await {
            Ok(_) => debug!(
                "Posted GitLab status {}={} on {} in project {}",
                status.context,
                status.state.as_str(),
                sha,
                project_id
            ),
            Err(e) => warn!(
                "Failed to post GitLab status {} on {} in project {}: {:#}",
                status.context, sha, project_id, e
            ),
        }
        Ok(())
    }
}
