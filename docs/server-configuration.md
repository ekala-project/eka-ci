# Server Configuration

The server is configured with a single TOML file, by default
`~/.config/ekaci/ekaci.toml` (`$XDG_CONFIG_HOME/ekaci/ekaci.toml`). Use `--config-file` or
`EKA_CI_CONFIG_FILE` to point elsewhere. Unknown keys are ignored silently, so check
spelling and table placement carefully.

The parser follows TOML 1.0: an inline table (`{ ... }`) must stay on one line. For longer
values use a sub-table such as `[github_apps.credentials.vault]`. Keys written after a
`[table]` header belong to that table, so put top-level keys such as `db_path` **before**
the first header.

## Minimal example

```toml
[[admins]]
username  = "octocat"
github_id = 583231

[[github_apps]]
id = "main"
credentials = { file = { path = "/etc/eka-ci/github-app.json" } }
```

Start it with the webhook secret in the environment (or set `[security] webhook_secret`):

```bash
GITHUB_WEBHOOK_SECRET=... eka_ci_server
```

## Full example

```toml
# Top-level keys first: everything after a [table] header belongs to that table.
db_path  = "/var/lib/eka-ci/sqlite.db"
logs_dir = "/var/lib/eka-ci/build-logs"

build_no_output_timeout_seconds = 1200    # 20 minutes
build_max_duration_seconds      = 14400   # 4 hours
graph_lru_capacity              = 100000  # see lru-cache-tuning.md
require_approval                = true    # only approved authors trigger PR builds
merge_queue_require_approval    = false
default_merge_method            = "squash"

[web]
address = "127.0.0.1"
port = 3030
allowed_origins = ["https://dashboard.example.com"]

[unix]
socket_path = "/run/eka-ci/ekaci.socket"

[[admins]]
username  = "octocat"
github_id = 583231

# OAuth login for the web UI (secrets better supplied via env vars)
[oauth]
client_id    = "github-oauth-client-id"
redirect_url = "https://ci.example.com/github/auth/callback"

[security]
max_hook_timeout_seconds = 300
audit_hooks              = true
# webhook_secret is better supplied via GITHUB_WEBHOOK_SECRET

[eval]
timeout_secs    = 1800
memory_limit_mb = 8192
provenance      = false

[sandbox]
network_allow = ["10.20.0.5/32"]   # e.g. an internal binary cache
network_deny  = []

[checks]
timeout_secs    = 1800
memory_limit_mb = 8192

[[github_apps]]
id = "production"

[github_apps.credentials.vault]
address     = "https://vault.example.com:8200"
secret_path = "eka-ci/github-app"
mount       = "secret"        # KV v2 mount point (default "secret")
token_env   = "VAULT_TOKEN"

[github_apps.permissions]
allow_all     = false
allowed_repos = ["myorg/*"]

[[caches]]
id          = "s3-cache"
cache_type  = "nix-copy"
destination = "s3://bucket/path"

[caches.credentials.aws-secrets-manager]
secret_name = "eka-ci/s3-credentials"
region      = "us-east-1"

[caches.permissions]
allow_all        = false
allowed_repos    = ["myorg/production"]
allowed_branches = ["main"]

[mcp]
enabled = true
```

## Top-level keys

| Key | Default | Meaning |
| --- | --- | --- |
| `db_path` | `$XDG_DATA_HOME/ekaci/sqlite.db` | SQLite database. |
| `logs_dir` | `$XDG_DATA_HOME/ekaci/build-logs` | Build and hook logs. |
| `require_approval` | `true` | Only build PRs whose author is on the approved-users list, which always includes `[[admins]]`. The server warns at startup if this is on and no admins are configured. |
| `merge_queue_require_approval` | `false` | The same check for merge-queue entries (matched by commit author name). |
| `build_no_output_timeout_seconds` | `1200` | Kill a build that prints nothing for this long (clamped to 30–86400). |
| `build_max_duration_seconds` | `14400` | Absolute wall-clock cap per build (clamped to 60–604800). |
| `graph_lru_capacity` | `100000` | Nodes in the in-memory derivation graph; see [LRU Cache Tuning](./lru-cache-tuning.md). |
| `default_merge_method` | `"squash"` | Method used by `@eka-ci merge` without an argument: `merge`, `squash` or `rebase`. |

