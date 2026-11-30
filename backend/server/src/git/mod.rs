// Re-export git crate types and functions
use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result};
pub use git::{GitProtocol, GitRepo, GitWorkspace, workspace_root};
use octocrab::models::pulls::PullRequest;
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

mod forge_checkout;

use crate::ci::{BaseCheckout, RepoTask};
use crate::forge::ChangeRequest;
use crate::github::CICheckInfo;
use crate::services::{AsyncService, TaskJournal};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum GitTask {
    Checkout(GitWorkspace),
    GitHubCheckout(Box<PullRequest>),
    /// Checkout a specific commit for a release-channel tracking-branch
    /// push. Unlike plain `Checkout` (which sends `RepoTask::Read`),
    /// this variant sends `RepoTask::ReadGitHub` so that jobsets are
    /// created in the database and GitHub check runs are posted. This
    /// is required for the recorder to emit `JobsetComplete` and for
    /// channel promotion to work.
    ChannelCheckout {
        workspace: GitWorkspace,
        owner: String,
        repo_name: String,
        sha: String,
        /// Tracking branch that was pushed. `None` for tasks journaled
        /// before this field existed.
        #[serde(default)]
        branch: Option<String>,
    },
    /// Checkout a GitLab merge request or Gitea pull request (base and
    /// head) for evaluation.
    ForgeCheckout(Box<ChangeRequest>),
}

pub struct GitService {
    git_sender: mpsc::Sender<GitTask>,
    git_receiver: Option<mpsc::Receiver<GitTask>>,
    repo_sender: mpsc::Sender<RepoTask>,
    journal: TaskJournal<GitTask>,
}

impl GitService {
    pub fn new(repo_sender: mpsc::Sender<RepoTask>, pool: sqlx::SqlitePool) -> Result<Self> {
        let (git_sender, git_receiver) = mpsc::channel(1000);

        Ok(Self {
            git_sender,
            git_receiver: Some(git_receiver),
            repo_sender,
            journal: TaskJournal::new(pool, "git"),
        })
    }
}

impl AsyncService<GitTask> for GitService {
    /// Producer channel for sending build requests for eventual scheduling
    fn get_sender(&self) -> mpsc::Sender<GitTask> {
        self.git_sender.clone()
    }

    #[allow(dead_code)] // Called via AsyncService trait dispatch
    fn take_receiver(&mut self) -> Option<mpsc::Receiver<GitTask>> {
        self.git_receiver.take()
    }

    fn task_journal(&self) -> Option<&TaskJournal<GitTask>> {
        Some(&self.journal)
    }

    async fn handle_task(&self, task: GitTask) -> anyhow::Result<()> {
        match task {
            GitTask::Checkout(repo) => {
                repo.create_worktree().await?;
                let repo_task = RepoTask::Read(repo.worktree_path());
                self.repo_sender.send(repo_task).await?;
            },
            GitTask::ChannelCheckout {
                workspace,
                owner,
                repo_name,
                sha,
                branch,
            } => {
                workspace.create_worktree().await?;
                let ci_info = CICheckInfo {
                    commit: sha,
                    base_commit: None,
                    owner,
                    repo_name,
                    branch,
                    forge: Default::default(),
                };
                let repo_task = RepoTask::ReadGitHub {
                    repo_path: workspace.worktree_path(),
                    ci_info,
                    base: None,
                };
                self.repo_sender.send(repo_task).await?;
            },
            GitTask::ForgeCheckout(cr) => {
                forge_checkout::checkout_change_request(&cr, &self.repo_sender).await?;
            },
            GitTask::GitHubCheckout(pr) => {
                let repo_full_name = pr
                    .base
                    .repo
                    .as_ref()
                    .and_then(|r| r.full_name.as_deref())
                    .unwrap_or("<unknown>");
                info!(
                    event = "pr_eval_starting",
                    repo = repo_full_name,
                    pr_number = pr.number,
                    head_sha = %pr.head.sha,
                    "Starting evaluation for {}#{}",
                    repo_full_name,
                    pr.number
                );
                let pr_base_repo = GitRepo::from_gh_repo(
                    pr.base
                        .repo
                        .as_ref()
                        .context("PR base has no repository information")?
                        .clone(),
                )?;
                let head_repo = GitRepo::from_gh_repo(
                    pr.head
                        .repo
                        .as_ref()
                        .context("PR head has no repository information")?
                        .clone(),
                )?;

                let base_repo = GitWorkspace::from_git_repo(pr_base_repo.clone(), &pr.base.sha);
                base_repo.ensure_master_clone().await?;
                base_repo
                    .fetch_remote_repo(&pr_base_repo, &pr.base.ref_field)
                    .await?;
                base_repo.create_worktree().await?;

                // do the same thing but for the head commit
                let repo = GitWorkspace::from_git_repo(pr_base_repo, &pr.head.sha);
                repo.ensure_master_clone().await?;
                repo.fetch_remote_repo(&head_repo, &pr.head.ref_field)
                    .await?;
                repo.create_worktree().await?;
                let base_ci_info = CICheckInfo::from_gh_pr_base(&pr)?;
                let head_ci_info = CICheckInfo::from_gh_pr_head(&pr)?;
                // The base is sent first; the head also carries the base
                // checkout so it can evaluate the base itself if the base
                // jobset is missing when the head is evaluated.
                let base_checkout = BaseCheckout {
                    repo_path: base_repo.worktree_path(),
                    ci_info: base_ci_info.clone(),
                };
                let base_task = RepoTask::ReadGitHub {
                    repo_path: base_repo.worktree_path(),
                    ci_info: base_ci_info,
                    base: None,
                };
                let head_task = RepoTask::ReadGitHub {
                    repo_path: repo.worktree_path(),
                    ci_info: head_ci_info,
                    base: Some(Box::new(base_checkout)),
                };
                self.repo_sender.send(base_task).await?;
                self.repo_sender.send(head_task).await?;
            },
        }

        Ok(())
    }

    async fn handle_failure(&mut self, error: anyhow::Error) {
        warn!("Failure while handling git action: {:?}", error);
    }

    async fn handle_closure(&mut self) {
        warn!("Closing git management service");
    }
}

/// Repo-relative paths changed between two commits (`git diff --name-only`),
/// run in `repo_dir` (a clone or worktree that has both commits).
pub async fn diff_changed_files(
    repo_dir: &Path,
    base_sha: &str,
    head_sha: &str,
) -> Result<HashSet<String>> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        Command::new("git")
            .current_dir(repo_dir)
            .args(["diff", "--name-only", base_sha, head_sha])
            .output(),
    )
    .await
    .context("git diff --name-only timed out")?
    .context("failed to execute git diff --name-only")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git diff --name-only failed: {}", stderr.trim());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let files: HashSet<String> = stdout.lines().map(|l| l.trim().to_string()).collect();
    debug!("git diff: {} files changed", files.len());
    Ok(files)
}
