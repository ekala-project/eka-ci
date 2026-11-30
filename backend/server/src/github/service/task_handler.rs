// GitHub task dispatcher

use anyhow::{Context, Result};
use tracing::{debug, warn};

use super::GitHubService;
use crate::github::output_limit::cap_output;
use crate::github::service::{GitHubTask, actions};

impl GitHubService {
    pub(super) async fn handle_github_task(&self, task: &GitHubTask) -> Result<()> {
        use octocrab::params::checks::{CheckRunConclusion, CheckRunStatus};

        match task {
            GitHubTask::UpdateBuildStatus { drv_id, status } => {
                let check_runs = self.db_service.check_runs_for_drv_path(drv_id).await?;

                // For failures, fetch the last 25 lines of the build log
                let log_tail = if status.is_failure() {
                    self.fetch_log_tail(drv_id, 25).await
                } else {
                    None
                };

                for check_run in check_runs {
                    // Check if this is a coalesced gate by querying variant count
                    let variant_states = self
                        .db_service
                        .variant_states_for_check_run(check_run.check_run_id)
                        .await?;

                    let is_coalesced = variant_states.len() > 1;

                    if is_coalesced {
                        self.update_coalesced_check_run(
                            &check_run,
                            drv_id,
                            status,
                            &variant_states,
                        )
                        .await?;
                    } else {
                        // Non-coalesced: update directly as before
                        let (gql_status, gql_conclusion) =
                            crate::github::service::graphql_batch::build_state_to_graphql(status);

                        if let Some(node_id) = &check_run.node_id {
                            let repo_node_id = self
                                .get_repo_node_id(&check_run.repo_owner, &check_run.repo_name)
                                .await;
                            if let Some(repo_node_id) = repo_node_id {
                                self.batcher
                                    .queue_update_with_log(
                                        (&check_run.repo_owner, &check_run.repo_name),
                                        &repo_node_id,
                                        node_id,
                                        gql_status,
                                        gql_conclusion,
                                        log_tail.clone(),
                                    )
                                    .await;
                                continue;
                            }
                        }
                        // Fallback: REST API for check runs without node_id
                        debug!(
                            "Updating checkrun status of {} (REST fallback)",
                            &check_run.check_run_id
                        );
                        self.rate_limiter.acquire().await;
                        let octocrab =
                            self.octocrab_for_repo(&check_run.repo_owner, &check_run.repo_name)?;
                        check_run
                            .send_gh_update_with_log(&octocrab, status, log_tail.as_deref())
                            .await?;
                    }
                }
            },
            GitHubTask::UpdateBuildStatusWithSizeWarning {
                drv_id,
                status,
                baseline_size,
                current_size,
                increase_percent,
                threshold_percent,
                base_branch,
                metric,
            } => {
                let warning = super::size_warning::SizeWarningReport {
                    metric: *metric,
                    base_branch,
                    baseline_size: *baseline_size,
                    current_size: *current_size,
                    increase_percent: *increase_percent,
                    threshold_percent: *threshold_percent,
                };
                self.handle_update_build_status_with_size_warnings(drv_id, status, &[warning])
                    .await?;
            },
            GitHubTask::UpdateBuildStatusWithSizeWarnings {
                drv_id,
                status,
                warnings,
            } => {
                let reports: Vec<_> = warnings
                    .iter()
                    .map(super::size_warning::SizeWarningReport::from_warning)
                    .collect();
                self.handle_update_build_status_with_size_warnings(drv_id, status, &reports)
                    .await?;
            },
            GitHubTask::ReportBuildSuccess { drv_id, report } => {
                self.handle_report_build_success(drv_id, report).await?;
            },
            GitHubTask::CreateJobSet {
                ci_check_info,
                name,
                jobs,
                config_json,
                selected_jobs,
            } => {
                self.create_job_set(
                    ci_check_info,
                    name,
                    jobs,
                    config_json.as_deref(),
                    selected_jobs.as_ref(),
                )
                .await?;
            },
            GitHubTask::CreateCIConfigureGate { ci_check_info } => {
                let octocrab =
                    self.octocrab_for_repo(&ci_check_info.owner, &ci_check_info.repo_name)?;
                let check_run = actions::create_ci_configure_gate(&octocrab, ci_check_info).await?;
                self.github_configure_checks
                    .lock()
                    .await
                    .insert(ci_check_info.commit.clone(), check_run.id);
            },
            GitHubTask::CompleteCIConfigureGate {
                ci_check_info,
                summary,
            } => {
                let octocrab =
                    self.octocrab_for_repo(&ci_check_info.owner, &ci_check_info.repo_name)?;
                let check_run_id = self
                    .github_configure_checks
                    .lock()
                    .await
                    .remove(&ci_check_info.commit)
                    .context("No configure gate check run found for commit")?;
                actions::update_ci_configure_gate_with_summary(
                    &octocrab,
                    ci_check_info,
                    check_run_id,
                    CheckRunStatus::Completed,
                    CheckRunConclusion::Success,
                    summary,
                )
                .await?;
            },
            GitHubTask::CreateCIEvalJob {
                ci_check_info,
                job_title,
            } => {
                let octocrab =
                    self.octocrab_for_repo(&ci_check_info.owner, &ci_check_info.repo_name)?;
                let check_run =
                    actions::create_ci_eval_job(&octocrab, job_title, ci_check_info).await?;
                self.github_eval_checks.lock().await.insert(
                    (ci_check_info.commit.clone(), job_title.clone()),
                    check_run.id,
                );
            },
            GitHubTask::CompleteCIEvalJob {
                ci_check_info,
                job_name,
                conclusion,
                summary,
            } => {
                let octocrab =
                    self.octocrab_for_repo(&ci_check_info.owner, &ci_check_info.repo_name)?;
                // Try in-memory map first, then fall back to GitHub API lookup
                // (the map is empty after server restarts)
                let check_run_id = match self
                    .github_eval_checks
                    .lock()
                    .await
                    .remove(&(ci_check_info.commit.clone(), job_name.clone()))
                {
                    Some(id) => id,
                    None => {
                        // Look up the check run by name from GitHub API
                        let check_name = format!("EkaCI: Evaluate Job ({})", job_name);
                        match actions::find_check_run_by_name(
                            &octocrab,
                            &ci_check_info.owner,
                            &ci_check_info.repo_name,
                            &ci_check_info.commit,
                            &check_name,
                        )
                        .await
                        {
                            Ok(Some(id)) => id,
                            Ok(None) => {
                                warn!(
                                    "No eval gate check run found for {}/{} commit {} job {}",
                                    ci_check_info.owner,
                                    ci_check_info.repo_name,
                                    ci_check_info.commit,
                                    job_name
                                );
                                return Ok(());
                            },
                            Err(e) => {
                                warn!("Failed to look up eval gate check run: {:?}", e);
                                return Ok(());
                            },
                        }
                    },
                };
                actions::update_ci_eval_job(
                    &octocrab,
                    ci_check_info,
                    check_run_id,
                    CheckRunStatus::Completed,
                    (*conclusion).into(),
                    summary.as_deref(),
                )
                .await?;
            },
            GitHubTask::CancelCheckRunsForCommit { ci_check_info } => {
                self.handle_cancel_check_runs_for_commit(ci_check_info)
                    .await?;
            },
            GitHubTask::CreateFailureCheckRun {
                drv_id,
                jobset_id,
                job_attr_name,
                difference,
            } => {
                self.handle_create_failure_check_run(drv_id, *jobset_id, job_attr_name, difference)
                    .await?;
            },
            GitHubTask::CreateApprovalRequiredCheckRun {
                ci_check_info,
                username,
            } => {
                let octocrab =
                    self.octocrab_for_repo(&ci_check_info.owner, &ci_check_info.repo_name)?;
                actions::create_approval_required_check_run(&octocrab, ci_check_info, username)
                    .await?;
            },
            GitHubTask::FailCIEvalJob {
                ci_check_info,
                job_name,
                errors,
            } => {
                let octocrab =
                    self.octocrab_for_repo(&ci_check_info.owner, &ci_check_info.repo_name)?;
                actions::fail_ci_eval_job(&octocrab, ci_check_info, job_name, errors).await?;
            },
            GitHubTask::CreateCheckRun {
                owner,
                repo_name,
                sha,
                check_name,
                check_result_id,
            } => {
                self.handle_create_check_run(owner, repo_name, sha, check_name, *check_result_id)
                    .await?;
            },
            GitHubTask::CheckComplete(result) => {
                let octocrab = self.octocrab_for_repo(&result.owner, &result.repo_name)?;
                actions::update_check_run(
                    &octocrab,
                    &result.owner,
                    &result.repo_name,
                    result.check_run_id,
                    &result.check_name,
                    result.success,
                    result.exit_code,
                    &result.stdout,
                    &result.stderr,
                    result.duration_ms,
                )
                .await?;
            },
            GitHubTask::CheckFailed(result) => {
                let octocrab = self.octocrab_for_repo(&result.owner, &result.repo_name)?;
                actions::update_check_run(
                    &octocrab,
                    &result.owner,
                    &result.repo_name,
                    result.check_run_id,
                    &result.check_name,
                    result.success,
                    result.exit_code,
                    &result.stdout,
                    &result.stderr,
                    result.duration_ms,
                )
                .await?;
            },
            GitHubTask::CheckAutoMerge {
                owner,
                repo_name,
                pr_number,
            } => {
                self.handle_check_auto_merge(owner, repo_name, *pr_number)
                    .await?;
            },
            GitHubTask::CreateDependencyChangesGate {
                ci_check_info,
                jobset_id,
                base_jobset_id,
            } => {
                self.handle_create_dependency_changes_gate(
                    ci_check_info,
                    *jobset_id,
                    *base_jobset_id,
                )
                .await?;
            },
            GitHubTask::CreateChangeSummaryCheck { ci_check_info, job } => {
                self.handle_create_change_summary_check(ci_check_info, job)
                    .await?;
            },
            GitHubTask::CreateChannelPromotionCheck {
                owner,
                repo_name,
                sha,
                channel_name,
                promotion_status,
                blocked_reason,
            } => {
                self.handle_create_channel_promotion_check(
                    owner,
                    repo_name,
                    sha,
                    channel_name,
                    *promotion_status,
                    blocked_reason.as_deref(),
                )
                .await?;
            },
            GitHubTask::ProcessMergeCommand {
                owner,
                repo_name,
                pr_number,
                comment_id,
                requester_id,
                requester_login,
                body,
                comment_created_at,
            } => {
                self.handle_process_merge_command(
                    owner,
                    repo_name,
                    *pr_number,
                    *comment_id,
                    *requester_id,
                    requester_login,
                    body,
                    comment_created_at,
                )
                .await?;
            },
            GitHubTask::CommentMergeDriftCancelled {
                owner,
                repo_name,
                pr_number,
                expected_sha,
                actual_sha,
                requester_login,
            } => {
                self.handle_comment_merge_drift_cancelled(
                    owner,
                    repo_name,
                    *pr_number,
                    expected_sha,
                    actual_sha,
                    requester_login,
                )
                .await?;
            },
            GitHubTask::ReactToComment {
                owner,
                repo_name,
                comment_id,
                content,
            } => {
                let octocrab = self.octocrab_for_repo(owner, repo_name)?;
                if let Err(e) =
                    actions::add_comment_reaction(&octocrab, owner, repo_name, *comment_id, content)
                        .await
                {
                    warn!(
                        "Failed to react {} to comment {} on {}/{}: {:?}",
                        content, comment_id, owner, repo_name, e
                    );
                }
            },
            GitHubTask::PostIssueComment {
                owner,
                repo_name,
                issue_number,
                body,
            } => {
                let octocrab = self.octocrab_for_repo(owner, repo_name)?;
                if let Err(e) =
                    actions::post_issue_comment(&octocrab, owner, repo_name, *issue_number, body)
                        .await
                {
                    warn!(
                        "Failed to post comment on {}/{}#{}: {:?}",
                        owner, repo_name, issue_number, e
                    );
                }
            },
            GitHubTask::ResyncCheckRuns { sha } => {
                self.handle_resync_check_runs(sha).await?;
            },
            GitHubTask::SkillComplete(result)
            | GitHubTask::SkillFailed(result)
            | GitHubTask::SkillError(result) => {
                self.handle_skill_result(result).await?;
            },
        }
        Ok(())
    }

