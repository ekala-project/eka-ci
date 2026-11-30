// NixOS option index generator.
//
// Evaluates the NixOS module system of a nixpkgs-like flake with
// `nix eval --json` (see `options.nix`) and transforms the result into
// a flat array of OptionEntry structs. No derivations are built: the
// expression mirrors what `nixosOptionsDoc` feeds into `options.json`
// (`lib.optionAttrSetToDocList`, visible and non-internal options only)
// but stays at evaluation time.
//
// Repositories without `nixos/lib/eval-config.nix` evaluate to `null`
// and yield an empty list rather than an error.

use std::collections::HashSet;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tracing::{debug, info};

use crate::types::OptionEntry;

/// Nix expression evaluated to produce the raw option list. It is a
/// function of `{ flakeRef, system }`.
const OPTIONS_NIX: &str = include_str!("options.nix");

/// Environment variable used to pass the flake reference into the
/// expression without having to escape it into Nix syntax.
const FLAKE_REF_ENV: &str = "EKACI_SEARCH_INDEX_FLAKE_REF";
/// Environment variable used to pass the target system.
const SYSTEM_ENV: &str = "EKACI_SEARCH_INDEX_SYSTEM";

/// Raw shape of each entry emitted by `options.nix`.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOption {
    name: String,
    #[serde(default)]
    description: Value,
    #[serde(default, rename = "type")]
    type_name: Option<String>,
    #[serde(default)]
    default: Value,
    #[serde(default)]
    example: Value,
    #[serde(default)]
    declarations: Vec<Value>,
    #[serde(default)]
    read_only: bool,
}

/// Generate the option entries for `flake_ref` by evaluating its NixOS
/// module system.
///
/// Returns an empty list when the flake has no NixOS modules.
pub async fn generate_option_entries(flake_ref: &str, system: &str) -> Result<Vec<OptionEntry>> {
    let start = Instant::now();

    let raw_json = run_nix_eval(flake_ref, system).await?;
    let entries = parse_options_json(&raw_json)?;

    info!(
        event = "options_entries_generated",
        entries = entries.len(),
        elapsed_ms = start.elapsed().as_millis() as u64,
        "generated option entries"
    );

    Ok(entries)
}

/// Build the `--expr` argument: apply `options.nix` to arguments read
/// from the environment.
fn build_expr() -> String {
    format!(
        "({OPTIONS_NIX}) {{ flakeRef = builtins.getEnv \"{FLAKE_REF_ENV}\"; \
         system = builtins.getEnv \"{SYSTEM_ENV}\"; }}"
    )
}

/// Run `nix eval --json --impure --expr ...` and return raw stdout.
///
/// `--impure` is needed for `builtins.getEnv` and for `builtins.getFlake`
/// on references without a `narHash`.
async fn run_nix_eval(flake_ref: &str, system: &str) -> Result<Vec<u8>> {
    debug!(
        event = "nix_eval_options_start",
        flake_ref = %flake_ref,
        "starting NixOS options evaluation"
    );

    let output = tokio::process::Command::new("nix")
        .args(["eval", "--json", "--impure", "--expr", &build_expr()])
        .env(FLAKE_REF_ENV, flake_ref)
        .env(SYSTEM_ENV, system)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("failed to spawn `nix eval` for options")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "options `nix eval` for {} exited with {}: {}",
            flake_ref,
            output.status,
            stderr.chars().take(500).collect::<String>()
        );
    }

    Ok(output.stdout)
}

