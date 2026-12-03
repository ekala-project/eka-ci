//! Route evaluation-pipeline events to the service of a commit's forge.
//!
//! The repo reader and eval service report the same milestones for every
//! forge (configure gate, eval gate, jobset). GitHub turns them into check
//! runs through `GitHubTask`; GitLab and Gitea receive a forge-neutral
//! [`ForgeTask`] and post commit statuses.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::{CommitStatus, ForgeTarget};
use crate::gitea::GiteaTask;
use crate::github::{CICheckInfo, GitHubTask};
use crate::gitlab::GitLabTask;
use crate::nix::{NixEvalDrv, NixEvalError};

/// Work for a forge service that reports through commit statuses. Always
/// paired with the `CICheckInfo` of the commit it concerns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ForgeTask {
    /// Post (or replace) a commit status.
    PostStatus { sha: String, status: CommitStatus },
    /// A change-request head's configuration declares `job_count` jobs:
    /// record it for the merge gate and post the configure status.
    Configured { job_count: usize },
    /// Record an evaluated jobset; for a change-request head, also queue
    /// its builds and post the pending build status.
    CreateJobSet(JobsetRequest),
}

/// An evaluated job, ready to be recorded as a jobset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobsetRequest {
    pub name: String,
    pub jobs: Vec<NixEvalDrv>,
    pub config_json: Option<String>,
    /// The rebuild strategy's selection (heads only); `None` builds all.
    #[serde(default)]
    pub selected_jobs: Option<HashSet<String>>,
}

/// Senders of every configured forge service.
#[derive(Debug, Clone, Default)]
pub struct ForgeSenders {
    pub github: Option<mpsc::Sender<GitHubTask>>,
    pub gitlab: Option<mpsc::Sender<GitLabTask>>,
    pub gitea: Option<mpsc::Sender<GiteaTask>>,
}

impl ForgeSenders {
    pub fn github_only(github: Option<mpsc::Sender<GitHubTask>>) -> Self {
        Self {
            github,
            ..Self::default()
        }
    }

    /// Whether the service for `forge` is running.
    pub fn supports(&self, forge: &ForgeTarget) -> bool {
        match forge {
            ForgeTarget::GitHub => self.github.is_some(),
            ForgeTarget::GitLab { .. } => self.gitlab.is_some(),
            ForgeTarget::Gitea { .. } => self.gitea.is_some(),
        }
    }

    /// The GitHub sender, if `ci` is a GitHub commit and GitHub is set up.
    /// Check runs, flake checks and skills are GitHub-only for now.
    pub fn github_for(&self, ci: &CICheckInfo) -> Option<&mpsc::Sender<GitHubTask>> {
        self.github.as_ref().filter(|_| ci.forge.is_github())
    }

    fn github(&self) -> Result<&mpsc::Sender<GitHubTask>> {
        self.github
            .as_ref()
            .context("GitHub app was not instantiated")
    }

    /// Send a [`ForgeTask`] to the GitLab or Gitea service of `ci`.
    pub async fn send_forge(&self, ci: &Arc<CICheckInfo>, task: ForgeTask) -> Result<()> {
        let ci_info = Arc::clone(ci);
        match &ci.forge {
            ForgeTarget::GitHub => bail!("GitHub reports through check runs, not forge tasks"),
            ForgeTarget::GitLab { .. } => {
                let sender = self.gitlab.as_ref().context("GitLab is not configured")?;
                sender.send(GitLabTask::Forge { ci_info, task }).await?;
            },
            ForgeTarget::Gitea { .. } => {
                let sender = self.gitea.as_ref().context("Gitea is not configured")?;
                sender.send(GiteaTask::Forge { ci_info, task }).await?;
            },
        }
        Ok(())
    }

    /// Post `status` on the head commit of a change request. Base-branch
    /// evaluations are bookkeeping only and get no statuses.
    pub async fn post_head_status(
        &self,
        ci: &Arc<CICheckInfo>,
        status: CommitStatus,
    ) -> Result<()> {
        if ci.base_commit.is_none() {
            return Ok(());
        }
        let sha = ci.commit.clone();
        self.send_forge(ci, ForgeTask::PostStatus { sha, status })
            .await
    }

    pub async fn configure_gate_open(&self, ci: &Arc<CICheckInfo>) -> Result<()> {
        if !ci.forge.is_github() {
            return self
                .post_head_status(ci, CommitStatus::configure_pending())
                .await;
        }
        let task = GitHubTask::CreateCIConfigureGate {
            ci_check_info: Arc::clone(ci),
        };
        self.github()?.send(task).await?;
        Ok(())
    }

    pub async fn configure_gate_complete(
        &self,
        ci: &Arc<CICheckInfo>,
        summary: String,
        job_count: usize,
    ) -> Result<()> {
        if !ci.forge.is_github() {
            if ci.base_commit.is_none() {
                return Ok(());
            }
            return self
                .send_forge(ci, ForgeTask::Configured { job_count })
                .await;
        }
        let task = GitHubTask::CompleteCIConfigureGate {
            ci_check_info: Arc::clone(ci),
            summary,
        };
        self.github()?.send(task).await?;
        Ok(())
    }

