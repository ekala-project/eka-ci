use anyhow::{Result, bail};

use crate::config::CacheConfig;

/// Context for permission checking
pub struct PermissionContext {
    pub repo_owner: String,
    pub repo_name: String,
    pub branch: Option<String>,
}

impl PermissionContext {
    pub fn repo_full_name(&self) -> String {
        format!("{}/{}", self.repo_owner, self.repo_name)
    }
}

/// Check if a repository/branch is allowed to use a specific cache
pub fn check_cache_permission(cache: &CacheConfig, context: &PermissionContext) -> Result<()> {
    let permissions = &cache.permissions;

    // If allow_all is true, grant access
    if permissions.allow_all {
        return Ok(());
    }

    // Check repository allowlist
    if !permissions.allowed_repos.is_empty() {
        let repo_full_name = context.repo_full_name();
        if !repo_matches_any(&repo_full_name, &permissions.allowed_repos) {
            bail!(
                "Repository {} is not allowed to use cache {}",
                repo_full_name,
                cache.id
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
                bail!("Branch {} is not allowed to use cache {}", branch, cache.id);
            }
        } else {
            // No branch context provided but branch restrictions exist
            bail!(
                "Branch information required for cache {} but not provided",
                cache.id
            );
        }
    }

    Ok(())
}

/// Check a cache against several contexts, e.g. every jobset that
/// references a built drv. Access is granted if any context is allowed;
/// otherwise the last denial is returned.
pub fn check_cache_permission_any(
    cache: &CacheConfig,
    contexts: &[PermissionContext],
) -> Result<()> {
    let mut last_err = None;
    for context in contexts {
        match check_cache_permission(cache, context) {
            Ok(()) => return Ok(()),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("No jobset context for cache {}", cache.id)))
}

/// Whether `owner/repo` matches any of the `allowed_repos` patterns.
pub(crate) fn repo_matches_any(repo_full_name: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|pattern| matches_glob_pattern(repo_full_name, pattern))
}

