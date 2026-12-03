//! Merge request events → evaluation of the MR head.

use tokio::sync::mpsc;
use tracing::{debug, info};

use super::MergeRequestPayload;
use crate::forge::change_request::{domain_of, gitlab_mr_should_evaluate, split_namespace};
use crate::forge::{ChangeRequest, EvalPolicy, ForgeTarget, RepoRef};
use crate::git::GitTask;

/// The change request to evaluate for a merge request hook, or `None` when
/// the action does not start an evaluation (or the MR is not open).
pub(super) fn change_request_for(event: &MergeRequestPayload) -> Option<ChangeRequest> {
    let attrs = &event.object_attributes;
    if attrs.state != "opened"
        || !gitlab_mr_should_evaluate(attrs.action.as_deref(), attrs.oldrev.as_deref())
    {
        return None;
    }
    let domain = domain_of(&event.project.web_url)?;
    let (owner, repo) = split_namespace(&event.project.path_with_namespace);
    let base = RepoRef { owner, repo };
    // The project ids, not the payload's optional `source`, decide
    // whether this is a fork: a fork whose source is missing must not
    // pass as a same-project MR.
    let head = if attrs.source_project_id == event.project.id {
        base.clone()
    } else {
        let source = attrs.source.as_ref()?;
        let (owner, repo) = split_namespace(&source.path_with_namespace);
        let head = RepoRef { owner, repo };
        // Distinct projects never share a path; never report a fork as
        // same-project even if they did.
        if head == base {
            return None;
        }
        head
    };
    Some(ChangeRequest {
        forge: ForgeTarget::GitLab {
            domain,
            project_id: event.project.id,
        },
        number: attrs.iid,
        base,
        base_ref: attrs.target_branch.clone(),
        base_sha: None,
        head,
        head_ref: attrs.source_branch.clone(),
        head_sha: attrs.last_commit.id.clone(),
    })
}

/// Queue the evaluation of the MR head, if this event calls for one.
///
/// Merge requests on unconfigured hosts are not built, nor, with
/// `require_approval`, those from forks: their code is untrusted and
/// GitLab users have no EkaCI approval flow yet.
pub(super) async fn maybe_queue_evaluation(
    event: &MergeRequestPayload,
    policy: &EvalPolicy,
    git_sender: &mpsc::Sender<GitTask>,
) -> anyhow::Result<()> {
    let Some(cr) = change_request_for(event) else {
        return Ok(());
    };
    if let Some(reason) = policy.rejection(&cr) {
        info!(
            "Not evaluating MR !{} in project {} on {}: {reason}",
            cr.number,
            event.project.id,
            cr.forge.domain()
        );
        return Ok(());
    }
    debug!(
        "Queueing evaluation of MR !{} at {}",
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

    fn payload(action: &str, oldrev: Option<&str>, source: &str) -> MergeRequestPayload {
        let source_project_id = if source == "group/sub/pkgs" { 15 } else { 16 };
        serde_json::from_value(json!({
            "object_kind": "merge_request",
            "user": { "id": 1, "username": "alice" },
            "project": {
                "id": 15,
                "path_with_namespace": "group/sub/pkgs",
                "web_url": "https://gitlab.example.com/group/sub/pkgs"
            },
            "object_attributes": {
                "iid": 4,
                "title": "Fix",
                "state": "opened",
                "action": action,
                "oldrev": oldrev,
                "source_branch": "fix",
                "target_branch": "main",
                "source_project_id": source_project_id,
                "target_project_id": 15,
                "source": { "path_with_namespace": source },
                "last_commit": { "id": "c0ffee" }
            }
        }))
        .unwrap()
    }

    #[test]
    fn open_maps_to_change_request() {
        let cr = change_request_for(&payload("open", None, "group/sub/pkgs")).unwrap();
        assert_eq!(
            cr.forge,
            ForgeTarget::GitLab {
                domain: "gitlab.example.com".into(),
                project_id: 15
            }
        );
        assert_eq!(cr.number, 4);
        assert_eq!(
            (cr.base.owner.as_str(), cr.base.repo.as_str()),
            ("group", "sub/pkgs")
        );
        assert_eq!(cr.base_ref, "main");
        assert_eq!(cr.base_sha, None);
        assert_eq!(cr.head_ref, "fix");
        assert_eq!(cr.head_sha, "c0ffee");
        assert!(!cr.is_fork());
    }

    #[test]
    fn fork_source_becomes_head_repo() {
        let cr = change_request_for(&payload("reopen", None, "alice/pkgs")).unwrap();
        assert!(cr.is_fork());
        assert_eq!(cr.head.owner, "alice");
    }

    #[test]
    fn only_pushes_and_opens_evaluate() {
        assert!(change_request_for(&payload("update", Some("abc"), "group/sub/pkgs")).is_some());
        assert!(change_request_for(&payload("update", None, "group/sub/pkgs")).is_none());
        assert!(change_request_for(&payload("approved", None, "group/sub/pkgs")).is_none());
    }

    #[test]
    fn fork_without_source_details_is_not_evaluated() {
        let mut fork = payload("open", None, "alice/pkgs");
        fork.object_attributes.source = None;
        assert!(change_request_for(&fork).is_none());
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
        let fork = payload("open", None, "alice/pkgs");
        let domain = "gitlab.example.com";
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
        let mr = payload("open", None, "group/sub/pkgs");
        maybe_queue_evaluation(&mr, &policy(false, "other.example.com"), &tx)
            .await
            .unwrap();
        drop(tx);
        assert!(rx.recv().await.is_none());
    }
}
