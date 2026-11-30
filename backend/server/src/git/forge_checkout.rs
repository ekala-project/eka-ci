//! Checkout of a GitLab merge request or Gitea pull request.
//!
//! Mirrors `GitTask::GitHubCheckout`: the target branch and the head are
//! checked out as worktrees of the target repository's clone, then both are
//! handed to the repo reader (base first; the head carries the base
//! checkout so it can evaluate the base itself when needed).

use anyhow::Result;
use tokio::sync::mpsc;
use tracing::info;

use super::{GitProtocol, GitRepo, GitWorkspace};
use crate::ci::{BaseCheckout, RepoTask};
use crate::forge::{ChangeRequest, RepoRef};

fn git_repo(domain: &str, repo: &RepoRef) -> GitRepo {
    GitRepo {
        protocol: GitProtocol::Https,
        domain: domain.to_string(),
        owner: repo.owner.clone(),
        repo: repo.repo.clone(),
    }
}

/// Check out base and head of `cr` and queue both for configuration reading.
pub(super) async fn checkout_change_request(
    cr: &ChangeRequest,
    repo_sender: &mpsc::Sender<RepoTask>,
) -> Result<()> {
    let domain = cr.forge.domain();
    info!(
        event = "change_request_eval_starting",
        domain,
        repo = %format!("{}/{}", cr.base.owner, cr.base.repo),
        number = cr.number,
        head_sha = %cr.head_sha,
        "Starting evaluation for {}/{}!{}",
        cr.base.owner,
        cr.base.repo,
        cr.number
    );
    let base_repo = git_repo(domain, &cr.base);
    let head_repo = git_repo(domain, &cr.head);
    let base_sha = match &cr.base_sha {
        Some(sha) => sha.clone(),
        None => ::git::ls_remote_branch(&base_repo, &cr.base_ref).await?,
    };

    let base = GitWorkspace::from_git_repo(base_repo.clone(), &base_sha);
    base.ensure_master_clone().await?;
    base.fetch_remote_repo(&base_repo, &cr.base_ref).await?;
    base.create_worktree().await?;

    let head = GitWorkspace::from_git_repo(base_repo, &cr.head_sha);
    head.fetch_remote_repo(&head_repo, &cr.head_ref).await?;
    head.create_worktree().await?;

    let base_ci_info = cr.base_ci_info(&base_sha);
    let base_checkout = BaseCheckout {
        repo_path: base.worktree_path(),
        ci_info: base_ci_info.clone(),
    };
    let base_task = RepoTask::ReadGitHub {
        repo_path: base.worktree_path(),
        ci_info: base_ci_info,
        base: None,
    };
    let head_task = RepoTask::ReadGitHub {
        repo_path: head.worktree_path(),
        ci_info: cr.head_ci_info(&base_sha),
        base: Some(Box::new(base_checkout)),
    };
    repo_sender.send(base_task).await?;
    repo_sender.send(head_task).await?;
    Ok(())
}