Remote builders are read from `/etc/nix/machines` (the standard Nix machines file), not from
`ekaci.toml`.

## Sections

### `[web]`

| Key | Default | Meaning |
| --- | --- | --- |
| `address` | `127.0.0.1` | IPv4 bind address for the HTTP server (API under `/v1`, webhooks under `/github`, `/gitlab`, `/gitea`, web UI at `/`). |
| `port` | `3030` | TCP port. |
| `static_dir` | `$XDG_DATA_HOME/ekaci/static` | Web UI files. The package ships them in `share/eka-ci/static`. `bundle_path` is a deprecated alias. |
| `allowed_origins` | `[]` | CORS allow-list of exact `http(s)://host[:port]` origins; `*` is rejected. Empty means same-origin only. |

For production, bind to `127.0.0.1` and let a reverse proxy terminate TLS. Prometheus
metrics are served at `/v1/metrics`; see [`[metrics]`](#metrics) for scrape access.

### `[unix]`

| Key | Default | Meaning |
| --- | --- | --- |
| `socket_path` | `$XDG_RUNTIME_DIR/ekaci/ekaci.socket` | Socket used by the `ekaci` CLI. |

### `[oauth]`

GitHub OAuth login for the web UI. Optional: without it, nobody can log in, so admin-only
API endpoints are unusable (`/v1/metrics` can still use a [`[metrics]`](#metrics) token).

| Key | Env override | Default | Meaning |
| --- | --- | --- | --- |
| `client_id` | `GITHUB_OAUTH_CLIENT_ID` | none | OAuth client ID. |
| `client_secret` | `GITHUB_OAUTH_CLIENT_SECRET` | none | OAuth client secret. |
| `redirect_url` | `GITHUB_OAUTH_REDIRECT_URL` | `http://{address}:{port}/github/auth/callback` | Must match the callback URL registered on GitHub. |
| `jwt_secret` | `JWT_SECRET` | random per start | Signs session tokens (valid 7 days). Without it, sessions end at every restart. |

The environment variable wins over the file.

### `[[admins]]`

GitHub users who are always admins. Each entry needs the `username` and the
numeric `github_id` (`gh api users/<username> -q .id`); the id is what is
matched, since usernames can change.

On every startup each admin is added to the approved-users list (so their PRs
pass `require_approval`) and, if they have logged in before, promoted to admin.
Admins who have not logged in yet are granted admin on their first web-UI
login. Approved-user and admin status otherwise live only in the database, so
without this a fresh database has no admin able to approve anyone.

Demoting a configured admin through the API only lasts until their next login
or a server restart; remove them from the config instead.

### `[security]`

| Key | Default | Meaning |
| --- | --- | --- |
| `webhook_secret` | none | Shared secret for webhook verification on all forges (GitHub/Gitea HMAC-SHA256, GitLab `X-Gitlab-Token`). `GITHUB_WEBHOOK_SECRET` overrides it. **The server refuses to start without one** unless `allow_insecure_webhooks` is set. |
| `allow_insecure_webhooks` | `false` | Accept unsigned webhooks when no secret is set. Local development only. Env: `EKACI_ALLOW_INSECURE_WEBHOOKS=1`. |
| `allow_private_cache_hosts` | `false` | Allow `[[caches]]` destinations on private, loopback or link-local hosts (otherwise rejected at startup as SSRF). Env: `EKACI_ALLOW_PRIVATE_CACHE_HOSTS=1`. |
| `max_hook_timeout_seconds` | `300` | Wall-clock cap for each cache-push hook (clamped to 1–86400). |
| `audit_hooks` | `true` | Emit structured audit log records for every hook run. |

### `[eval]`

Every `iets eval-jobs` run (PR/branch evaluation, `passthru.tests`, and re-evaluation of
garbage-collected `.drv` files) executes inside an evaluation sandbox, because the Nix code
comes from untrusted pull requests. One evaluation is not covered yet: listing a flake's
`checks`/`packages` (`nix eval` of the pull request's flake, used when those flake outputs
are enabled) still runs directly on the server, with its network and environment and no
limits.

- **bubblewrap** (`bwrap --unshare-all --clearenv --die-with-parent --new-session`): the
  process sees no inherited environment variables (only `PATH`,
  `HOME`, `TMPDIR`, `NIX_REMOTE=daemon`), a private `/tmp` and home, and of the host
  filesystem only `/nix/store`, the Nix daemon socket, the repository worktree (read-only)
  and a few files from `/etc` (`ssl/certs`, `resolv.conf`, `hosts`, `passwd`,
  `group`, `static`). Server secrets, `$CREDENTIALS_DIRECTORY` and the SQLite database are
  not reachable.
- **landlock**, applied by `ekaci-sandbox-helper` inside the namespace, restricts file
  access to the same paths. It is best-effort: on a kernel without landlock the sandbox
  degrades to bubblewrap only and the server logs a warning at startup.
- **iets** evaluates the job file in pure mode (its default for a file argument; Eka CI does
  not pass `--impure`); filesystem and network restrictions are enforced by bwrap +
  landlock + passt (not by Nix-level `restrict-eval` / `allowed-uris`).
- **Network** is filtered (see [`[sandbox]`](#sandbox)): fetches made during evaluation
  cannot reach the host or its private networks directly.

| Key | Default | Meaning |
| --- | --- | --- |
| `timeout_secs` | `1800` | Wall-clock limit per evaluation (10–86400). On expiry the whole sandbox is killed and the evaluation fails with a timeout error. |
| `memory_limit_mb` | `8192` | Memory threshold for `iets eval-jobs` workers (≥ 1024), passed as `--max-memory-size`: a worker whose resident memory exceeds it is replaced after its current job. Not a hard cap and not enforced with `RLIMIT_AS`, because each iets process reserves ~36 GiB of address space up front; use a cgroup limit such as systemd `MemoryMax` for a hard cap. |
| `provenance` | `false` | Pass `--provenance` to `iets eval-jobs`, adding source position (`file:line:col`) to each job output. |

`allowed_uris` was removed with the switch to `iets`, which evaluates in pure mode, with
eval-time network access controlled by the sandbox. Setting it has no effect; the server
logs a warning at startup asking to remove it.

Note that `NIX_PATH` is not passed through, so
`<nixpkgs>` lookups do not resolve inside evaluations.

**Requirements.** `bwrap` and `pasta` (from [passt](https://passt.top)) must be on the
server's `PATH`, and the host must allow unprivileged user namespaces. Under systemd the
unit must not set `RestrictNamespaces=true`, its `SystemCallFilter` must permit `@mount`
and `capset`, `/dev/net/tun` must be accessible and `AF_NETLINK` sockets allowed (the
NixOS module does all of this). The server runs a preflight of both the isolation and the
network filter at startup and **refuses to start** if either fails — there is no
unsandboxed or unfiltered fallback.

### `[sandbox]`

Network policy shared by every sandbox that has network access: evaluation, dev-shell
capture for checks (`nix develop` / `nix-shell`), and checks with `allow_network = true`.
Checks with `allow_network = false` get no direct network (`bwrap --unshare-net`); the Nix
daemon socket still works (see the daemon caveat below).

Network access goes through `pasta`, which gives the sandbox its own network namespace
and relays its traffic through ordinary sockets of the server. Inside that namespace
`unreachable` routes cover:

- private and special ranges: `0.0.0.0/8`, `10.0.0.0/8`, `100.64.0.0/10` (CGNAT),
  `169.254.0.0/16` (link-local, including cloud metadata at `169.254.169.254`),
  `172.16.0.0/12`, `192.0.0.0/24`, `192.0.2.0/24`, `192.168.0.0/16`, `198.18.0.0/15`,
  `198.51.100.0/24`, `203.0.113.0/24`, `224.0.0.0/4`, `240.0.0.0/4`;
- every IPv4 address of the server itself (snapshotted at each spawn), so services the
  server exposes on a public address are unreachable too. Only addresses on the server's
  interfaces are covered: behind 1:1 NAT (a cloud elastic or floating IP) the public
  address is not on an interface and stays reachable; add it to `network_deny`;
- the server's loopback: `pasta` runs with `--no-map-gw` and without loopback port
  forwarding, so `127.0.0.1` inside the sandbox is the sandbox's own loopback.

IPv6 is disabled in the sandbox. DNS works through a fixed resolver address that `pasta`
forwards to the server's resolver. The routes are installed before the sandboxed code
starts, from a user namespace it cannot act in: code in the sandbox gets `EPERM` when it
tries to change them.

With this filter, `allow_network` in a repository's `.ekaci/config.json` gives a pull
request internet egress only, never the server's private networks or local services
*directly*. It does not close the channel below, which exists with or without it.

**The Nix daemon is outside the filter.** Every sandbox reaches the Nix daemon socket (Nix
needs it to evaluate and build). Code from a pull request, including a check with
`allow_network = false` and an evaluation via import-from-derivation, can therefore ask the
daemon to build a fixed-output derivation, which Nix runs with the daemon's network: it can
reach cloud metadata, private ranges and host services, and its output or error message can
come back in the check log. This is accepted for now. To close it, filter the egress of the
Nix build users on the host (for example an nftables rule on `meta skgid nixbld` dropping
the same ranges), keep the daemon's build sandbox on (the default), and never list the
server's user in `trusted-users`.

| Key | Default | Meaning |
| --- | --- | --- |
| `network_allow` | `[]` | IPv4 prefixes (`a.b.c.d/n`, or a bare address for `/32`) reachable despite the list above, e.g. an internal binary cache. |
| `network_deny` | `[]` | Additional IPv4 prefixes to make unreachable. |
| `helper_path` | next to the server binary, else `PATH` | Location of `ekaci-sandbox-helper`, used by every sandbox. |

The longest matching prefix wins; on an exact tie the `network_allow` entry wins. This
section is server-only: repositories cannot change it.

### `[checks]`

Limits for check commands from `.ekaci/config.json`. A check runs in the same sandbox as
evaluation (bubblewrap + landlock), with the checkout read-write, its `.git` read-only and
`/nix/store` read-only, and exactly the environment of its dev shell — nothing from the
server. Capturing that environment (`nix develop` / `nix-shell`) evaluates untrusted Nix,
so it runs in the sandbox as well, with a filtered network and the `[eval]` limits.

| Key | Default | Meaning |
| --- | --- | --- |
| `timeout_secs` | `1800` | Wall-clock limit per check command (10–86400). The whole sandbox is killed on expiry and the check fails. |
| `memory_limit_mb` | `8192` | `RLIMIT_AS` for each process of a check (≥ 1024). |

Both limits apply per process (`RLIMIT_AS`); a check that forks many processes can use more
memory in total. Run the server under a systemd `MemoryMax=` to cap the whole service.


### `[[github_apps]]`

| Key | Required | Meaning |
| --- | --- | --- |
| `id` | yes | Identifier for logs and permission lookups. |
| `credentials` | yes | A credential source (below) that yields `GITHUB_APP_ID` and `GITHUB_APP_PRIVATE_KEY`. |
| `permissions` | no | Repository/branch restrictions (below). |

At least one entry is needed: PRs and merge groups are only processed when the app owning
the event's installation allows the repository and base branch. Several entries may be
configured: each repository is served by the first app (in file order) that is installed on
its owner and permitted for it. See
[Using Multiple GitHub Apps](./github-app-setup.md#using-multiple-github-apps).

### `[[caches]]`

| Key | Required | Meaning |
| --- | --- | --- |
| `id` | yes | Referenced from a job's `caches` list in `.ekaci/config.json`. |
| `cache_type` | yes | `nix-copy`, `cachix` or `attic`. |
| `destination` | yes | `s3://`, `https://`, `http://`, `ssh://` or `ssh-ng://` URL; a bare cache name only for `cachix`. |
| `credentials` | yes | A credential source (below); its values are passed to the push command as environment variables. |
| `permissions` | no | Repository/branch restrictions (below). |

See [Configuring Caches](./configure-caches.md).

### `[[gitea_instances]]` / `[[gitlab_instances]]` (experimental)

| Key | Meaning |
| --- | --- |
| `domain` | Host name without scheme, e.g. `gitea.example.com`. |
| `token` | API token (required in the file). |

Alternatively, set `GITEA_TOKEN` + `GITEA_DOMAIN` or `GITLAB_TOKEN` + `GITLAB_DOMAIN` to add a
single instance. Webhooks (`/gitea/webhook`, `/gitlab/webhook`) are accepted and pull/merge
requests are recorded, but no builds, statuses or change summaries are produced yet.

### `[channels.<key>]`

Release channels: when every `required` job succeeds at a commit pushed to `tracking_branch`,
fast-forward `target_branch` to it. GitHub only. The GitHub App needs Contents write access
and the Push event.

| Key | Default | Meaning |
| --- | --- | --- |
| `forge` | (required) | `"github"`. |
| `owner`, `repo` | (required) | Repository. |
| `name` | (required) | Channel name, shown as the `release/<name>` check run; no `/`. |
| `tracking_branch` | (required) | Branch to watch. |
| `target_branch` | (required) | Branch to fast-forward; must differ from `tracking_branch` and must not be another channel's tracking branch. |
| `required` | `[]` | Job names that must succeed. |
| `packages` | `[]` | Job names that must finish (any outcome) before promotion. |
| `dry_run` | `false` | Log the promotion instead of pushing. |

```toml
[channels.unstable]
forge = "github"
owner = "myorg"
repo = "packages"
name = "unstable"
tracking_branch = "master"
target_branch = "nixpkgs-unstable"
required = ["coreutils", "bash"]
```

### `[search_index]`

Generates `search.db.zst` (SQLite FTS5: packages and files) after a channel promotion.

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | Set `false` to keep the section but disable generation. |
| `destination` | (required) | `s3://bucket/prefix` (uploaded with `aws s3 cp`) or a local directory. |
| `public_url` | none | Base URL where the files are served; advertised by `GET /v1/search-index`. |
| `credentials` | `"none"` | Credential source for the upload. |
| `channels` | `[]` | Channel IDs (`github/<owner>/<repo>/<name>`) to index; empty means all. |

The `options` table in the database is *planned* and currently always empty.

### `[[models]]`

AI models that skill gates in `.ekaci/config.json` refer to by `id`. Keys stay server-side.

| Key | Default | Meaning |
| --- | --- | --- |
| `id` | (required) | Referenced by skills. |
| `provider` | (required) | `anthropic`, `openai` or `openai_compatible`. |
| `model` | (required) | Model name sent to the provider. |
| `default` | `false` | Default model for skills that omit `model` (else the first entry). |
| `base_url` | none | Required for `openai_compatible`. |
| `credentials` | `"none"` | Credential source; its first value is used as the API key, so use one with a single value, e.g. `{ env = { vars = ["ANTHROPIC_API_KEY"] } }`. |
| `max_tokens` | provider default | Response token limit. |
| `temperature` | `0.0` | Between 0.0 and 2.0. |

### `[metrics]`

Access to the Prometheus endpoint `/v1/metrics`. An admin web-UI login is always accepted;
these keys add access for scrapers. See [Monitoring](monitoring.md).

| Key | Env override | Default | Meaning |
| --- | --- | --- | --- |
| `token_file` | `EKACI_METRICS_TOKEN` (the token itself) | unset | File holding a static bearer token for scrapers. The env variable wins, then `token_file`, then `token`. |
| `token` | | unset | Inline token. Prefer `token_file` so it stays out of the config. |
| `public` | | `false` | Serve metrics without authentication. Only for listeners unreachable from untrusted networks. |

### `[mcp]`

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | When the section is present and enabled, serve the MCP endpoint at `/v1/mcp`. |

The MCP endpoint has no authentication and exposes build logs and PR state. Do not expose it
on a public address.

### `[grpc]` (experimental)

Serves the gRPC builder protocol (`backend/proto/ekaci/v1/builder.proto`) so remote
builder agents can register themselves. Absent by default: no gRPC server is started.

```toml
[grpc]
listen = "0.0.0.0:50051"
token_file = "/run/credentials/eka-ci.service/grpc-token"
```

| Key | Default | Meaning |
| --- | --- | --- |
| `listen` | (required) | Socket address to listen on. |
| `token_file` | none | File with the shared token builders send on `Join` as `authorization: Bearer <token>`. `EKACI_GRPC_TOKEN` overrides it. Required unless `listen` is a loopback address. |
| `enabled` | `true` | Set `false` to keep the section but not serve it. |

**Registration only.** A builder calls `Join` (authenticated with the token) and gets a
session token, then calls `OpenTunnel` with `x-ekaci-session: <session token>` metadata
and keeps the stream open; it stays registered until the stream closes. Sessions that
never open a tunnel expire after 5 minutes. EkaCI does not yet send `BuildTask`s over
the tunnel, `BuildReport`s are logged and ignored, and `StreamLog` returns
`UNIMPLEMENTED`. All builds still go through `nix-build` and the Nix remote builders.
The server uses plain HTTP/2 (no TLS); put it behind a TLS-terminating proxy or a private
network if builders connect over untrusted links.

## Credentials

Every `credentials` key (GitHub Apps, caches, search index, models) takes one credential
source. Variants with fields are one-key tables; `instance-metadata` and `none` are plain
strings:

```toml
# Pick one per entry:
credentials = { env = { vars = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"] } }
credentials = { file = { path = "/etc/eka-ci/creds.json" } }          # JSON object or KEY=VALUE lines
credentials = { aws-profile = { profile = "production" } }           # ~/.aws/credentials
credentials = { cachix-token = { env_var = "CACHIX_AUTH_TOKEN" } }
credentials = { aws-secrets-manager = { secret_name = "eka-ci/s3", region = "us-east-1" } }
credentials = { systemd-credential = { name = "github-app" } }        # $CREDENTIALS_DIRECTORY/<name>
credentials = { github-app-key-file = { app_id_env = "GITHUB_APP_ID", key_file = "/etc/eka-ci/app.pem" } }
credentials = "instance-metadata"                                    # AWS EC2 instance role only
credentials = "none"

[caches.credentials.vault]   # or [github_apps.credentials.vault]
address     = "https://vault.example.com:8200"
secret_path = "eka-ci/s3-cache"   # relative to the KV v2 mount
mount       = "secret"            # optional, default "secret"
token_env   = "VAULT_TOKEN"       # optional, default VAULT_TOKEN
namespace   = "prod"              # optional
```

Vault reads use the KV v2 engine at `mount` (default `secret`), so `secret_path` is the path
inside that mount and must not start with `secret/` or `secret/data/`. Details for each source are in
[GitHub App Setup](./github-app-setup.md) and [Configuring Caches](./configure-caches.md).
OAuth settings are plain strings, not credential sources.

## Permissions

Both `[[github_apps]]` and `[[caches]]` accept a `permissions` table:

```toml
[caches.permissions]
allow_all        = false
allowed_repos    = ["myorg/*"]
allowed_branches = ["main", "release/*"]
```

- `allow_all = true` ignores both lists. It is the default when the `permissions` table is
  present; without the table, empty lists also mean no restriction.
- `allowed_repos` matches `owner/repo`; `allowed_branches` matches branch names. An empty list
  means no restriction on that dimension.
- Patterns: an exact name, `*` (everything), `prefix/*` or `*/suffix`. The slash is part of the
  match: `release/*` matches `release/1.0` but not `releasefoo`, and `myorg/*` does not match
  `myorg-other/repo`. Other wildcard positions are not supported: `myorg/prod-*` is compared literally.
- For GitHub Apps, the branch is the PR's base branch (or the merge group's base).
- For caches, a finished build is pushed if **any** evaluation that references the derivation
  is allowed. Evaluations of a push to a tracked branch and of a PR's base branch record that
  branch; a PR head evaluation has no branch. So with `allowed_branches` set, derivations that
  only appear in PR heads are not pushed. With `allowed_branches` empty, PR builds are pushed
  (subject to `allowed_repos`).

## Environment variables

| Variable | Effect |
| --- | --- |
| `EKA_CI_CONFIG_FILE` | Config file path (`--config-file` wins). |
| `EKA_CI_<KEY>` | Overrides a config key, e.g. `EKA_CI_REQUIRE_APPROVAL=false`; use `__` for nesting (`EKA_CI_WEB__PORT=8080`). |
| `GITHUB_WEBHOOK_SECRET` | `[security] webhook_secret`. |
| `EKACI_ALLOW_INSECURE_WEBHOOKS` | `[security] allow_insecure_webhooks` (`1`/`true`/`yes`/`on`). |
| `EKACI_ALLOW_PRIVATE_CACHE_HOSTS` | `[security] allow_private_cache_hosts`. |
| `EKACI_WEB_ALLOWED_ORIGINS` | Comma-separated `[web] allowed_origins`. |
| `EKACI_METRICS_TOKEN` | Static bearer token for `/v1/metrics` (`[metrics]`). |
| `GITHUB_OAUTH_CLIENT_ID`, `GITHUB_OAUTH_CLIENT_SECRET`, `GITHUB_OAUTH_REDIRECT_URL` | `[oauth]` values. |
| `JWT_SECRET` | `[oauth] jwt_secret`. |
| `GITEA_TOKEN` + `GITEA_DOMAIN`, `GITLAB_TOKEN` + `GITLAB_DOMAIN` | Add one Gitea/GitLab instance (experimental). |
| `GITHUB_APP_ID` + `GITHUB_APP_PRIVATE_KEY` or `GITHUB_APP_PRIVATE_KEY_FILE` | Deprecated fallback used only when no `[[github_apps]]` is configured. Without an app entry no PR is processed, so prefer `[[github_apps]]` with an `env` credential source. |
| `RUST_LOG` | Log filter, e.g. `info` or `eka_ci_server=debug,info`. |

Credential sources may read further variables (`VAULT_TOKEN`, AWS variables, ...).

## Command-line flags

Flags override the config file.

| Flag | Meaning |
| --- | --- |
| `--config-file <path>` | Config file. |
| `-p, --port <port>` | `[web] port`. |
| `-a, --addr <ipv4>` | `[web] address`. |
| `-s, --socket <path>` | `[unix] socket_path`. |
| `-d, --db-path <path>` | `db_path`. |
| `-l, --logs-dir <path>` | `logs_dir`. |
| `--static-dir <path>` | `[web] static_dir`. |
| `--require-approval <true\|false>` | `require_approval`. |
| `--merge-queue-require-approval <true\|false>` | `merge_queue_require_approval`. |
