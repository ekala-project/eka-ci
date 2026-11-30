//! Forge-neutral commit statuses.
//!
//! GitLab and Gitea report CI results through a commit status API: one
//! status per `(commit, context)`, where posting the same context again
//! replaces the previous state. EkaCI posts three kinds of status on a
//! change request's head commit:
//!
//! | context               | meaning                                        |
//! |-----------------------|------------------------------------------------|
//! | `ekaci/configure`     | `.ekaci/config.json` was read                  |
//! | `ekaci/eval/{job}`    | the job evaluated without errors               |
//! | `ekaci/build/{job}`   | every new or changed package of the job built  |
//!
//! The builders here produce the payload once; each forge only maps the
//! state onto its own vocabulary ([`CommitStatus::gitlab_request`],
//! [`CommitStatus::gitea_request`]).

use serde::{Deserialize, Serialize};

use crate::gitea::client as gitea;
use crate::gitlab::client as gitlab;

/// Longest description sent to a forge. GitLab rejects descriptions over
/// 255 characters; GitHub-compatible APIs truncate at 140.
const MAX_DESCRIPTION_CHARS: usize = 140;

/// State of a commit status, independent of any forge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatusState {
    Pending,
    Running,
    Success,
    Failure,
    Error,
    Cancelled,
}

impl StatusState {
    /// Stable lowercase name, used when recording what was reported.
    pub fn as_str(self) -> &'static str {
        match self {
            StatusState::Pending => "pending",
            StatusState::Running => "running",
            StatusState::Success => "success",
            StatusState::Failure => "failure",
            StatusState::Error => "error",
            StatusState::Cancelled => "cancelled",
        }
    }
}

/// A commit status to post on one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitStatus {
    pub context: String,
    pub state: StatusState,
    pub description: String,
    #[serde(default)]
    pub target_url: Option<String>,
}

impl CommitStatus {
    fn new(context: String, state: StatusState, description: impl Into<String>) -> Self {
        Self {
            context,
            state,
            description: truncate(description.into()),
            target_url: None,
        }
    }

    pub fn configure_pending() -> Self {
        Self::new(
            configure_context(),
            StatusState::Pending,
            "Reading .ekaci/config.json",
        )
    }

    pub fn configure_complete(job_count: usize) -> Self {
        let description = match job_count {
            0 => "No jobs configured".to_string(),
            1 => "Found 1 job".to_string(),
            n => format!("Found {n} jobs"),
        };
        Self::new(configure_context(), StatusState::Success, description)
    }

    pub fn eval_pending(job: &str) -> Self {
        Self::new(eval_context(job), StatusState::Pending, "Evaluating")
    }

    pub fn eval_success(job: &str) -> Self {
        Self::new(
            eval_context(job),
            StatusState::Success,
            "Evaluation succeeded",
        )
    }

    pub fn eval_failure(job: &str, error_count: usize) -> Self {
        let description = format!("Evaluation failed with {error_count} error(s)");
        Self::new(eval_context(job), StatusState::Failure, description)
    }

    /// Builds were queued for `to_build` new or changed packages.
    pub fn build_pending(job: &str, to_build: usize) -> Self {
        let description = format!("Building {to_build} new or changed package(s)");
        Self::new(build_context(job), StatusState::Pending, description)
    }

    /// Every build of the job concluded; `has_failures` decides the result.
    pub fn build_concluded(job: &str, has_failures: bool) -> Self {
        if has_failures {
            Self::new(
                build_context(job),
                StatusState::Failure,
                "One or more new or changed packages failed to build",
            )
        } else {
            Self::new(
                build_context(job),
                StatusState::Success,
                "All new or changed packages built",
            )
        }
    }

    /// Whether this reports that every build of a job succeeded, i.e. the
    /// change request may now be merged as far as builds are concerned.
    pub fn is_build_success(&self) -> bool {
        self.state == StatusState::Success && self.context.starts_with(BUILD_CONTEXT_PREFIX)
    }

    /// Payload for `POST /api/v4/projects/:id/statuses/:sha`.
    pub fn gitlab_request(&self) -> gitlab::CreateCommitStatusRequest {
        let state = match self.state {
            StatusState::Pending => gitlab::CommitStatusState::Pending,
            StatusState::Running => gitlab::CommitStatusState::Running,
            StatusState::Success => gitlab::CommitStatusState::Success,
            StatusState::Failure | StatusState::Error => gitlab::CommitStatusState::Failed,
            StatusState::Cancelled => gitlab::CommitStatusState::Canceled,
        };
        gitlab::CreateCommitStatusRequest {
            state,
            target_url: self.target_url.clone(),
            description: Some(self.description.clone()),
            name: Some(self.context.clone()),
            context: Some(self.context.clone()),
        }
    }

