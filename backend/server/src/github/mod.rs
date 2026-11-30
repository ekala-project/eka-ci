use std::sync::Arc;

use anyhow::Context;
use octocrab::Octocrab;
use thiserror::Error;
use tracing::{info, warn};

use crate::config::GitHubAppConfig;

pub mod apps;
mod http_client;
pub(crate) mod output_limit;
pub(crate) mod rate_limit;
mod reconciler;
pub mod service;
mod webhook;

pub use apps::{AppGate, GitHubApps};
use rate_limit::RateLimitState;
pub use reconciler::{ApprovalPolicy, Channels, EvalReconciler, mark_head_evaluated};
pub use service::{CICheckInfo, GitHubService, GitHubTask, JobDifference};
pub use webhook::handle_webhook_payload;

/// TCP connect timeout for GitHub API requests.
const GITHUB_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Read/write timeout for GitHub API requests.
const GITHUB_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Error, Debug)]
pub enum AppRegistrationError {
    #[error(transparent)]
    InvalidEnv(#[from] anyhow::Error),
    #[error("invalid value for $GITHUB_APP_ID")]
    InvalidAppId(#[from] std::num::ParseIntError),
    #[error("invalid value for $GITHUB_APP_PRIVATE_KEY")]
    InvalidPrivateKey(#[from] jsonwebtoken::errors::Error),
    #[error("")]
    Octocrab(#[source] Box<octocrab::Error>),
    #[error("failed to build GitHub client")]
    Client(#[source] anyhow::Error),
}

impl From<octocrab::Error> for AppRegistrationError {
    fn from(e: octocrab::Error) -> Self {
        Self::Octocrab(Box::new(e))
    }
}

/// Load the numeric GitHub App ID and PEM private key for an app.
///
/// If config is provided, loads credentials from the configured source.
/// Otherwise, falls back to environment variables for backward compatibility.
async fn load_app_credentials(
    config: Option<&GitHubAppConfig>,
) -> Result<(u64, String), AppRegistrationError> {
    let Some(cfg) = config else {
        return load_env_credentials().await;
    };
    info!("Registering GitHub App from configuration: {}", cfg.id);
    let credentials = cfg
        .credentials
        .load()
        .await
        .context("Failed to load GitHub App credentials")?;
    let app_id_str = credentials
        .get("GITHUB_APP_ID")
        .ok_or_else(|| anyhow::anyhow!("GITHUB_APP_ID not found in credentials"))?;
    let private_key = credentials
        .get("GITHUB_APP_PRIVATE_KEY")
        .ok_or_else(|| anyhow::anyhow!("GITHUB_APP_PRIVATE_KEY not found in credentials"))?
        .clone();
    Ok((app_id_str.parse::<u64>()?, private_key))
}

/// Deprecated fallback: read the app credentials from the environment.
async fn load_env_credentials() -> Result<(u64, String), AppRegistrationError> {
    warn!("No GitHub App configuration found, falling back to environment variables");
    warn!("This fallback is deprecated. Please configure GitHub Apps in your config file.");

    let app_id = std::env::var("GITHUB_APP_ID")
        .context("failed to locate $GITHUB_APP_ID")?
        .parse::<u64>()?;

    let private_key = if let Ok(key) = std::env::var("GITHUB_APP_PRIVATE_KEY") {
        key
    } else if let Ok(path) = std::env::var("GITHUB_APP_PRIVATE_KEY_FILE") {
        tokio::fs::read_to_string(&path).await.with_context(|| {
            format!(
                "failed to read private key from $GITHUB_APP_PRIVATE_KEY_FILE: {}",
                path
            )
        })?
    } else {
        return Err(anyhow::anyhow!(
            "neither $GITHUB_APP_PRIVATE_KEY nor $GITHUB_APP_PRIVATE_KEY_FILE is set"
        )
        .into());
    };

    Ok((app_id, private_key))
}

/// One registered GitHub App's client.
pub struct AppClient {
    /// Numeric GitHub App ID.
    pub app_id: u64,
    /// App-authenticated (JWT) client; installation clients derived from
    /// it share its rate-limit state.
    pub octocrab: Octocrab,
    /// Rate-limit state of this app's client.
    pub(crate) rate_limit: Arc<RateLimitState>,
}

/// Register one GitHub App, returning its numeric app ID and an
/// app-authenticated (JWT) client.
pub async fn register_app_from_config(
    config: Option<&GitHubAppConfig>,
) -> Result<AppClient, AppRegistrationError> {
    let (app_id, private_key) = load_app_credentials(config).await?;
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(private_key.as_bytes())?;
    // octocrab defaults to no timeouts at all: a response that never
    // arrives would block the (serial) GitHubService forever.
    let timeouts = http_client::Timeouts {
        connect: GITHUB_CONNECT_TIMEOUT,
        io: GITHUB_IO_TIMEOUT,
    };
    // Rate limits are per app (and installation), so each app tracks its
    // own state rather than sharing one across apps.
    let rate_limit = Arc::new(RateLimitState::new());
    let octocrab = http_client::build_app_client(app_id.into(), key, timeouts, rate_limit.clone())
        .map_err(AppRegistrationError::Client)?;

    info!("Successfully registered as GitHub app {app_id}");

    Ok(AppClient {
        app_id,
        octocrab,
        rate_limit,
    })
}
