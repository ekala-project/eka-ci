# Configuring Caches

This guide explains how to configure binary caches so that Eka CI pushes successful build
outputs to them.

## Overview

Eka CI uses a **two-tier configuration model** for security:

1. **Server configuration** (trusted, `ekaci.toml`): defines the available caches, their
   credentials and which repositories and branches may use them.
2. **Repository configuration** (untrusted, `.ekaci/config.json`): references caches by ID
   only.

Repository contributors therefore cannot run arbitrary push commands, read credentials, push
to caches they are not permitted to use, or define new caches.

## Server configuration

Caches are defined in the server configuration file (`~/.config/ekaci/ekaci.toml` by
default, or the file given with `--config-file`). Remember that TOML inline tables must stay
on one line; use `[caches.credentials]` sub-tables for longer values.

```toml
[security]
max_hook_timeout_seconds = 300  # wall-clock limit for each push
audit_hooks = true              # structured audit log for every push

[[caches]]
id = "production-s3"
cache_type = "nix-copy"
destination = "s3://my-bucket/nix-cache?region=us-east-1"
credentials = { env = { vars = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"] } }

[[caches]]
id = "public-cachix"
cache_type = "cachix"
destination = "my-cache-name"
credentials = { cachix-token = { env_var = "CACHIX_AUTH_TOKEN" } }
```

Destinations are validated at startup: URLs must use `s3`, `https`, `http`, `ssh` or `ssh-ng`,
bare names are only accepted for `cachix`, and hosts that are private, loopback or link-local
are rejected unless `[security] allow_private_cache_hosts = true`.

## Cache types

### Nix copy (S3 and HTTP binary caches)

Runs `nix copy --to <destination> <outputs>`.

```toml
[[caches]]
id = "s3-cache"
cache_type = "nix-copy"
destination = "s3://my-bucket/nix-cache?region=us-west-2"
credentials = { env = { vars = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"] } }
```

Useful S3 destination forms:
- `s3://bucket/path?region=REGION`
- `s3://bucket/path?endpoint=URL` for S3-compatible services such as MinIO

