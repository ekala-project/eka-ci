//! Parsing tests for the `vault` credential source.

use figment::Figment;
use figment::providers::{Format, Toml};
use serde::Deserialize;

use super::CredentialSource;

#[derive(Deserialize)]
struct Wrapper {
    credentials: CredentialSource,
}

fn parse(toml: &str) -> CredentialSource {
    Figment::from(Toml::string(toml))
        .extract::<Wrapper>()
        .expect("valid credentials toml")
        .credentials
}

#[test]
fn vault_mount_defaults_to_secret() {
    let creds = parse(
        r#"credentials = { vault = { address = "https://vault:8200", secret_path = "eka-ci/app" } }"#,
    );
    assert_eq!(
        creds,
        CredentialSource::Vault {
            address: "https://vault:8200".to_string(),
            secret_path: "eka-ci/app".to_string(),
            mount: "secret".to_string(),
            token_env: "VAULT_TOKEN".to_string(),
            namespace: None,
        }
    );
}

#[test]
fn vault_mount_is_configurable() {
    let creds = parse(
        r#"credentials = { vault = { address = "https://vault:8200", secret_path = "eka-ci/app", mount = "kv-ci", token_env = "MY_TOKEN", namespace = "team" } }"#,
    );
    assert_eq!(
        creds,
        CredentialSource::Vault {
            address: "https://vault:8200".to_string(),
            secret_path: "eka-ci/app".to_string(),
            mount: "kv-ci".to_string(),
            token_env: "MY_TOKEN".to_string(),
            namespace: Some("team".to_string()),
        }
    );
}
