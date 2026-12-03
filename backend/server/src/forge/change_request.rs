//! Normalized merge/pull requests and the rules for which webhook actions
//! start an evaluation.
//!
//! GitHub PRs still use the octocrab `PullRequest` type end-to-end; GitLab
//! merge requests and Gitea pull requests are converted to a
//! [`ChangeRequest`] by their webhook handlers and checked out through
//! `GitTask::ForgeCheckout`.

use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::ForgeTarget;
use crate::github::CICheckInfo;

/// A repository on the change request's forge instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRef {
    /// Top-level namespace. GitLab subgroup paths are split at the first
    /// `/` (see [`split_namespace`]); `owner/repo` is still the full path.
    pub owner: String,
    pub repo: String,
}

/// A merge/pull request head to evaluate against its target branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRequest {
    /// Forge of the target repository. Statuses are posted there.
    pub forge: ForgeTarget,
    /// MR iid (GitLab) or PR index (Gitea).
    pub number: i64,
    /// Target repository.
    pub base: RepoRef,
    pub base_ref: String,
    /// Tip of `base_ref`. GitLab merge request hooks do not carry it, so
    /// it is resolved with `git ls-remote` at checkout time.
    pub base_sha: Option<String>,
    /// Source repository (differs from `base` for forks).
    pub head: RepoRef,
    pub head_ref: String,
    pub head_sha: String,
}

impl ChangeRequest {
    pub fn is_fork(&self) -> bool {
        self.base != self.head
    }

    /// CI info for evaluating the target branch at `base_sha`.
    pub fn base_ci_info(&self, base_sha: &str) -> CICheckInfo {
        CICheckInfo {
            commit: base_sha.to_string(),
            base_commit: None,
            owner: self.base.owner.clone(),
            repo_name: self.base.repo.clone(),
            branch: Some(self.base_ref.clone()),
            forge: self.forge.clone(),
        }
    }

    /// CI info for evaluating the head, diffed against `base_sha`.
    ///
    /// Owner and repo are those of the target repository: statuses are
    /// posted there (the head commit is reachable through the forge's
    /// merge-request ref even when it comes from a fork).
    pub fn head_ci_info(&self, base_sha: &str) -> CICheckInfo {
        CICheckInfo {
            commit: self.head_sha.clone(),
            base_commit: Some(base_sha.to_string()),
            owner: self.base.owner.clone(),
            repo_name: self.base.repo.clone(),
            branch: None,
            forge: self.forge.clone(),
        }
    }
}

/// Domains of the configured GitLab and Gitea instances.
#[derive(Debug, Clone, Default)]
pub struct ConfiguredDomains {
    pub gitlab: Arc<HashSet<String>>,
    pub gitea: Arc<HashSet<String>>,
}

impl ConfiguredDomains {
    pub fn from_config(config: &crate::config::Config) -> Self {
        let gitlab = config.gitlab_instances.values().map(|i| i.domain.clone());
        let gitea = config.gitea_instances.values().map(|i| i.domain.clone());
        Self {
            gitlab: Arc::new(gitlab.collect()),
            gitea: Arc::new(gitea.collect()),
        }
    }
}

/// Which merge/pull requests of a forge's webhooks are evaluated.
#[derive(Debug, Clone, Default)]
pub struct EvalPolicy {
    /// Skip change requests from forks (no approval flow on GitLab/Gitea).
    pub require_approval: bool,
    /// Configured instances of the forge. Hooks naming another host are
    /// not evaluated: the webhook secret is shared by every forge, and
    /// statuses could not be posted there anyway.
    pub domains: Arc<HashSet<String>>,
}

impl EvalPolicy {
    /// Why `cr` is not evaluated, or `None` if it is.
    pub fn rejection(&self, cr: &ChangeRequest) -> Option<&'static str> {
        if !self.domains.contains(cr.forge.domain()) {
            Some("its host is not a configured instance")
        } else if self.require_approval && cr.is_fork() {
            Some("change requests from forks are not built while require_approval is enabled")
        } else {
            None
        }
    }
}

/// Whether a GitLab "Merge Request Hook" starts an evaluation.
///
/// `open` and `reopen` always do. `update` fires for any MR edit (title,
/// labels, assignees…); it only carries `oldrev` when new commits were
/// pushed, so only those updates re-evaluate.
pub fn gitlab_mr_should_evaluate(action: Option<&str>, oldrev: Option<&str>) -> bool {
    match action {
        Some("open") | Some("reopen") => true,
        Some("update") => oldrev.is_some_and(|rev| !rev.is_empty()),
        _ => false,
    }
}

