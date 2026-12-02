//! Pull request events → evaluation of the PR head.

use tokio::sync::mpsc;
use tracing::{debug, info};

use super::{BranchRef, PullRequestPayload};
use crate::forge::change_request::{domain_of, gitea_pr_should_evaluate};
use crate::forge::{ChangeRequest, EvalPolicy, ForgeTarget, RepoRef};
use crate::git::GitTask;

/// The repository of a PR branch. Gitea leaves it out when the source
/// repository was deleted; such a PR is not evaluated, rather than being
/// mistaken for a same-repository PR.
fn repo_of(branch: &BranchRef) -> Option<RepoRef> {
    let repo = branch.repo.as_ref()?;
    Some(RepoRef {
        owner: repo.owner.login.clone(),
        repo: repo.name.clone(),
    })
}

/// The change request to evaluate for a pull request hook, or `None` when
/// the action does not start an evaluation (or the PR is not open).
pub(super) fn change_request_for(event: &PullRequestPayload) -> Option<ChangeRequest> {
    let pr = &event.pull_request;
    if pr.state != "open" || !gitea_pr_should_evaluate(&event.action) {
        return None;
    }
    let domain = domain_of(&event.repository.html_url)?;
    let base = RepoRef {
        owner: event.repository.owner.login.clone(),
        repo: event.repository.name.clone(),
    };
    let head = repo_of(&pr.head)?;
    Some(ChangeRequest {
        forge: ForgeTarget::Gitea { domain },
        number: event.number,
        base,
        base_ref: pr.base.ref_name.clone(),
        base_sha: Some(pr.base.sha.clone()),
        head,
        head_ref: pr.head.ref_name.clone(),
        head_sha: pr.head.sha.clone(),
    })
}

/// Queue the evaluation of the PR head, if this event calls for one.
///
/// Pull requests on unconfigured hosts are not built, nor, with
/// `require_approval`, those from forks: their code is untrusted and
/// Gitea users have no EkaCI approval flow yet.
pub(super) async fn maybe_queue_evaluation(
    event: &PullRequestPayload,
    policy: &EvalPolicy,
    git_sender: &mpsc::Sender<GitTask>,
) -> anyhow::Result<()> {
    let Some(cr) = change_request_for(event) else {
        return Ok(());
    };
    if let Some(reason) = policy.rejection(&cr) {
        info!(
            "Not evaluating PR #{} in {}/{} on {}: {reason}",
            cr.number,
            cr.base.owner,
            cr.base.repo,
            cr.forge.domain()
        );
        return Ok(());
    }
    debug!(
        "Queueing evaluation of PR #{} at {}",
        cr.number, cr.head_sha
    );
    git_sender
        .send(GitTask::ForgeCheckout(Box::new(cr)))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn payload(action: &str, head_owner: &str) -> PullRequestPayload {
        let user = |login: &str| json!({ "id": 1, "login": login });
        serde_json::from_value(json!({
            "action": action,
            "number": 12,
            "sender": user("alice"),
            "repository": {
                "owner": user("org"),
                "name": "pkgs",
                "html_url": "https://git.example.org/org/pkgs"
            },
            "pull_request": {
                "number": 12,
                "title": "Fix",
                "state": "open",
                "user": user("alice"),
                "base": {
                    "sha": "b".repeat(40),
                    "ref": "main",
                    "repo": { "owner": user("org"), "name": "pkgs" }
                },
                "head": {
                    "sha": "h".repeat(40),
                    "ref": "fix",
                    "repo": { "owner": user(head_owner), "name": "pkgs" }
                }
            }
        }))
        .unwrap()
    }

    #[test]
    fn opened_maps_to_change_request() {
        let cr = change_request_for(&payload("opened", "org")).unwrap();
        assert_eq!(
            cr.forge,
            ForgeTarget::Gitea {
                domain: "git.example.org".into()
            }
        );
        assert_eq!(cr.number, 12);
        assert_eq!(cr.base_ref, "main");
        assert_eq!(cr.base_sha, Some("b".repeat(40)));
        assert_eq!(cr.head_ref, "fix");
        assert_eq!(cr.head_sha, "h".repeat(40));
        assert!(!cr.is_fork());
    }

    #[test]
    fn synchronized_from_fork() {
        let cr = change_request_for(&payload("synchronized", "alice")).unwrap();
        assert!(cr.is_fork());
        assert_eq!(cr.head.owner, "alice");
    }

    #[test]
    fn other_actions_do_not_evaluate() {
        for action in ["closed", "edited", "label_updated"] {
            assert!(
                change_request_for(&payload(action, "org")).is_none(),
                "{action}"
            );
        }
    }

    #[test]
    fn deleted_head_repo_is_not_evaluated() {
        let mut pr = payload("synchronized", "alice");
        pr.pull_request.head.repo = None;
        assert!(change_request_for(&pr).is_none());
    }

    fn policy(require_approval: bool, domain: &str) -> EvalPolicy {
        EvalPolicy {
            require_approval,
            domains: std::sync::Arc::new([domain.to_string()].into()),
        }
    }

    #[tokio::test]
    async fn fork_is_skipped_when_approval_required() {
        let (tx, mut rx) = mpsc::channel(2);
        let fork = payload("opened", "alice");
        let domain = "git.example.org";
        maybe_queue_evaluation(&fork, &policy(true, domain), &tx)
            .await
            .unwrap();
        maybe_queue_evaluation(&fork, &policy(false, domain), &tx)
            .await
            .unwrap();
        drop(tx);
        assert!(matches!(rx.recv().await, Some(GitTask::ForgeCheckout(_))));
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn unconfigured_host_is_skipped() {
        let (tx, mut rx) = mpsc::channel(1);
        let pr = payload("opened", "org");
        maybe_queue_evaluation(&pr, &policy(false, "other.example.org"), &tx)
            .await
            .unwrap();
        drop(tx);
        assert!(rx.recv().await.is_none());
    }
}