    pub async fn eval_gate_open(&self, ci: &Arc<CICheckInfo>, name: &str) -> Result<()> {
        if !ci.forge.is_github() {
            return self
                .post_head_status(ci, CommitStatus::eval_pending(name))
                .await;
        }
        let task = GitHubTask::CreateCIEvalJob {
            ci_check_info: Arc::clone(ci),
            job_title: name.to_string(),
        };
        self.github()?.send(task).await?;
        Ok(())
    }

    pub async fn eval_gate_complete(
        &self,
        ci: &Arc<CICheckInfo>,
        name: &str,
        summary: Option<String>,
    ) -> Result<()> {
        if !ci.forge.is_github() {
            return self
                .post_head_status(ci, CommitStatus::eval_success(name))
                .await;
        }
        let task = GitHubTask::CompleteCIEvalJob {
            ci_check_info: Arc::clone(ci),
            job_name: name.to_string(),
            conclusion: octocrab::params::checks::CheckRunConclusion::Success.into(),
            summary,
        };
        self.github()?.send(task).await?;
        Ok(())
    }

    pub async fn eval_gate_fail(
        &self,
        ci: &Arc<CICheckInfo>,
        name: &str,
        errors: Vec<NixEvalError>,
    ) -> Result<()> {
        if !ci.forge.is_github() {
            let status = CommitStatus::eval_failure(name, errors.len());
            return self.post_head_status(ci, status).await;
        }
        let task = GitHubTask::FailCIEvalJob {
            ci_check_info: Arc::clone(ci),
            job_name: name.to_string(),
            errors,
        };
        self.github()?.send(task).await?;
        Ok(())
    }

    pub async fn create_jobset(&self, ci: &Arc<CICheckInfo>, request: JobsetRequest) -> Result<()> {
        if !ci.forge.is_github() {
            return self.send_forge(ci, ForgeTask::CreateJobSet(request)).await;
        }
        let task = GitHubTask::CreateJobSet {
            ci_check_info: Arc::clone(ci),
            name: request.name,
            jobs: request.jobs,
            config_json: request.config_json,
            selected_jobs: request.selected_jobs,
        };
        self.github()?.send(task).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::StatusState;

    fn ci(forge: ForgeTarget, base: Option<&str>) -> Arc<CICheckInfo> {
        Arc::new(CICheckInfo {
            commit: "head".into(),
            base_commit: base.map(str::to_string),
            owner: "org".into(),
            repo_name: "pkgs".into(),
            branch: None,
            forge,
        })
    }

    fn gitlab() -> ForgeTarget {
        ForgeTarget::GitLab {
            domain: "gitlab.example.com".into(),
            project_id: 3,
        }
    }

    #[tokio::test]
    async fn gitlab_eval_gate_becomes_status() {
        let (tx, mut rx) = mpsc::channel(4);
        let senders = ForgeSenders {
            gitlab: Some(tx),
            ..ForgeSenders::default()
        };
        let head = ci(gitlab(), Some("base"));
        senders.eval_gate_open(&head, "nixpkgs").await.unwrap();
        let Some(GitLabTask::Forge { ci_info, task }) = rx.recv().await else {
            panic!("expected a forge task");
        };
        assert_eq!(ci_info.forge, gitlab());
        let ForgeTask::PostStatus { sha, status } = task else {
            panic!("expected PostStatus");
        };
        assert_eq!(sha, "head");
        assert_eq!(status.context, "ekaci/eval/nixpkgs");
        assert_eq!(status.state, StatusState::Pending);
    }

    #[tokio::test]
    async fn base_commits_get_no_status() {
        let (tx, mut rx) = mpsc::channel(4);
        let senders = ForgeSenders {
            gitlab: Some(tx),
            ..ForgeSenders::default()
        };
        let base = ci(gitlab(), None);
        senders.configure_gate_open(&base).await.unwrap();
        drop(senders);
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn gitea_jobset_goes_to_gitea() {
        let (tx, mut rx) = mpsc::channel(4);
        let senders = ForgeSenders {
            gitea: Some(tx),
            ..ForgeSenders::default()
        };
        let forge = ForgeTarget::Gitea {
            domain: "git.example.org".into(),
        };
        assert!(senders.supports(&forge));
        assert!(!senders.supports(&ForgeTarget::GitHub));
        let request = JobsetRequest {
            name: "nixpkgs".into(),
            jobs: Vec::new(),
            config_json: None,
            selected_jobs: None,
        };
        let head = ci(forge, Some("base"));
        senders.create_jobset(&head, request).await.unwrap();
        let Some(GiteaTask::Forge { task, .. }) = rx.recv().await else {
            panic!("expected a forge task");
        };
        assert!(matches!(task, ForgeTask::CreateJobSet(r) if r.name == "nixpkgs"));
    }

    #[tokio::test]
    async fn missing_forge_service_is_an_error() {
        let senders = ForgeSenders::default();
        let head = ci(gitlab(), Some("base"));
        assert!(senders.eval_gate_open(&head, "x").await.is_err());
        assert!(senders.github_for(&head).is_none());
    }
}
