use super::*;
use crate::config::{CredentialSource, GitHubAppPermissions};

fn permissions(repos: &[&str], branches: &[&str]) -> GitHubAppPermissions {
    GitHubAppPermissions {
        allow_all: repos.is_empty() && branches.is_empty(),
        allowed_repos: repos.iter().map(|r| r.to_string()).collect(),
        allowed_branches: branches.iter().map(|b| b.to_string()).collect(),
    }
}

/// An unauthenticated client; building one needs a TLS crypto provider.
fn client() -> Octocrab {
    // `Err` only means a provider is already installed.
    rustls::crypto::CryptoProvider::install_default(rustls::crypto::ring::default_provider()).ok();
    Octocrab::builder().build().expect("octocrab client")
}

fn app(id: &str, app_id: u64, permissions: GitHubAppPermissions) -> RegisteredApp {
    RegisteredApp {
        id: id.to_string(),
        app_id,
        config: Some(GitHubAppConfig {
            id: id.to_string(),
            credentials: CredentialSource::None,
            permissions,
        }),
        octocrab: client(),
        rate_limit: Arc::new(RateLimitState::new()),
    }
}

fn context(owner: &str, repo: &str, branch: Option<&str>) -> PermissionContext {
    PermissionContext {
        repo_owner: owner.to_string(),
        repo_name: repo.to_string(),
        branch: branch.map(str::to_string),
    }
}

#[tokio::test]
async fn routes_by_owner_installation() {
    let apps = GitHubApps::new(vec![
        app("a", 1, permissions(&[], &[])),
        app("b", 2, permissions(&[], &[])),
    ]);
    assert!(apps.record_installation(Some(1), 100, "org-a"));
    assert!(apps.record_installation(Some(2), 200, "org-b"));

    assert_eq!(apps.select("org-a", "repo", None), Some((0, 100)));
    assert_eq!(apps.select("org-b", "repo", None), Some((1, 200)));
    assert_eq!(apps.select("ORG-B", "repo", None), Some((1, 200)));
    assert_eq!(apps.select("org-c", "repo", None), None);
    assert!(apps.for_repo("org-c", "repo", None).is_err());
}

#[tokio::test]
async fn routes_by_repo_permissions_on_shared_owner() {
    let apps = GitHubApps::new(vec![
        app("a", 1, permissions(&["org/one"], &[])),
        app("b", 2, permissions(&["org/two"], &[])),
    ]);
    apps.record_installation(Some(1), 100, "org");
    apps.record_installation(Some(2), 200, "org");

    assert_eq!(apps.select("org", "one", None), Some((0, 100)));
    assert_eq!(apps.select("org", "two", None), Some((1, 200)));
    assert_eq!(apps.select("org", "three", None), None);
}

#[tokio::test]
async fn routes_by_glob_repo_permissions() {
    let apps = GitHubApps::new(vec![
        app("a", 1, permissions(&["org/*"], &[])),
        app("b", 2, permissions(&[], &[])),
    ]);
    apps.record_installation(Some(1), 100, "org");
    apps.record_installation(Some(2), 200, "org");
    apps.record_installation(Some(1), 101, "org-other");
    apps.record_installation(Some(2), 201, "org-other");

    assert_eq!(apps.select("org", "anything", None), Some((0, 100)));
    // `org/*` does not match `org-other/...`, so app b serves it even though
    // app a is installed there too.
    assert_eq!(apps.select("org-other", "repo", None), Some((1, 201)));
}

#[tokio::test]
async fn first_permitted_app_in_config_order_wins() {
    let apps = GitHubApps::new(vec![
        app("a", 1, permissions(&[], &["release/*"])),
        app("b", 2, permissions(&[], &[])),
    ]);
    apps.record_installation(Some(2), 200, "org");
    apps.record_installation(Some(1), 100, "org");

    // Both admit the repo when the branch is unknown: config order decides.
    assert_eq!(apps.select("org", "repo", None), Some((0, 100)));
    // A branch outside app a's allowed_branches falls through to app b.
    assert_eq!(apps.select("org", "repo", Some("main")), Some((1, 200)));
    assert_eq!(
        apps.select("org", "repo", Some("release/1")),
        Some((0, 100))
    );
}

