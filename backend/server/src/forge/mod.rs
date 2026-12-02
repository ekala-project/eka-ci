//! Forge-neutral pieces shared by the GitHub, GitLab and Gitea integrations.
//!
//! The evaluation pipeline (git checkout → repo reader → eval → jobset →
//! scheduler → recorder) is forge-agnostic once a commit is checked out.
//! What differs per forge is how a change request arrives (webhook payload)
//! and how results are reported back (GitHub check runs vs. GitLab/Gitea
//! commit statuses). This module holds the shared vocabulary:
//!
//! - [`ForgeTarget`]: which forge (and instance) a commit belongs to. It is carried on
//!   [`crate::github::CICheckInfo`] through the whole pipeline.
//! - [`change_request`]: a normalized MR/PR plus the per-forge rules for which webhook actions start
//!   an evaluation.
//! - [`status`]: forge-neutral commit statuses and their GitLab/Gitea payloads.
//! - [`router`]: [`ForgeSenders`], which routes gate and jobset events to the service of the
//!   commit's forge.
//! - [`jobset`]: jobset creation, build dispatch and final status reporting for forges that use
//!   commit statuses.
//! - [`comment_command`]: the `@eka-ci …` comment parser used by every forge.

pub mod change_request;
pub mod comment_command;
pub mod jobset;
pub mod router;
pub mod status;

use serde::{Deserialize, Serialize};

pub use change_request::{ChangeRequest, ConfiguredDomains, EvalPolicy, RepoRef};
pub use router::{ForgeSenders, ForgeTask};
pub use status::{CommitStatus, StatusState};

/// The forge (and, for self-hosted forges, the instance) a commit lives on.
///
/// Defaults to GitHub so tasks journaled before this field existed keep
/// their meaning.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ForgeTarget {
    #[default]
    GitHub,
    GitLab {
        domain: String,
        project_id: i64,
    },
    Gitea {
        domain: String,
    },
}

impl ForgeTarget {
    pub fn is_github(&self) -> bool {
        matches!(self, ForgeTarget::GitHub)
    }

    /// Host the repository is cloned from.
    pub fn domain(&self) -> &str {
        match self {
            ForgeTarget::GitHub => "github.com",
            ForgeTarget::GitLab { domain, .. } | ForgeTarget::Gitea { domain } => domain,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_github() {
        assert_eq!(ForgeTarget::default(), ForgeTarget::GitHub);
        assert_eq!(ForgeTarget::GitHub.domain(), "github.com");
    }

    #[test]
    fn serde_round_trip() {
        let target = ForgeTarget::GitLab {
            domain: "gitlab.example.com".into(),
            project_id: 42,
        };
        let json = serde_json::to_string(&target).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"gitlab","domain":"gitlab.example.com","project_id":42}"#
        );
        assert_eq!(serde_json::from_str::<ForgeTarget>(&json).unwrap(), target);
        let gitea: ForgeTarget =
            serde_json::from_str(r#"{"kind":"gitea","domain":"git.example.org"}"#).unwrap();
        assert_eq!(gitea.domain(), "git.example.org");
    }
}
