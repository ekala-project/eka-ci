//! Access control for the Prometheus endpoint (`[metrics]` in `ekaci.toml`).
//!
//! `/v1/metrics` always accepts an admin web-UI JWT. Those expire after
//! seven days, so scrapers use one of the options below instead:
//!
//! - a static bearer token (`token`, `token_file` or the
//!   `EKACI_METRICS_TOKEN` environment variable), sent by Prometheus via
//!   `authorization.credentials_file`;
//! - `public = true`, which serves metrics without any authentication.
//!   Only use it when the listener is not reachable from untrusted
//!   networks.

use std::path::PathBuf;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::secret::Redacted;

/// Environment variable that overrides `token` / `token_file`.
pub const METRICS_TOKEN_ENV: &str = "EKACI_METRICS_TOKEN";

/// Raw `[metrics]` section as written in the config file.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct MetricsFileConfig {
    /// Static bearer token accepted by `/v1/metrics`. Prefer
    /// `token_file` or `EKACI_METRICS_TOKEN` so it stays out of the
    /// config file.
    #[serde(default)]
    pub token: Option<Redacted<String>>,
    /// File whose (trimmed) contents are the bearer token.
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// Serve `/v1/metrics` without authentication.
    #[serde(default)]
    pub public: bool,
}

/// Resolved access policy for `/v1/metrics`.
#[derive(Debug, Clone, Default)]
pub struct MetricsAuth {
    /// Static bearer token, if configured.
    pub token: Option<Redacted<String>>,
    /// Serve metrics without authentication.
    pub public: bool,
}

impl MetricsAuth {
    /// Whether `presented` matches the configured static token, compared
    /// in constant time.
    pub fn token_matches(&self, presented: &str) -> bool {
        let Some(token) = &self.token else {
            return false;
        };
        subtle::ConstantTimeEq::ct_eq(presented.as_bytes(), token.expose().as_bytes()).into()
    }
}

/// Resolve the metrics policy. Precedence for the token:
/// `EKACI_METRICS_TOKEN` > `token_file` > `token`.
pub(crate) fn resolve_metrics_auth(
    raw: Option<MetricsFileConfig>,
    env_token: Option<String>,
) -> anyhow::Result<MetricsAuth> {
    let raw = raw.unwrap_or_default();
    let token = match (env_token, &raw.token_file, raw.token) {
        (Some(env), _, _) => Some(env),
        (None, Some(path), _) => Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("failed to read metrics.token_file {}", path.display()))?,
        ),
        (None, None, token) => token.map(Redacted::into_inner),
    };
    let token = match token.map(|t| t.trim().to_string()) {
        Some(t) if t.is_empty() => bail!("metrics token must not be empty"),
        Some(t) => Some(Redacted::new(t)),
        None => None,
    };

    if raw.public {
        tracing::warn!(
            event = "metrics_public",
            "metrics.public = true: /v1/metrics is served without authentication"
        );
    } else if token.is_some() {
        tracing::info!(
            event = "metrics_token_configured",
            "/v1/metrics accepts the configured bearer token"
        );
    }
    Ok(MetricsAuth {
        token,
        public: raw.public,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn file_config(token: Option<&str>, token_file: Option<PathBuf>) -> MetricsFileConfig {
        MetricsFileConfig {
            token: token.map(|t| Redacted::new(t.to_string())),
            token_file,
            public: false,
        }
    }

    #[test]
    fn absent_section_is_admin_only() {
        let auth = resolve_metrics_auth(None, None).unwrap();
        assert!(auth.token.is_none());
        assert!(!auth.public);
        assert!(!auth.token_matches(""));
    }

    #[test]
    fn inline_token_matches_exactly() {
        let auth = resolve_metrics_auth(Some(file_config(Some("s3cret"), None)), None).unwrap();
        assert!(auth.token_matches("s3cret"));
        assert!(!auth.token_matches("s3cre"));
        assert!(!auth.token_matches("s3crett"));
    }

    #[test]
    fn token_file_is_trimmed_and_beats_inline() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "from-file").unwrap();
        let raw = file_config(Some("inline"), Some(file.path().to_path_buf()));
        let auth = resolve_metrics_auth(Some(raw), None).unwrap();
        assert!(auth.token_matches("from-file"));
        assert!(!auth.token_matches("inline"));
    }

    #[test]
    fn env_beats_file_config() {
        let raw = file_config(Some("inline"), Some(PathBuf::from("/nonexistent")));
        let auth = resolve_metrics_auth(Some(raw), Some("from-env".into())).unwrap();
        assert!(auth.token_matches("from-env"));
    }

    #[test]
    fn empty_or_unreadable_token_is_rejected() {
        assert!(resolve_metrics_auth(Some(file_config(Some("  "), None)), None).is_err());
        let raw = file_config(None, Some(PathBuf::from("/nonexistent/token")));
        assert!(resolve_metrics_auth(Some(raw), None).is_err());
    }

    #[test]
    fn parses_from_toml() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        let parse = |s: &str| {
            Figment::from(Toml::string(s))
                .extract::<MetricsFileConfig>()
                .ok()
        };
        let raw = parse("token_file = \"/run/secrets/metrics\"\npublic = false").unwrap();
        assert_eq!(raw.token_file, Some(PathBuf::from("/run/secrets/metrics")));
        assert!(parse("tokn = \"x\"").is_none());
    }
}