#[tokio::test]
async fn installation_routing_and_lifecycle() {
    let apps = GitHubApps::new(vec![
        app("a", 1, permissions(&[], &[])),
        app("b", 2, permissions(&[], &[])),
    ]);
    // Unknown numeric app id, or no app id with several apps: not recorded.
    assert!(!apps.record_installation(Some(3), 300, "org"));
    assert!(!apps.record_installation(None, 300, "org"));
    assert!(apps.app_index_for_installation(300).is_err());

    apps.record_installation(Some(2), 200, "org");
    assert_eq!(apps.app_index_for_installation(200).unwrap(), 1);

    apps.forget_installation(200);
    assert!(apps.app_index_for_installation(200).is_err());
    assert_eq!(apps.select("org", "repo", None), None);
}

#[tokio::test]
async fn single_app_owns_unknown_installations() {
    let apps = GitHubApps::new(vec![RegisteredApp {
        id: ENV_APP_ID.to_string(),
        app_id: 1,
        config: None,
        octocrab: client(),
        rate_limit: Arc::new(RateLimitState::new()),
    }]);
    assert!(apps.record_installation(None, 100, "org"));
    assert_eq!(apps.app_index_for_installation(999).unwrap(), 0);
    assert_eq!(apps.select("org", "anything", Some("any")), Some((0, 100)));
}

#[tokio::test]
async fn event_permission_uses_owning_app() {
    let apps = GitHubApps::new(vec![
        app("a", 1, permissions(&["org/one"], &["main"])),
        app("b", 2, permissions(&[], &[])),
    ]);
    apps.record_installation(Some(1), 100, "org");
    apps.record_installation(Some(2), 200, "other");
    let configs: HashMap<String, GitHubAppConfig> = apps
        .inner
        .apps
        .iter()
        .filter_map(|app| app.config.clone())
        .map(|config| (config.id.clone(), config))
        .collect();

    let one_main = context("org", "one", Some("main"));
    let one_dev = context("org", "one", Some("dev"));
    assert!(event_permitted(Some(&apps), &configs, Some(100), &one_main));
    // App a owns installation 100 and rejects `dev`, even though app b
    // would allow it.
    assert!(!event_permitted(Some(&apps), &configs, Some(100), &one_dev));
    assert!(event_permitted(Some(&apps), &configs, Some(200), &one_dev));
    // Unknown installation or no registry: any configured app suffices.
    assert!(event_permitted(Some(&apps), &configs, Some(999), &one_dev));
    assert!(event_permitted(None, &configs, None, &one_dev));
    assert!(!event_permitted(None, &HashMap::new(), None, &one_dev));
}

#[tokio::test]
async fn rate_limit_backoff_pauses_only_the_rejected_app() {
    use crate::github::rate_limit::RateLimitHeaders;
    let a = app("a", 1, permissions(&[], &[]));
    let b = app("b", 2, permissions(&[], &[]));
    let (state_a, state_b) = (a.rate_limit.clone(), b.rate_limit.clone());
    let apps = GitHubApps::new(vec![a, b]);
    let now = Instant::now();
    let headers = RateLimitHeaders::default();
    state_b.observe(http::StatusCode::FORBIDDEN, &headers, now, 0);

    let wait = apps.ensure_rate_limit_backoff(now);
    assert!(!wait.is_zero());
    assert_eq!(state_b.reserve("core", now), wait);
    assert_eq!(state_a.reserve("core", now), Duration::ZERO);
}

#[tokio::test]
async fn rate_limit_backoff_pauses_every_app_when_none_was_rejected() {
    let apps = GitHubApps::new(vec![
        app("a", 1, permissions(&[], &[])),
        app("b", 2, permissions(&[], &[])),
    ]);
    let now = Instant::now();
    let wait = apps.ensure_rate_limit_backoff(now);
    assert!(!wait.is_zero());
    for app in &apps.inner.apps {
        assert_eq!(app.rate_limit.reserve("core", now), wait);
    }
}
