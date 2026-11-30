use anyhow::{Result, bail};

/// Context for permission checking (re-exported from cache_permissions)
pub use crate::cache_permissions::PermissionContext;
use crate::cache_permissions::{matches_glob_pattern, repo_matches_any};
use crate::config::GitHubAppConfig;

/// Check if a repository/branch is allowed to use a specific GitHub App
pub fn check_github_app_permission(
    github_app: &GitHubAppConfig,
    context: &PermissionContext,
) -> Result<()> {
    let permissions = &github_app.permissions;

    // If allow_all is true, grant access
    if permissions.allow_all {
        return Ok(());
    }

    // Check repository allowlist
    if !permissions.allowed_repos.is_empty() {
        let repo_full_name = context.repo_full_name();
        if !repo_matches_any(&repo_full_name, &permissions.allowed_repos) {
            bail!(
                "Repository {} is not allowed to use GitHub App {}",
                repo_full_name,
                github_app.id
            );
        }
    }

    // Check branch patterns if specified
    if !permissions.allowed_branches.is_empty() {
        if let Some(branch) = &context.branch {
            let branch_allowed = permissions
                .allowed_branches
                .iter()
                .any(|pattern| matches_glob_pattern(branch, pattern));

            if !branch_allowed {
                bail!(
                    "Branch {} is not allowed to use GitHub App {}",
                    branch,
                    github_app.id
                );
            }
        } else {
            // No branch context provided but branch restrictions exist
            bail!(
                "Branch information required for GitHub App {} but not provided",
                github_app.id
            );
        }
    }

    Ok(())
}

/// Whether a GitHub App may act on a repository at all, ignoring branch
/// restrictions.
///
/// Used to route outbound API calls (check runs, comments, merges) for a
/// repository to an app. Branch restrictions are enforced where events are
/// ingested (webhooks, reconciler), and channel promotion passes the target
/// branch through [`check_github_app_permission`].
pub fn github_app_allows_repo(github_app: &GitHubAppConfig, owner: &str, repo: &str) -> bool {
    let permissions = &github_app.permissions;
    permissions.allow_all
        || permissions.allowed_repos.is_empty()
        || repo_matches_any(&format!("{owner}/{repo}"), &permissions.allowed_repos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CredentialSource, GitHubAppConfig, GitHubAppPermissions};

    fn make_test_github_app(permissions: GitHubAppPermissions) -> GitHubAppConfig {
        GitHubAppConfig {
            id: "test-app".to_string(),
            credentials: CredentialSource::None,
            permissions,
        }
    }

    #[test]
    fn test_allow_all() {
        let app = make_test_github_app(GitHubAppPermissions {
            allow_all: true,
            allowed_repos: vec![],
            allowed_branches: vec![],
        });

        let context = PermissionContext {
            repo_owner: "someuser".to_string(),
            repo_name: "somerepo".to_string(),
            branch: Some("anybranch".to_string()),
        };

        assert!(check_github_app_permission(&app, &context).is_ok());
    }

    #[test]
    fn test_repo_allowlist_allowed() {
        let app = make_test_github_app(GitHubAppPermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/myrepo".to_string()],
            allowed_branches: vec![],
        });

        let context = PermissionContext {
            repo_owner: "myorg".to_string(),
            repo_name: "myrepo".to_string(),
            branch: None,
        };

        assert!(check_github_app_permission(&app, &context).is_ok());
    }

    #[test]
    fn test_repo_allowlist_denied() {
        let app = make_test_github_app(GitHubAppPermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/myrepo".to_string()],
            allowed_branches: vec![],
        });

        let context = PermissionContext {
            repo_owner: "otherorg".to_string(),
            repo_name: "otherrepo".to_string(),
            branch: None,
        };

        assert!(check_github_app_permission(&app, &context).is_err());
    }

    #[test]
    fn test_branch_pattern_exact_match() {
        let app = make_test_github_app(GitHubAppPermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/myrepo".to_string()],
            allowed_branches: vec!["main".to_string()],
        });

        let context = PermissionContext {
            repo_owner: "myorg".to_string(),
            repo_name: "myrepo".to_string(),
            branch: Some("main".to_string()),
        };

        assert!(check_github_app_permission(&app, &context).is_ok());
    }

    #[test]
    fn test_branch_pattern_wildcard() {
        let app = make_test_github_app(GitHubAppPermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/myrepo".to_string()],
            allowed_branches: vec!["release/*".to_string()],
        });

        let context = PermissionContext {
            repo_owner: "myorg".to_string(),
            repo_name: "myrepo".to_string(),
            branch: Some("release/v1.0".to_string()),
        };

        assert!(check_github_app_permission(&app, &context).is_ok());
    }

    #[test]
    fn test_branch_pattern_mismatch() {
        let app = make_test_github_app(GitHubAppPermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/myrepo".to_string()],
            allowed_branches: vec!["main".to_string()],
        });

        let context = PermissionContext {
            repo_owner: "myorg".to_string(),
            repo_name: "myrepo".to_string(),
            branch: Some("develop".to_string()),
        };

        assert!(check_github_app_permission(&app, &context).is_err());
    }

    #[test]
    fn test_allows_repo_ignores_branches() {
        let app = make_test_github_app(GitHubAppPermissions {
            allow_all: false,
            allowed_repos: vec!["org/repo1".to_string()],
            allowed_branches: vec!["main".to_string()],
        });
        assert!(github_app_allows_repo(&app, "org", "repo1"));
        assert!(!github_app_allows_repo(&app, "org", "repo2"));

        let branch_only = make_test_github_app(GitHubAppPermissions {
            allow_all: false,
            allowed_repos: vec![],
            allowed_branches: vec!["main".to_string()],
        });
        assert!(github_app_allows_repo(&branch_only, "org", "anything"));
    }

    #[test]
    fn test_allows_repo_glob() {
        let app = make_test_github_app(GitHubAppPermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/*".to_string()],
            allowed_branches: vec![],
        });
        assert!(github_app_allows_repo(&app, "myorg", "anything"));
        assert!(!github_app_allows_repo(&app, "myorg-other", "repo"));
        assert!(!github_app_allows_repo(&app, "other", "repo"));
    }
}
