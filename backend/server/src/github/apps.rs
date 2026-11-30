//! Registry of the configured GitHub Apps and the installations each owns.
//!
//! Every `[[github_apps]]` entry is registered with its own credentials.
//! Installations are discovered per app at startup (and kept current by
//! `installation` webhooks), so each installation id maps to exactly one
//! app. API calls are then routed to the right app:
//!
//! - by installation id, when an event or a repository row names one;
//! - by repository, picking the first app (in config-file order) that is
//!   installed on the repository's owner and whose permissions
//!   (`allowed_repos` / `allowed_branches`) admit the repository.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use futures::stream::TryStreamExt;
use octocrab::Octocrab;
use octocrab::models::{Installation, InstallationId};
use tracing::{debug, info, warn};

use super::rate_limit::RateLimitState;
use super::{AppClient, AppRegistrationError, register_app_from_config};
use crate::config::GitHubAppConfig;
use crate::github_permissions::{
    PermissionContext, check_github_app_permission, github_app_allows_repo,
};

/// Name of the app registered from the deprecated environment fallback.
const ENV_APP_ID: &str = "env";

/// One registered GitHub App.
struct RegisteredApp {
    /// `[[github_apps]].id`, or [`ENV_APP_ID`].
    id: String,
    /// Numeric GitHub App ID, as sent in installation payloads.
    app_id: u64,
    /// `None` for the environment fallback, which has no restrictions.
    config: Option<GitHubAppConfig>,
    /// App-authenticated (JWT) client.
    octocrab: Octocrab,
    /// Rate-limit state shared by this app's clients.
    rate_limit: Arc<RateLimitState>,
}

impl RegisteredApp {
    fn new(id: String, config: Option<GitHubAppConfig>, client: AppClient) -> Self {
        Self {
            id,
            app_id: client.app_id,
            config,
            octocrab: client.octocrab,
            rate_limit: client.rate_limit,
        }
    }