    async fn handle_skill_result(
        &self,
        result: &crate::skills::types::SkillResultMessage,
    ) -> anyhow::Result<()> {
        use octocrab::params::checks::{CheckRunConclusion, CheckRunStatus};

        let octocrab = self.octocrab_for_repo(&result.owner, &result.repo_name)?;

        let conclusion = if result.error || result.advisory {
            CheckRunConclusion::Neutral
        } else if result.success {
            CheckRunConclusion::Success
        } else {
            CheckRunConclusion::Failure
        };

        let title = format_skill_title(result);
        let summary = format_skill_summary(result);
        let text = format_skill_findings(result);

        let output = octocrab::params::checks::CheckRunOutput {
            title,
            summary: cap_output(summary),
            text: if text.is_empty() {
                None
            } else {
                Some(cap_output(text))
            },
            annotations: vec![],
            images: vec![],
        };

        octocrab
            .checks(&result.owner, &result.repo_name)
            .update_check_run(octocrab::models::CheckRunId(result.check_run_id as u64))
            .status(CheckRunStatus::Completed)
            .conclusion(conclusion)
            .output(output)
            .send()
            .await?;

        tracing::debug!(
            "Updated skill check run {} for '{}'",
            result.check_run_id,
            result.skill_name,
        );

        Ok(())
    }
}

