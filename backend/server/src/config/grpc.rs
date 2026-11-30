//! `[grpc]` section: the experimental gRPC builder-registration endpoint.
//!
//! Absent (the default) means no gRPC server is started. The endpoint
//! only accepts builder registrations; builds are still dispatched via
//! `nix-build` and the remote-builder machines list.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::secret::Redacted;

/// Environment variable that overrides `[grpc] token_file`.
pub const GRPC_TOKEN_ENV: &str = "EKACI_GRPC_TOKEN";

/// Raw `[grpc]` section as written in `ekaci.toml`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GrpcFileConfig {
    /// Whether the endpoint is served (default: true when the section is present).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Socket address to listen on, e.g. `127.0.0.1:50051`.
    pub listen: SocketAddr,
    /// File holding the shared token builders must present on `Join`
    /// (`authorization: Bearer <token>`). Required unless `listen` is a
    /// loopback address. `EKACI_GRPC_TOKEN` takes precedence.
    #[serde(default)]
    pub token_file: Option<PathBuf>,
}

fn default_true() -> bool {
    true
}

/// Validated gRPC settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrpcConfig {
    pub listen: SocketAddr,
    /// Shared join token; `None` only for loopback listeners.
    pub token: Option<Redacted<String>>,
}

impl GrpcConfig {
    /// Validate an optional `[grpc]` section. Returns `None` when the
    /// section is absent or disabled.
    pub(crate) fn validate(raw: Option<GrpcFileConfig>) -> anyhow::Result<Option<GrpcConfig>> {
        let Some(raw) = raw.filter(|r| r.enabled) else {
            return Ok(None);
        };
        let env_token = std::env::var(GRPC_TOKEN_ENV).ok();
        let token = resolve_token(env_token, raw.token_file.as_deref())?;
        if token.is_none() && !raw.listen.ip().is_loopback() {
            bail!(
                "[grpc] listen = {} is not a loopback address; set [grpc] token_file \
                 or {GRPC_TOKEN_ENV} so builders must authenticate",
                raw.listen
            );
        }
        tracing::info!(
            event = "grpc_enabled",
            listen = %raw.listen,
            authenticated = token.is_some(),
            "gRPC builder registration endpoint enabled"
        );
        Ok(Some(GrpcConfig {
            listen: raw.listen,
            token,
        }))
    }
}

fn resolve_token(
    env_token: Option<String>,
    token_file: Option<&std::path::Path>,
) -> anyhow::Result<Option<Redacted<String>>> {
    let raw = match (env_token, token_file) {
        (Some(t), _) => t,
        (None, Some(path)) => std::fs::read_to_string(path)
            .with_context(|| format!("failed to read [grpc] token_file {}", path.display()))?,
        (None, None) => return Ok(None),
    };
    let token = raw.trim().to_string();
    if token.is_empty() {
        bail!("[grpc] token is empty");
    }
    Ok(Some(Redacted::new(token)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(listen: &str, token_file: Option<PathBuf>) -> GrpcFileConfig {
        GrpcFileConfig {
            enabled: true,
            listen: listen.parse().unwrap(),
            token_file,
        }
    }

    #[test]
    fn absent_or_disabled_is_none() {
        assert_eq!(GrpcConfig::validate(None).unwrap(), None);
        let mut f = file("127.0.0.1:50051", None);
        f.enabled = false;
        assert_eq!(GrpcConfig::validate(Some(f)).unwrap(), None);
    }

    #[test]
    fn loopback_without_token_is_allowed() {
        let cfg = GrpcConfig::validate(Some(file("127.0.0.1:50051", None))).unwrap();
        assert_eq!(cfg.unwrap().token, None);
    }

    #[test]
    fn non_loopback_requires_token() {
        assert!(GrpcConfig::validate(Some(file("0.0.0.0:50051", None))).is_err());
    }

    #[test]
    fn token_file_is_read_and_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "s3cret\n").unwrap();
        let token = resolve_token(None, Some(&path)).unwrap();
        assert_eq!(token, Some(Redacted::new("s3cret".to_string())));
    }

    #[test]
    fn env_token_wins_and_empty_is_rejected() {
        let token = resolve_token(Some("env".into()), None).unwrap();
        assert_eq!(token, Some(Redacted::new("env".to_string())));
        assert!(resolve_token(Some("  ".into()), None).is_err());
    }

    #[test]
    fn parses_from_toml() {
        use figment::providers::Format;
        let f: GrpcFileConfig =
            figment::Figment::from(figment::providers::Toml::string("listen = \"[::1]:50051\""))
                .extract()
                .unwrap();
        assert!(f.enabled);
        assert_eq!(f.token_file, None);
    }
}