/// Parse the JSON emitted by `options.nix` into sorted, de-duplicated
/// option entries. A top-level `null` (no NixOS modules) yields an
/// empty list.
pub fn parse_options_json(raw: &[u8]) -> Result<Vec<OptionEntry>> {
    let parsed: Option<Vec<RawOption>> =
        serde_json::from_slice(raw).context("failed to parse NixOS options JSON")?;
    let Some(raw_options) = parsed else {
        info!(
            event = "options_no_nixos_modules",
            "flake has no NixOS module system; options index will be empty"
        );
        return Ok(Vec::new());
    };

    let mut seen = HashSet::new();
    let mut entries: Vec<OptionEntry> = raw_options
        .into_iter()
        .filter(|raw| seen.insert(raw.name.clone()))
        .map(to_entry)
        .collect();

    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

/// Convert one raw option into an `OptionEntry`.
fn to_entry(raw: RawOption) -> OptionEntry {
    OptionEntry {
        name: raw.name,
        description: render_text(&raw.description).unwrap_or_default(),
        type_name: raw.type_name.unwrap_or_default(),
        default: render_value(&raw.default),
        example: render_value(&raw.example),
        declarations: raw.declarations.iter().filter_map(render_decl).collect(),
        read_only: raw.read_only,
    }
}

/// Render a description: a plain string, or a `{ _type = "mdDoc"; text }`
/// wrapper as produced by older nixpkgs.
fn render_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => map.get("text").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

/// Render a default or example value.
///
/// `literalExpression` / `literalMD` (and the legacy `literalExample`)
/// wrappers yield their text verbatim, which is Nix syntax or Markdown.
/// Any other value is serialised as JSON. `null` means "not set".
fn render_value(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Object(map) => match (map.get("_type"), map.get("text")) {
            (Some(Value::String(_)), Some(Value::String(text))) => Some(text.clone()),
            _ => Some(value.to_string()),
        },
        other => Some(other.to_string()),
    }
}

/// Render a declaration: a path string, or a `{ name, url }` attrset.
fn render_decl(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Object(map) => map
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: serde_json::Value) -> Vec<OptionEntry> {
        parse_options_json(&serde_json::to_vec(&value).unwrap()).unwrap()
    }

    #[test]
    fn null_means_no_options() {
        assert!(parse(serde_json::json!(null)).is_empty());
    }

    #[test]
    fn parses_literal_expressions_and_sorts() {
        let entries = parse(serde_json::json!([
            {
                "name": "services.openssh.enable",
                "description": "Whether to enable the OpenSSH daemon.\n",
                "type": "boolean",
                "default": { "_type": "literalExpression", "text": "false" },
                "example": null,
                "declarations": ["nixos/modules/services/networking/ssh/sshd.nix"],
                "readOnly": false
            },
            {
                "name": "boot.loader.grub.device",
                "description": "Device to install GRUB on.",
                "type": "string",
                "default": { "_type": "literalExpression", "text": "\"\"" },
                "example": { "_type": "literalMD", "text": "a *disk*" },
                "declarations": [],
                "readOnly": true
            }
        ]));
        assert_eq!(entries.len(), 2);
        let grub = &entries[0];
        assert_eq!(grub.name, "boot.loader.grub.device");
        assert_eq!(grub.default.as_deref(), Some("\"\""));
        assert_eq!(grub.example.as_deref(), Some("a *disk*"));
        assert!(grub.read_only);
        assert!(grub.declarations.is_empty());

        let ssh = &entries[1];
        assert_eq!(ssh.type_name, "boolean");
        assert_eq!(ssh.default.as_deref(), Some("false"));
        assert_eq!(ssh.example, None);
        assert_eq!(
            ssh.declarations,
            vec!["nixos/modules/services/networking/ssh/sshd.nix"]
        );
    }

    #[test]
    fn handles_legacy_shapes() {
        let entries = parse(serde_json::json!([{
            "name": "foo.bar",
            "description": { "_type": "mdDoc", "text": "Legacy *md*." },
            "type": null,
            "default": [1, 2],
            "example": { "plain": "attrs" },
            "declarations": [
                { "name": "<foo/bar.nix>", "url": "https://example.org" },
                "",
                42
            ]
        }]));
        let opt = &entries[0];
        assert_eq!(opt.description, "Legacy *md*.");
        assert_eq!(opt.type_name, "");
        assert_eq!(opt.default.as_deref(), Some("[1,2]"));
        assert_eq!(opt.example.as_deref(), Some(r#"{"plain":"attrs"}"#));
        assert_eq!(opt.declarations, vec!["<foo/bar.nix>"]);
        assert!(!opt.read_only);
    }

    #[test]
    fn deduplicates_by_name() {
        let entries = parse(serde_json::json!([
            { "name": "a", "description": "first" },
            { "name": "a", "description": "second" }
        ]));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].description, "first");
    }

    #[test]
    fn expr_applies_function_to_env_args() {
        let expr = build_expr();
        assert!(expr.contains(FLAKE_REF_ENV));
        assert!(expr.contains(SYSTEM_ENV));
        assert!(expr.trim_start().starts_with('('));
    }

    #[test]
    fn rejects_malformed_json() {
        assert!(parse_options_json(b"{\"not\": \"a list\"}").is_err());
    }
}