impl GitHubService {
    /// Update a coalesced (multi-variant) gate with the aggregate state of its
    /// variants, using `status` for `drv_id` because the DB may not reflect it
    /// yet.
    pub(super) async fn update_coalesced_check_run(
        &self,
        check_run: &crate::db::github::CheckRun,
        drv_id: &crate::db::model::DrvId,
        status: &crate::db::model::build_event::DrvBuildState,
        variant_states: &[crate::db::github::VariantBuildState],
    ) -> Result<()> {
        // Coalesced gate: compute aggregate status across all
        // variants, using the incoming status for the drv that
        // triggered this update (DB may not reflect it yet).
        let states: Vec<_> = variant_states
            .iter()
            .map(|v| {
                if v.drv_path == *drv_id {
                    status.clone()
                } else {
                    v.build_state.clone()
                }
            })
            .collect();
        let agg_state = crate::github::service::jobsets::aggregate_build_state(&states);
        let summary =
            crate::github::service::jobsets::build_variant_summary_from_states(variant_states);

        let (gql_status, gql_conclusion) =
            crate::github::service::graphql_batch::build_state_to_graphql(&agg_state);

        if let Some(node_id) = &check_run.node_id {
            let repo_node_id = self
                .get_repo_node_id(&check_run.repo_owner, &check_run.repo_name)
                .await;
            if let Some(repo_node_id) = repo_node_id {
                self.batcher
                    .queue_update_with_output(
                        (&check_run.repo_owner, &check_run.repo_name),
                        &repo_node_id,
                        node_id,
                        gql_status,
                        gql_conclusion,
                        "Variant Status".to_string(),
                        summary,
                    )
                    .await;
                return Ok(());
            }
        }

        // REST fallback for coalesced gate
        debug!(
            "Updating coalesced checkrun {} (REST fallback)",
            &check_run.check_run_id
        );
        self.rate_limiter.acquire().await;
        let octocrab = self.octocrab_for_repo(&check_run.repo_owner, &check_run.repo_name)?;
        check_run
            .send_gh_update_with_summary(
                &octocrab,
                &agg_state,
                "Variant Status",
                &crate::github::service::jobsets::build_variant_summary_from_states(variant_states),
            )
            .await?;
        Ok(())
    }
}