Push commands only see the variables produced by the credential source (see
[What a push hook receives](#what-a-push-hook-receives)), so supply AWS keys through the
credential source rather than `?profile=` or `~/.aws`.

### Cachix

Runs `cachix push <destination> <outputs>`.

```toml
[[caches]]
id = "my-cachix"
cache_type = "cachix"
destination = "my-cache-name"
credentials = { cachix-token = { env_var = "CACHIX_AUTH_TOKEN" } }
```

The `cachix-token` source reads the named variable from the server's environment and passes
it to `cachix` as `CACHIX_AUTH_TOKEN`.

### Attic

Runs `attic push <destination> <outputs>`.

```toml
[[caches]]
id = "attic-cache"
cache_type = "attic"
destination = "https://attic.example.com/my-cache"
credentials = { env = { vars = ["ATTIC_TOKEN"] } }
```

`attic` must be able to authenticate from the variables the credential source provides.

## Credential sources

Every source produces a set of `NAME=value` pairs that become the push command's
environment.

### Environment variables

```toml
[caches.credentials]
env = { vars = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"] }
```

Reads the listed variables from the server's environment (for example from a systemd
`EnvironmentFile=`). Startup is not affected, but the push fails if a variable is missing.

### File

```toml
[caches.credentials]
file = { path = "/etc/eka-ci/cache-credentials" }
```

The file is either a JSON object of strings or `KEY=VALUE` lines (one value per line, `#`
comments allowed):

```
AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE
AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY
```

Make it readable only by the service user (`chmod 600`).

### HashiCorp Vault

```toml
[caches.credentials.vault]
address = "https://vault.example.com:8200"
secret_path = "eka-ci/s3-cache"
mount = "secret"            # optional, KV v2 mount, default "secret"
token_env = "VAULT_TOKEN"   # optional, default VAULT_TOKEN
namespace = "prod"          # optional, Vault Enterprise
```

The secret is read from the KV v2 engine mounted at `mount` (default `secret`), so
`secret_path` is relative to that mount (do not prefix it with `secret/` or `secret/data/`):
the example above reads `GET /v1/secret/data/eka-ci/s3-cache`. Set `mount` when the engine is
mounted somewhere other than `secret/`. All keys of the secret become variables:

```bash
vault kv put secret/eka-ci/s3-cache \
  AWS_ACCESS_KEY_ID="AKIA..." \
  AWS_SECRET_ACCESS_KEY="wJal..."

vault policy write eka-ci - <<EOF
path "secret/data/eka-ci/*" {
  capabilities = ["read"]
}
EOF
```

### AWS Secrets Manager

```toml
[caches.credentials.aws-secrets-manager]
secret_name = "eka-ci/s3-cache-credentials"
region = "us-east-1"   # optional, defaults to the AWS SDK's region resolution
```

The secret must be a JSON object of strings:

```json
{
  "AWS_ACCESS_KEY_ID": "AKIAIOSFODNN7EXAMPLE",
  "AWS_SECRET_ACCESS_KEY": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
}
```

The server authenticates to Secrets Manager with the standard AWS SDK credential chain
(environment, profile, instance role).

### systemd credentials

```toml
[caches.credentials]
systemd-credential = { name = "s3-cache-creds" }
```

Reads `$CREDENTIALS_DIRECTORY/<name>`. The content must be a **JSON object** to yield several
variables; any other content becomes a single variable named after the credential.

```bash
printf '%s' '{"AWS_ACCESS_KEY_ID":"AKIA...","AWS_SECRET_ACCESS_KEY":"wJal..."}' \
  | systemd-creds encrypt --name=s3-cache-creds - /etc/credstore.encrypted/s3-cache-creds
```

Load it into the unit with `LoadCredentialEncrypted=s3-cache-creds` (or, with the NixOS module,
`services.eka-ci.credentials`).

### Instance metadata (AWS EC2 only)

```toml
[[caches]]
id = "s3-cache"
cache_type = "nix-copy"
destination = "s3://my-cache/nix?region=us-east-1"
credentials = "instance-metadata"
```

Uses the AWS SDK's default chain (on EC2, the instance role) and passes the resulting
`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`. GCP and Azure metadata
services are not supported.

### AWS profile

```toml
[caches.credentials]
aws-profile = { profile = "production" }
```

Reads the named section of `$HOME/.aws/credentials` (of the service user) and maps
`aws_access_key_id`, `aws_secret_access_key` and `aws_session_token` to the usual variables.

### No authentication

```toml
credentials = "none"
```

For destinations that need no credentials.

## Cache permissions

Control which repositories and branches may push to each cache:

```toml
[caches.permissions]
allow_all = false
allowed_repos = ["myorg/*", "anotherorg/special-repo"]
allowed_branches = ["main", "release/*"]
```

- `allow_all = true` (the default when the table is present) ignores both lists.
- `allowed_repos` matches `owner/repo`; an empty list allows every repository.
- `allowed_branches` matches branch names; an empty list allows every branch, including PR
  builds.
- Patterns: an exact name, `*`, `prefix/*` or `*/suffix`. The slash is part of the match, so
  `release/*` does not match `releasefoo` and `myorg/*` does not match `myorg-other/repo`.
  Other wildcard positions are not supported: `myorg/prod-*` is compared literally.

**How branches are decided.** When a derivation finishes building, Eka CI looks at every
evaluation (jobset) that references it and allows the push if **any** of them passes. An
evaluation of a push to a tracked branch, or of a PR's base branch, carries that branch name.
A PR head evaluation carries no branch. Consequently:

- with `allowed_branches` set, a derivation that only appears in PR heads is **not** pushed;
  it is pushed once the same derivation is built for an allowed branch;
- with `allowed_branches` empty, PR builds are pushed (subject to `allowed_repos`).

## Repository configuration

In `.ekaci/config.json`, reference caches by ID per job:

```json
{
  "jobs": {
    "my-package": {
      "file": "default.nix",
      "caches": ["production-s3", "public-cachix"]
    }
  }
}
```

Unknown cache IDs are skipped with a warning.

## How pushes run

Each entry in a job's `caches` list becomes a **post-build push hook**:

1. After a derivation builds successfully, the recorder loads the job configuration stored
   for it (the job's `caches` list).
2. For each cache ID it looks up the server's `[[caches]]` entry, checks the permissions
   above, loads the credentials (fresh for every build) and builds the command for the cache
   type (`nix copy --to`, `cachix push` or `attic push`, followed by the output paths).
3. It queries the derivation's output paths from the Nix store and hands all hooks to the hook
   executor. Builds are never blocked or failed by a push.
4. The executor runs the hooks one after another, each with the
   `[security] max_hook_timeout_seconds` limit, and records the result.

Only these server-defined cache pushes exist; repositories cannot define their own hook
commands.

### What a push hook receives

The command runs directly (no shell) with a **cleared environment** containing only:

| Variable | Value |
| --- | --- |
| credential variables | Everything the cache's credential source produced |
| `DRV_PATH` | The derivation path |
| `OUT_PATHS` | Space-separated output paths |
| `EKA_JOB_NAME` | Job name from `.ekaci/config.json` |
| `EKA_IS_FOD` | `true` or `false` |
| `EKA_SYSTEM` | Build platform, e.g. `x86_64-linux` |
| `EKA_PNAME` | Package name, when known |
| `EKA_BUILD_LOG_PATH` | Absolute path to the build log, `{logs_dir}/{drv_hash}/build.log` (the log shown in the web UI); unset if no log file exists |
| `EKA_COMMIT_SHA` | Commit that was evaluated |

Of the server's own environment, only `PATH` and `HOME` are inherited; everything else
(including other secrets) is withheld. `cachix` and `attic` are not bundled with EkaCI: put
them on the service's `PATH` (for example `systemd.services.eka-ci.path`) if you use those
cache types. Each output path is passed to the push command as a separate argument.

### Logs

Each run writes its output to `{logs_dir}/{drv_hash}/hook-push-<cache id>.log`, also
available from the API at `/v1/logs/{drv}/hooks/push-<cache id>` and listed by
`/v1/drvs/{drv}/hooks`. In the server log, look for (the first line needs `RUST_LOG=debug`):

```
DEBUG Sent hook task for drv /nix/store/...-foo.drv (job: my-package)
INFO  Executing 1 hooks for drv: /nix/store/...-foo.drv (job: my-package)
INFO  Hook 'push-production-s3' succeeded for drv /nix/store/...-foo.drv (exit_code: 0)
WARN  Hook 'push-production-s3' failed for drv ... (exit_code: 1)
WARN  Permission denied for cache 'prod-cache' in myorg/myrepo: Branch information required for cache prod-cache but not provided
WARN  Cache ID 'nonexistent-cache' not found in server registry, skipping
```

With `audit_hooks = true` there are also structured `hook_execution_start`,
`hook_execution_complete`, `hook_execution_timeout` and `hook_execution_error` events.

## Complete examples

### Public open source project

```toml
[[caches]]
id = "public-cachix"
cache_type = "cachix"
destination = "my-oss-project"
credentials = { cachix-token = { env_var = "CACHIX_AUTH_TOKEN" } }
permissions = { allow_all = true }
```

### Private company caches

```toml
[[caches]]
id = "dev-cache"
cache_type = "nix-copy"
destination = "s3://company-dev-cache/nix?region=us-east-1"
credentials = { aws-profile = { profile = "dev" } }
permissions = { allow_all = false, allowed_repos = ["company/*"] }

[[caches]]
id = "prod-cache"
cache_type = "nix-copy"
destination = "s3://company-prod-cache/nix?region=us-east-1"

[caches.credentials.vault]
address = "https://vault.company.internal:8200"
secret_path = "eka-ci/prod-s3"

[caches.permissions]
allow_all = false
allowed_repos = ["company/*"]
allowed_branches = ["main", "release/*"]
```

```json
{
  "jobs": {
    "backend": {
      "file": "backend.nix",
      "caches": ["dev-cache", "prod-cache"]
    }
  }
}
```

PR builds go to `dev-cache` only; builds of `main` and `release/*` go to both.

### EC2 instance role

```toml
[[caches]]
id = "s3-cache"
cache_type = "nix-copy"
destination = "s3://my-cache/nix?region=us-east-1"
credentials = "instance-metadata"
permissions = { allow_all = true }
```

The role needs `s3:PutObject`, `s3:GetObject` and `s3:ListBucket` on the bucket.

## Troubleshooting

**Nothing is pushed.** Check that the cache ID in `.ekaci/config.json` matches the server
config, that the permissions allow the repository and branch (remember that PR-only builds
are not pushed when `allowed_branches` is set), and look for the log lines above.

**Credentials not found.** `Environment variable AWS_ACCESS_KEY_ID not found` means the
server process lacks the variable; check `Environment=` / `EnvironmentFile=` in the unit.

**Timeouts.** `Hook execution timed out` means the push exceeded
`max_hook_timeout_seconds`; raise it or check connectivity to the destination.

**Verify credentials by hand** with the same values:

```bash
nix copy --to 's3://bucket/path?region=us-east-1' /nix/store/...-some-output
cachix push my-cache /nix/store/...-some-output
```

## Further reading

- [Server Configuration](./server-configuration.md) — credential and permission reference
- [Nix binary caches](https://nixos.org/manual/nix/stable/package-management/binary-cache-substituter.html)
- [Cachix documentation](https://docs.cachix.org/)
- [Attic documentation](https://docs.attic.rs/)