    /// Payload for `POST /api/v1/repos/:owner/:repo/statuses/:sha`.
    pub fn gitea_request(&self) -> gitea::CreateCommitStatusRequest {
        let state = match self.state {
            StatusState::Pending | StatusState::Running => gitea::CommitStatusState::Pending,
            StatusState::Success => gitea::CommitStatusState::Success,
            StatusState::Failure => gitea::CommitStatusState::Failure,
            StatusState::Error | StatusState::Cancelled => gitea::CommitStatusState::Error,
        };
        gitea::CreateCommitStatusRequest {
            state,
            target_url: self.target_url.clone(),
            description: Some(self.description.clone()),
            context: self.context.clone(),
        }
    }
}

fn configure_context() -> String {
    "ekaci/configure".to_string()
}

fn eval_context(job: &str) -> String {
    format!("ekaci/eval/{job}")
}

const BUILD_CONTEXT_PREFIX: &str = "ekaci/build/";

fn build_context(job: &str) -> String {
    format!("{BUILD_CONTEXT_PREFIX}{job}")
}

fn truncate(description: String) -> String {
    if description.chars().count() <= MAX_DESCRIPTION_CHARS {
        return description;
    }
    let mut cut: String = description
        .chars()
        .take(MAX_DESCRIPTION_CHARS - 1)
        .collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn gitlab_payload_for_build_failure() {
        let payload =
            serde_json::to_value(CommitStatus::build_concluded("nixpkgs", true).gitlab_request())
                .unwrap();
        assert_eq!(
            payload,
            json!({
                "state": "failed",
                "description": "One or more new or changed packages failed to build",
                "name": "ekaci/build/nixpkgs",
                "context": "ekaci/build/nixpkgs",
            })
        );
    }

    #[test]
    fn gitea_payload_for_build_success() {
        let payload =
            serde_json::to_value(CommitStatus::build_concluded("nixpkgs", false).gitea_request())
                .unwrap();
        assert_eq!(
            payload,
            json!({
                "state": "success",
                "description": "All new or changed packages built",
                "context": "ekaci/build/nixpkgs",
            })
        );
    }

    #[test]
    fn state_mapping_per_forge() {
        let cases = [
            (StatusState::Pending, "pending", "pending"),
            (StatusState::Running, "running", "pending"),
            (StatusState::Success, "success", "success"),
            (StatusState::Failure, "failed", "failure"),
            (StatusState::Error, "failed", "error"),
            (StatusState::Cancelled, "canceled", "error"),
        ];
        for (state, gitlab_state, gitea_state) in cases {
            let status = CommitStatus::new("ctx".into(), state, "d");
            let gl = serde_json::to_value(status.gitlab_request()).unwrap();
            let gt = serde_json::to_value(status.gitea_request()).unwrap();
            assert_eq!(gl["state"], gitlab_state, "{state:?} on GitLab");
            assert_eq!(gt["state"], gitea_state, "{state:?} on Gitea");
        }
    }

    #[test]
    fn gate_contexts() {
        assert_eq!(CommitStatus::configure_pending().context, "ekaci/configure");
        assert_eq!(
            CommitStatus::configure_complete(2).description,
            "Found 2 jobs"
        );
        assert_eq!(CommitStatus::eval_pending("a").context, "ekaci/eval/a");
        let failed = CommitStatus::eval_failure("a", 3);
        assert_eq!(failed.state, StatusState::Failure);
        assert_eq!(failed.description, "Evaluation failed with 3 error(s)");
        let pending = CommitStatus::build_pending("a", 7);
        assert_eq!(pending.context, "ekaci/build/a");
        assert_eq!(pending.state, StatusState::Pending);
    }

    #[test]
    fn only_a_successful_build_status_is_build_success() {
        assert!(CommitStatus::build_concluded("a", false).is_build_success());
        assert!(!CommitStatus::build_concluded("a", true).is_build_success());
        assert!(!CommitStatus::build_pending("a", 1).is_build_success());
        assert!(!CommitStatus::eval_success("a").is_build_success());
    }

    #[test]
    fn long_descriptions_are_truncated() {
        let status = CommitStatus::new("c".into(), StatusState::Error, "x".repeat(500));
        assert_eq!(status.description.chars().count(), MAX_DESCRIPTION_CHARS);
        assert!(status.description.ends_with('…'));
    }
}