fn format_skill_title(result: &crate::skills::types::SkillResultMessage) -> String {
    if result.error {
        "Skill error — needs review".to_string()
    } else if result.success {
        "Skill passed".to_string()
    } else {
        "Skill failed".to_string()
    }
}

fn format_skill_summary(result: &crate::skills::types::SkillResultMessage) -> String {
    let status = if result.error {
        format!("# Skill: {} — Error\n\n", result.skill_name)
    } else if result.success {
        format!("# Skill: {} — Pass ✓\n\n", result.skill_name)
    } else {
        format!("# Skill: {} — Fail ✗\n\n", result.skill_name)
    };

    let mut s = status;
    s.push_str(&format!(
        "**Model:** {} | **Duration:** {:.1}s\n\n",
        result.model_id,
        result.duration_ms as f64 / 1000.0,
    ));
    if result.advisory {
        s.push_str("*Advisory — this gate does not block merge.*\n\n");
    }
    s.push_str(&format!("### Reason\n{}\n", result.reason));
    s
}

fn format_skill_findings(result: &crate::skills::types::SkillResultMessage) -> String {
    let findings: Vec<crate::ai::Finding> =
        serde_json::from_str(&result.findings_json).unwrap_or_default();

    if findings.is_empty() {
        return String::new();
    }

    let mut text = String::from("### Findings\n\n");
    text.push_str("| Severity | File | Description |\n");
    text.push_str("|----------|------|-------------|\n");
    for f in &findings {
        let location = match (&f.file, f.line) {
            (Some(file), Some(line)) => format!("{file}:{line}"),
            (Some(file), None) => file.clone(),
            _ => String::new(),
        };
        text.push_str(&format!(
            "| {} | {} | {} |\n",
            f.severity, location, f.description
        ));
    }
    text
}
