//! Builds the GitHub App `Octocrab` client on a custom tower stack.
//!
//! octocrab's default builder offers no hook to see response headers, so
//! the stack is assembled here (mirroring octocrab's default client) with
//! [`RateLimitLayer`] directly above the HTTP connector. Installation
//! clients derived via `Octocrab::installation` share the same stack.
//!
//! octocrab's retry middleware sits above the rate-limit layer: when it
//! retries a 429, the retried request waits in the rate-limit layer for
//! `retry-after` instead of being re-sent immediately.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use http::header::USER_AGENT;
use http::{HeaderValue, Uri};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_timeout::TimeoutConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use octocrab::auth::AppAuth;
use octocrab::models::AppId;
use octocrab::service::middleware::auth_header::AuthHeaderLayer;
use octocrab::service::middleware::base_uri::BaseUriLayer;
use octocrab::service::middleware::extra_headers::ExtraHeadersLayer;
use octocrab::service::middleware::retry::RetryConfig;
use octocrab::{AuthState, Octocrab, OctocrabBuilder};
use tower::retry::RetryLayer;
use tower_http::follow_redirect::FollowRedirectLayer;

use super::rate_limit::{RateLimitLayer, RateLimitState};

const GITHUB_BASE_URI: &str = "https://api.github.com";
const GITHUB_UPLOAD_URI: &str = "https://uploads.github.com";
/// Retries for connection errors, 5xx and 429 (octocrab's default).
const HTTP_RETRIES: usize = 3;

/// Connection timeouts for the GitHub client.
pub(crate) struct Timeouts {
    pub connect: Duration,
    pub io: Duration,
}

/// Build an app-authenticated client whose requests respect GitHub's
/// rate-limit headers (see [`super::rate_limit`]), tracked in `state`.
pub(crate) fn build_app_client(
    app_id: AppId,
    key: jsonwebtoken::EncodingKey,
    timeouts: Timeouts,
    state: Arc<RateLimitState>,
) -> anyhow::Result<Octocrab> {
    let https = HttpsConnectorBuilder::new()
        .with_native_roots()
        .context("failed to load native TLS root certificates")?
        .https_or_http()
        .enable_http1()
        .build();
    let mut connector = TimeoutConnector::new(https);
    connector.set_connect_timeout(Some(timeouts.connect));
    connector.set_read_timeout(Some(timeouts.io));
    connector.set_write_timeout(Some(timeouts.io));
    let client = Client::builder(TokioExecutor::new()).build(connector);

    let base_uri = Uri::from_static(GITHUB_BASE_URI);
    let upload_uri = Uri::from_str(GITHUB_UPLOAD_URI).context("invalid upload URI")?;
    let user_agent = HeaderValue::from_static(concat!("eka-ci/", env!("CARGO_PKG_VERSION")));

    let octocrab = OctocrabBuilder::new_empty()
        .with_service(client)
        .with_layer(&RateLimitLayer::new(state))
        .with_layer(&RetryLayer::new(RetryConfig::Simple(HTTP_RETRIES)))
        .with_layer(&FollowRedirectLayer::new())
        .with_layer(&ExtraHeadersLayer::new(Arc::new(vec![(
            USER_AGENT, user_agent,
        )])))
        .with_layer(&BaseUriLayer::new(base_uri.clone()))
        .with_layer(&AuthHeaderLayer::new(None, base_uri, upload_uri))
        .with_auth(AuthState::App(AppAuth { app_id, key }))
        .build()
        .context("failed to build GitHub client")?;
    Ok(octocrab)
}