/// Simple glob pattern matching for branch and repository names
/// Supports '*' as wildcard (e.g., "main", "release/*", "myorg/*", "*").
/// The '/' next to the wildcard is part of the match, so "release/*" does
/// not match "releasefoo" and "myorg/*" does not match "myorg-other/repo".
pub(crate) fn matches_glob_pattern(value: &str, pattern: &str) -> bool {
    // If pattern is just "*", match everything
    if pattern == "*" {
        return true;
    }

    // If pattern ends with "/*", match the prefix including the '/'
    if let Some(prefix) = pattern.strip_suffix('*').filter(|p| p.ends_with('/')) {
        return value.starts_with(prefix) && value.len() > prefix.len();
    }

    // If pattern starts with "*/", match the suffix including the '/'
    if let Some(suffix) = pattern.strip_prefix('*').filter(|s| s.starts_with('/')) {
        return value.ends_with(suffix) && value.len() > suffix.len();
    }

    // Otherwise, exact match
    value == pattern
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CacheConfig, CachePermissions, CacheType, CredentialSource};

    fn make_test_cache(permissions: CachePermissions) -> CacheConfig {
        CacheConfig {
            id: "test-cache".to_string(),
            cache_type: CacheType::NixCopy,
            destination: "s3://test".to_string(),
            credentials: CredentialSource::None,
            permissions,
        }
    }

    #[test]
    fn test_allow_all() {
        let cache = make_test_cache(CachePermissions {
            allow_all: true,
            allowed_repos: vec![],
            allowed_branches: vec![],
        });

        let context = PermissionContext {
            repo_owner: "someuser".to_string(),
            repo_name: "somerepo".to_string(),
            branch: Some("anybranch".to_string()),
        };

        assert!(check_cache_permission(&cache, &context).is_ok());
    }

    #[test]
    fn test_repo_allowlist_allowed() {
        let cache = make_test_cache(CachePermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/myrepo".to_string()],
            allowed_branches: vec![],
        });

        let context = PermissionContext {
            repo_owner: "myorg".to_string(),
            repo_name: "myrepo".to_string(),
            branch: None,
        };

        assert!(check_cache_permission(&cache, &context).is_ok());
    }

    #[test]
    fn test_repo_allowlist_denied() {
        let cache = make_test_cache(CachePermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/myrepo".to_string()],
            allowed_branches: vec![],
        });

        let context = PermissionContext {
            repo_owner: "otherorg".to_string(),
            repo_name: "otherrepo".to_string(),
            branch: None,
        };

        assert!(check_cache_permission(&cache, &context).is_err());
    }

    #[test]
    fn test_branch_pattern_exact_match() {
        let cache = make_test_cache(CachePermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/myrepo".to_string()],
            allowed_branches: vec!["main".to_string()],
        });

        let context = PermissionContext {
            repo_owner: "myorg".to_string(),
            repo_name: "myrepo".to_string(),
            branch: Some("main".to_string()),
        };

        assert!(check_cache_permission(&cache, &context).is_ok());
    }

    #[test]
    fn test_branch_pattern_wildcard() {
        let cache = make_test_cache(CachePermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/myrepo".to_string()],
            allowed_branches: vec!["release/*".to_string()],
        });

        let context = PermissionContext {
            repo_owner: "myorg".to_string(),
            repo_name: "myrepo".to_string(),
            branch: Some("release/v1.0".to_string()),
        };

        assert!(check_cache_permission(&cache, &context).is_ok());
    }

    #[test]
    fn test_branch_pattern_mismatch() {
        let cache = make_test_cache(CachePermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/myrepo".to_string()],
            allowed_branches: vec!["main".to_string()],
        });

        let context = PermissionContext {
            repo_owner: "myorg".to_string(),
            repo_name: "myrepo".to_string(),
            branch: Some("develop".to_string()),
        };

        assert!(check_cache_permission(&cache, &context).is_err());
    }

    #[test]
    fn test_glob_patterns() {
        assert!(matches_glob_pattern("main", "main"));
        assert!(matches_glob_pattern("anything", "*"));
        assert!(matches_glob_pattern("release/v1.0", "release/*"));
        assert!(matches_glob_pattern("feature/foo", "feature/*"));
        assert!(!matches_glob_pattern("main", "release/*"));
        assert!(!matches_glob_pattern("feature/foo", "main"));
        assert!(!matches_glob_pattern("releasefoo", "release/*"));
        assert!(!matches_glob_pattern("release/", "release/*"));
        assert!(matches_glob_pattern("myorg/app", "*/app"));
        assert!(!matches_glob_pattern("myorg/myapp", "*/app"));
    }

    #[test]
    fn test_repo_glob_pattern() {
        let cache = make_test_cache(CachePermissions {
            allow_all: false,
            allowed_repos: vec!["myorg/*".to_string()],
            allowed_branches: vec![],
        });
        let ctx = |owner: &str| PermissionContext {
            repo_owner: owner.to_string(),
            repo_name: "repo".to_string(),
            branch: None,
        };

        assert!(check_cache_permission(&cache, &ctx("myorg")).is_ok());
        assert!(check_cache_permission(&cache, &ctx("myorg-other")).is_err());
    }

    #[test]
    fn test_any_context_allows_push() {
        let cache = make_test_cache(CachePermissions {
            allow_all: false,
            allowed_repos: vec![],
            allowed_branches: vec!["main".to_string()],
        });
        let ctx = |branch: Option<&str>| PermissionContext {
            repo_owner: "myorg".to_string(),
            repo_name: "repo".to_string(),
            branch: branch.map(str::to_string),
        };

        // A PR head (no branch) alone is denied; the same drv on main is allowed.
        assert!(check_cache_permission_any(&cache, &[ctx(None)]).is_err());
        assert!(check_cache_permission_any(&cache, &[ctx(None), ctx(Some("main"))]).is_ok());
        assert!(check_cache_permission_any(&cache, &[]).is_err());
    }
}
