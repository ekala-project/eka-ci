//! Merge request events → evaluation of the MR head.

use tokio::sync::mpsc;
use tracing::{debug, info};

use super::MergeRequestPayload;
use crate::forge::change_request::{domain_of, gitlab_mr_should_evaluate, split_namespace};
use crate::forge::{ChangeRequest, ForgeTarget, RepoRef};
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
    let head = match &attrs.source {
        Some(source) => {
            let (owner, repo) = split_namespace(&source.path_with_namespace);
            RepoRef { owner, repo }
        },
        None => base.clone(),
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
/// With `require_approval`, merge requests from forks are not built: their
/// code is untrusted and GitLab users have no EkaCI approval flow yet.
pub(super) async fn maybe_queue_evaluation(
    event: &MergeRequestPayload,
    require_approval: bool,
    git_sender: &mpsc::Sender<GitTask>,
) -> anyhow::Result<()> {
    let Some(cr) = change_request_for(event) else {
        return Ok(());
    };
    if require_approval && cr.is_fork() {
        info!(
            "Not evaluating MR !{} in project {}: fork merge requests are not built while \
             require_approval is enabled",
            cr.number, event.project.id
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
                "source_project_id": 16,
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

    #[tokio::test]
    async fn fork_is_skipped_when_approval_required() {
        let (tx, mut rx) = mpsc::channel(2);
        let fork = payload("open", None, "alice/pkgs");
        maybe_queue_evaluation(&fork, true, &tx).await.unwrap();
        maybe_queue_evaluation(&fork, false, &tx).await.unwrap();
        drop(tx);
        assert!(matches!(rx.recv().await, Some(GitTask::ForgeCheckout(_))));
        assert!(rx.recv().await.is_none());
    }
}
