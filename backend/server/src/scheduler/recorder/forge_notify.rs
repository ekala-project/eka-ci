// Forge (GitHub) and channel notification logic for build events

use std::sync::Arc;

use tokio::sync::mpsc::Sender;
use tracing::warn;

use super::{RecorderTask, RecorderWorker};
use crate::channels::types::ChannelTask;
use crate::config::ChannelForge;
use crate::db::github::JobInfo;
use crate::db::model::build_event::DrvBuildState;
use crate::db::model::drv_id;
use crate::github::GitHubTask;

impl RecorderWorker {
    /// Send GitHub check-run updates, jobset completion notifications, and
    /// channel/auto-merge signals after a build state change.
    ///
    /// `blocked` are the drvs the change turned `TransitiveFailure`: they
    /// have no build event of their own, so their check runs and the
    /// jobsets of their jobs are handled here too. Before, a job blocked by
    /// a failed dependency never had its check run updated, and a jobset
    /// whose last jobs were blocked was never seen to conclude.
    pub(super) async fn notify_forge_and_channels(
        &self,
        drv: &Arc<drv_id::DrvId>,
        task: &RecorderTask,
        job_infos: &[JobInfo],
        blocked: &[drv_id::DrvId],
    ) -> anyhow::Result<()> {
        let terminal = task.result.is_terminal();
        let jobsets = if terminal {
            self.affected_jobsets(job_infos, blocked).await?
        } else {
            Vec::new()
        };

        // GitLab/Gitea jobsets report a commit status once concluded.
        if terminal {
            crate::forge::jobset::report_after_terminal_event(
                &self.db_service,
                &self.forges,
                drv,
                &jobsets,
            )
            .await;
        }

        let Some(github_sender) = &self.forges.github else {
            return Ok(());
        };

        if task.result.is_failure() {
            self.create_failure_check_runs(drv, job_infos, github_sender)
                .await?;
        }
        self.update_check_runs(drv, &task.result, github_sender)
            .await?;
        self.update_blocked_check_runs(blocked, github_sender)
            .await?;

        // Dependents that this completion unblocks are re-checked through
        // the buildability queue (see `handle_recorder_request`). Do not
        // re-dispatch the rest of the jobset here: one success used to
        // fan out into an EvalRequest per queued job, flooding ingress.

        if terminal {
            self.check_jobset_completion(&jobsets, github_sender)
                .await?;
        }
        Ok(())
    }

    /// The jobsets of `job_infos` and of the jobs among `blocked`.
    pub(super) async fn affected_jobsets(
        &self,
        job_infos: &[JobInfo],
        blocked: &[drv_id::DrvId],
    ) -> anyhow::Result<Vec<i64>> {
        let mut jobsets: Vec<i64> = job_infos.iter().map(|j| j.jobset_id).collect();
        if !blocked.is_empty() {
            let pool = &self.db_service.pool;
            jobsets.extend(crate::db::github::blocked::jobsets_of_drvs(blocked, pool).await?);
        }
        jobsets.sort_unstable();
        jobsets.dedup();
        Ok(jobsets)
    }

    /// Create check runs for a new failure that has none yet.
    async fn create_failure_check_runs(
        &self,
        drv: &Arc<drv_id::DrvId>,
        job_infos: &[JobInfo],
        github_sender: &Sender<GitHubTask>,
    ) -> anyhow::Result<()> {
        if !self
            .db_service
            .check_runs_for_drv_path(drv)
            .await?
            .is_empty()
        {
            return Ok(());
        }
        for job_info in job_infos {
            let create_task = GitHubTask::CreateFailureCheckRun {
                drv_id: Arc::clone(drv),
                jobset_id: job_info.jobset_id,
                job_attr_name: job_info.name.clone(),
                difference: job_info.difference.clone(),
            };
            if let Err(e) = github_sender.send(create_task).await {
                warn!(
                    "Failed to send CreateFailureCheckRun for {}: {:?}",
                    drv.store_path(),
                    e
                );
            }
        }
        Ok(())
    }

    /// Update the drv's check runs, if it has any. Dependency drvs rarely
    /// do; skipping them avoids flooding the GitHub service with no-ops.
    /// Size warnings follow later from the background size check.
    async fn update_check_runs(
        &self,
        drv: &Arc<drv_id::DrvId>,
        status: &DrvBuildState,
        github_sender: &Sender<GitHubTask>,
    ) -> anyhow::Result<()> {
        if self
            .db_service
            .check_runs_for_drv_path(drv)
            .await?
            .is_empty()
        {
            return Ok(());
        }
        let github_task = GitHubTask::UpdateBuildStatus {
            drv_id: Arc::clone(drv),
            status: status.clone(),
        };
        if let Err(e) = github_sender.send(github_task).await {
            warn!(
                "Failed to send GitHub update for {}: {:?}",
                drv.store_path(),
                e
            );
        }
        Ok(())
    }

    /// Report the blocked drvs that have check runs as transitive failures.
    async fn update_blocked_check_runs(
        &self,
        blocked: &[drv_id::DrvId],
        github_sender: &Sender<GitHubTask>,
    ) -> anyhow::Result<()> {
        if blocked.is_empty() {
            return Ok(());
        }
        let pool = &self.db_service.pool;
        for drv in crate::db::github::blocked::drvs_with_check_runs(blocked, pool).await? {
            let github_task = GitHubTask::UpdateBuildStatus {
                drv_id: Arc::new(drv),
                status: DrvBuildState::TransitiveFailure,
            };
            if let Err(e) = github_sender.send(github_task).await {
                warn!("Failed to send GitHub update for a blocked drv: {:?}", e);
            }
        }
        Ok(())
    }

    /// Check if any of `jobset_ids` is now fully concluded and send
    /// channel notifications and auto-merge signals.
    ///
    /// Note: the eval gate (CompleteCIEvalJob) is completed immediately
    /// after evaluation by the EvalService, not here. This method only
    /// handles downstream effects of all builds concluding.
    async fn check_jobset_completion(
        &self,
        jobset_ids: &[i64],
        github_sender: &Sender<GitHubTask>,
    ) -> anyhow::Result<()> {
        for &jobset_id in jobset_ids {
            if !self.db_service.all_jobs_concluded(jobset_id).await? {
                continue;
            }
            self.on_jobset_concluded(jobset_id, github_sender).await?;
        }
        Ok(())
    }

    /// Notify the channel service, and request an auto-merge check if the
    /// jobset has no new or changed failures.
    async fn on_jobset_concluded(
        &self,
        jobset_id: i64,
        github_sender: &Sender<GitHubTask>,
    ) -> anyhow::Result<()> {
        let has_failures = self
            .db_service
            .jobset_has_new_or_changed_failures(jobset_id)
            .await?;
        let jobset_info = self.db_service.get_jobset_info(jobset_id).await?;

        if let Some(channel_sender) = &self.channel_sender {
            let channel_task = ChannelTask::JobsetComplete {
                forge: ChannelForge::GitHub,
                owner: jobset_info.owner.clone(),
                repo: jobset_info.repo_name.clone(),
                sha: jobset_info.sha.clone(),
            };
            if let Err(e) = channel_sender.send(channel_task).await {
                warn!(
                    "Failed to send ChannelTask::JobsetComplete for jobset {}: {:?}",
                    jobset_id, e
                );
            }
        }

        if !has_failures {
            crate::github::service::request_auto_merge_check(
                &self.db_service,
                &jobset_info,
                github_sender,
            )
            .await;
        }
        Ok(())
    }
}