/// Whether a Gitea `pull_request` hook starts an evaluation.
///
/// Gitea names the new-commits action `synchronized`; `synchronize` is
/// accepted too for GitHub-compatible senders (e.g. Forgejo forks).
pub fn gitea_pr_should_evaluate(action: &str) -> bool {
    matches!(
        action,
        "opened" | "reopened" | "synchronized" | "synchronize"
    )
}

/// Split a GitLab `path_with_namespace` into `(owner, repo)` at the first
/// `/`, so `group/sub/project` becomes `("group", "sub/project")`.
pub fn split_namespace(path: &str) -> (String, String) {
    match path.split_once('/') {
        Some((owner, repo)) => (owner.to_string(), repo.to_string()),
        None => ("unknown".to_string(), path.to_string()),
    }
}

/// Host of a forge web URL (`https://host/…` → `host`), keeping any port.
pub fn domain_of(web_url: &str) -> Option<String> {
    let rest = web_url
        .strip_prefix("https://")
        .or_else(|| web_url.strip_prefix("http://"))?;
    let host = rest.split('/').next()?;
    (!host.is_empty()).then(|| host.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(owner: &str, name: &str) -> RepoRef {
        RepoRef {
            owner: owner.into(),
            repo: name.into(),
        }
    }

    fn sample() -> ChangeRequest {
        ChangeRequest {
            forge: ForgeTarget::Gitea {
                domain: "git.example.org".into(),
            },
            number: 7,
            base: repo("org", "pkgs"),
            base_ref: "main".into(),
            base_sha: Some("b".repeat(40)),
            head: repo("alice", "pkgs"),
            head_ref: "fix".into(),
            head_sha: "h".repeat(40),
        }
    }

    #[test]
    fn gitlab_actions() {
        assert!(gitlab_mr_should_evaluate(Some("open"), None));
        assert!(gitlab_mr_should_evaluate(Some("reopen"), None));
        assert!(gitlab_mr_should_evaluate(Some("update"), Some("abc")));
        assert!(!gitlab_mr_should_evaluate(Some("update"), None));
        assert!(!gitlab_mr_should_evaluate(Some("update"), Some("")));
        assert!(!gitlab_mr_should_evaluate(Some("approved"), None));
        assert!(!gitlab_mr_should_evaluate(Some("merge"), None));
        assert!(!gitlab_mr_should_evaluate(Some("close"), None));
        assert!(!gitlab_mr_should_evaluate(None, None));
    }

    #[test]
    fn gitea_actions() {
        for action in ["opened", "reopened", "synchronized", "synchronize"] {
            assert!(gitea_pr_should_evaluate(action), "{action}");
        }
        for action in ["closed", "edited", "labeled", "assigned", "reviewed"] {
            assert!(!gitea_pr_should_evaluate(action), "{action}");
        }
    }

    #[test]
    fn ci_infos_target_the_base_repo() {
        let cr = sample();
        assert!(cr.is_fork());
        let base = cr.base_ci_info("b1");
        assert_eq!(base.commit, "b1");
        assert_eq!(base.base_commit, None);
        assert_eq!(base.branch.as_deref(), Some("main"));
        assert_eq!(base.owner, "org");
        let head = cr.head_ci_info("b1");
        assert_eq!(head.commit, cr.head_sha);
        assert_eq!(head.base_commit.as_deref(), Some("b1"));
        assert_eq!(head.branch, None);
        assert_eq!(
            (head.owner.as_str(), head.repo_name.as_str()),
            ("org", "pkgs")
        );
        assert_eq!(head.forge, cr.forge);
    }

    #[test]
    fn namespace_and_domain_parsing() {
        assert_eq!(
            split_namespace("group/sub/project"),
            ("group".into(), "sub/project".into())
        );
        assert_eq!(split_namespace("solo"), ("unknown".into(), "solo".into()));
        assert_eq!(
            domain_of("https://gitlab.example.com:8443/g/p").as_deref(),
            Some("gitlab.example.com:8443")
        );
        assert_eq!(domain_of("ftp://x"), None);
    }
}