    /// Whether this app may act on `owner/repo` (and `branch`, if given).
    fn permits(&self, owner: &str, repo: &str, branch: Option<&str>) -> bool {
        let Some(cfg) = &self.config else {
            return true;
        };
        match branch {
            Some(branch) => {
                let context = PermissionContext {
                    repo_owner: owner.to_string(),
                    repo_name: repo.to_string(),
                    branch: Some(branch.to_string()),
                };
                check_github_app_permission(cfg, &context).is_ok()
            },
            None => github_app_allows_repo(cfg, owner, repo),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallationEntry {
    app_index: usize,
    installation_id: u64,
    owner: String,
}

struct Inner {
    apps: Vec<RegisteredApp>,
    installations: RwLock<Vec<InstallationEntry>>,
}

/// Cheaply cloneable handle to all registered GitHub Apps.
#[derive(Clone)]
pub struct GitHubApps {
    inner: Arc<Inner>,
}

impl GitHubApps {
    fn new(apps: Vec<RegisteredApp>) -> Self {
        Self {
            inner: Arc::new(Inner {
                apps,
                installations: RwLock::new(Vec::new()),
            }),
        }
    }

    /// Register every configured app, in order. With no `[[github_apps]]`,
    /// fall back to the (deprecated) `$GITHUB_APP_*` environment variables.
    ///
    /// An app whose credentials cannot be loaded is skipped with a warning
    /// (so dev setups without credentials still start); other errors, such
    /// as an invalid private key, are fatal. Returns `None` when no app
    /// could be registered.
    pub async fn register(
        configs: Vec<GitHubAppConfig>,
    ) -> Result<Option<Self>, AppRegistrationError> {
        let mut apps = Vec::new();
        if configs.is_empty() {
            if let Some(client) = register_or_skip(None).await? {
                apps.push(RegisteredApp::new(ENV_APP_ID.to_string(), None, client));
            }
        }
        for cfg in configs {
            if let Some(client) = register_or_skip(Some(&cfg)).await? {
                apps.push(RegisteredApp::new(cfg.id.clone(), Some(cfg), client));
            }
        }
        Ok((!apps.is_empty()).then(|| Self::new(apps)))
    }

    /// List the installations of every app and remember which app owns
    /// each. Returns all installations found (for persisting to the DB).
    pub async fn discover_installations(&self) -> Vec<Installation> {
        let mut found = Vec::new();
        for (index, app) in self.inner.apps.iter().enumerate() {
            match list_installations(&app.octocrab).await {
                Ok(installations) => {
                    info!(
                        "GitHub App {} has {} installation(s)",
                        app.id,
                        installations.len()
                    );
                    for installation in installations {
                        self.insert(index, installation.id.0, &installation.account.login);
                        found.push(installation);
                    }
                },
                Err(e) => warn!(
                    "Failed to list installations of GitHub App {}: {e:?}",
                    app.id
                ),
            }
        }
        found
    }

    /// Record a new installation (from an `installation` webhook).
    ///
    /// `app_id` is the numeric GitHub App ID from the payload; when it is
    /// absent the installation can only be attributed if exactly one app
    /// is registered. Returns whether the installation was recorded.
    pub fn record_installation(
        &self,
        app_id: Option<u64>,
        installation_id: u64,
        owner: &str,
    ) -> bool {
        let apps = &self.inner.apps;
        let index = match app_id {
            Some(app_id) => apps.iter().position(|app| app.app_id == app_id),
            None if apps.len() == 1 => Some(0),
            None => None,
        };
        let Some(index) = index else {
            warn!("Installation {installation_id} ({owner}) belongs to no registered GitHub App");
            return false;
        };
        self.insert(index, installation_id, owner);
        true
    }

    /// Forget an installation (the app was uninstalled).
    pub fn forget_installation(&self, installation_id: u64) {
        self.write()
            .retain(|e| e.installation_id != installation_id);
    }

    /// Installation-authenticated client for an installation id.
    pub fn for_installation(&self, installation_id: u64) -> Result<Octocrab> {
        let index = self.app_index_for_installation(installation_id)?;
        self.installation_client(index, installation_id)
    }

    /// Installation-authenticated client of the app serving `owner/repo`.
    ///
    /// With `branch`, the app's `allowed_branches` must also admit it.
    pub fn for_repo(&self, owner: &str, repo: &str, branch: Option<&str>) -> Result<Octocrab> {
        let (index, installation_id) = self
            .select(owner, repo, branch)
            .with_context(|| format!("no permitted GitHub App installation for {owner}/{repo}"))?;
        self.installation_client(index, installation_id)
    }

    /// Whether the app owning `installation_id` permits the context.
    /// `None` when the installation is not known.
    pub fn installation_permits(
        &self,
        installation_id: u64,
        context: &PermissionContext,
    ) -> Option<bool> {
        let index = self.app_index_for_installation(installation_id).ok()?;
        let app = &self.inner.apps[index];
        Some(app.permits(
            &context.repo_owner,
            &context.repo_name,
            context.branch.as_deref(),
        ))
    }

    /// Ensure a rate-limit backoff is in effect after a task failed with a
    /// rate-limit error the client layer could not classify (a 403 known
    /// only by its message). The error does not say which app's client
    /// received it, so the app whose client was most recently rejected
    /// (403/429) is paused; if none was, every app is. Returns the wait.
    pub(crate) fn ensure_rate_limit_backoff(&self, now: Instant) -> Duration {
        let apps = &self.inner.apps;
        let latest = apps
            .iter()
            .filter_map(|app| app.rate_limit.last_rejected().map(|at| (at, app)))
            .max_by_key(|(at, _)| *at);
        match latest {
            Some((_, app)) => app.rate_limit.ensure_backoff(now),
            None => apps
                .iter()
                .map(|app| app.rate_limit.ensure_backoff(now))
                .max()
                .unwrap_or_default(),
        }
    }

    /// Pick `(app index, installation id)` for a repository: the first app
    /// in config order that is installed on the owner and permits it.
    fn select(&self, owner: &str, repo: &str, branch: Option<&str>) -> Option<(usize, u64)> {
        let installations = self.read();
        self.inner
            .apps
            .iter()
            .enumerate()
            .filter(|(_, app)| app.permits(owner, repo, branch))
            .find_map(|(index, _)| {
                installations
                    .iter()
                    .find(|e| e.app_index == index && e.owner.eq_ignore_ascii_case(owner))
                    .map(|e| (index, e.installation_id))
            })
    }

    fn app_index_for_installation(&self, installation_id: u64) -> Result<usize> {
        if let Some(entry) = self
            .read()
            .iter()
            .find(|e| e.installation_id == installation_id)
        {
            return Ok(entry.app_index);
        }
        // A single app owns every installation we can see.
        if self.inner.apps.len() == 1 {
            return Ok(0);
        }
        Err(anyhow!(
            "installation {installation_id} belongs to no registered GitHub App"
        ))
    }

    fn installation_client(&self, index: usize, installation_id: u64) -> Result<Octocrab> {
        let app = &self.inner.apps[index];
        debug!("Using GitHub App {} installation {installation_id}", app.id);
        Ok(app.octocrab.installation(InstallationId(installation_id))?)
    }

    fn insert(&self, app_index: usize, installation_id: u64, owner: &str) {
        let mut installations = self.write();
        installations.retain(|e| e.installation_id != installation_id);
        installations.push(InstallationEntry {
            app_index,
            installation_id,
            owner: owner.to_string(),
        });
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<InstallationEntry>> {
        self.inner
            .installations
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<InstallationEntry>> {
        self.inner
            .installations
            .write()
            .unwrap_or_else(|e| e.into_inner())
    }
}

/// Whether an event for `context` may be handled.
///
/// When the event names an installation known to `apps`, the app owning
/// that installation decides. Otherwise (no GitHub integration, or an
/// unknown installation) any configured app admitting the context suffices.
pub fn event_permitted(
    apps: Option<&GitHubApps>,
    configs: &HashMap<String, GitHubAppConfig>,
    installation_id: Option<u64>,
    context: &PermissionContext,
) -> bool {
    let by_installation = apps
        .zip(installation_id)
        .and_then(|(apps, id)| apps.installation_permits(id, context));
    match by_installation {
        Some(permitted) => permitted,
        None => configs
            .values()
            .any(|config| check_github_app_permission(config, context).is_ok()),
    }
}

/// Decides whether an incoming event (webhook or reconciler) may be
/// handled, per [`event_permitted`].
#[derive(Clone)]
pub struct AppGate {
    pub apps: Option<GitHubApps>,
    pub configs: Arc<HashMap<String, GitHubAppConfig>>,
}

impl AppGate {
    pub fn permits(&self, installation_id: Option<u64>, context: &PermissionContext) -> bool {
        event_permitted(self.apps.as_ref(), &self.configs, installation_id, context)
    }
}

/// Register one app, turning a credentials-loading failure into a warning.
async fn register_or_skip(
    config: Option<&GitHubAppConfig>,
) -> Result<Option<AppClient>, AppRegistrationError> {
    match register_app_from_config(config).await {
        Ok(registered) => Ok(Some(registered)),
        // In dev environments there usually is no authentication, but the
        // server should still be runnable.
        Err(e @ AppRegistrationError::InvalidEnv(_)) => {
            let id = config.map_or(ENV_APP_ID, |c| c.id.as_str());
            warn!(
                "Skipping GitHub app {id} registration: {}",
                anyhow::Chain::new(&e)
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join(": ")
            );
            Ok(None)
        },
        Err(e) => Err(e),
    }
}

async fn list_installations(octocrab: &Octocrab) -> Result<Vec<Installation>> {
    let page = octocrab.apps().installations().send().await?;
    Ok(page.into_stream(octocrab).try_collect().await?)
}

#[cfg(test)]
mod tests;
