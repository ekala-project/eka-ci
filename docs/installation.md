# Installation

Eka CI is distributed as a Nix flake. The build produces three binaries:

- `eka_ci_server` — the CI server daemon.
- `ekaci` — a CLI client that talks to the server over its Unix socket and HTTP API.
- `ekaci-sandbox-helper` — used internally by the server's evaluation and check sandbox.

On NixOS, prefer the [NixOS module](./nixos-module.md), which handles the user, state
directories, secrets and the systemd hardening the sandbox needs.

## Build from source

```bash
git clone https://github.com/ekala-project/eka-ci.git
cd eka-ci
nix build
./result/bin/eka_ci_server --help
```

The flake exposes the standard `packages.default` attribute, so it can also be consumed from
another flake:

```nix
{
  inputs.eka-ci.url = "github:ekala-project/eka-ci";

  outputs = { self, nixpkgs, eka-ci, ... }: {
    # ...
    nixosConfigurations.example = nixpkgs.lib.nixosSystem {
      modules = [
        ({ pkgs, ... }: {
          environment.systemPackages = [ eka-ci.packages.${pkgs.system}.default ];
        })
      ];
    };
  };
}
```

## Run as a systemd service

On other distributions, a minimal unit file. The server refuses to start without a webhook
secret, and the evaluation sandbox needs unprivileged user namespaces, so do not add
`RestrictNamespaces=true` (see the `[eval]` requirements in
[Server Configuration](./server-configuration.md#eval)).

```ini
[Unit]
Description=eka-ci server
After=network.target

[Service]
Type=simple
ExecStart=/path/to/result/bin/eka_ci_server --config-file /etc/eka-ci/ekaci.toml
Restart=on-failure
User=eka-ci
StateDirectory=eka-ci
RuntimeDirectory=eka-ci
Environment="HOME=/var/lib/eka-ci"
Environment="RUST_LOG=info"
# Must contain GITHUB_WEBHOOK_SECRET=..., plus JWT_SECRET=... and any
# variables your credential sources read (e.g. VAULT_TOKEN, AWS keys).
EnvironmentFile=/etc/eka-ci/secrets.env

[Install]
WantedBy=multi-user.target
```

`/etc/eka-ci/ekaci.toml` needs at least an admin and a GitHub App (see
[Quick Start](./quick-start.md#2-configure-the-server)):

```toml
db_path  = "/var/lib/eka-ci/sqlite.db"
logs_dir = "/var/lib/eka-ci/build-logs"

[[admins]]
username = "octocat"
github_id = 583231

[[github_apps]]
id = "main"
credentials = { file = { path = "/etc/eka-ci/github-app.json" } }

[unix]
socket_path = "/run/eka-ci/ekaci.socket"
```

To keep secrets out of the environment, load them with `LoadCredential=` and the
`systemd-credential` credential source documented in
[GitHub App Setup](./github-app-setup.md).

## State directories

By default the server stores state under XDG paths (resolved for the service user), which
can be overridden in `ekaci.toml` or on the command line:

| Purpose | Default | Setting | Flag |
|---|---|---|---|
| SQLite database | `$XDG_DATA_HOME/ekaci/sqlite.db` (`~/.local/share/ekaci/sqlite.db`) | `db_path` | `--db-path` |
| Build logs | `$XDG_DATA_HOME/ekaci/build-logs` | `logs_dir` | `--logs-dir` |
| Unix socket | `$XDG_RUNTIME_DIR/ekaci/ekaci.socket` | `[unix] socket_path` | `--socket` |
| Web UI files | `$XDG_DATA_HOME/ekaci/static` | `[web] static_dir` | `--static-dir` |

The package ships the web UI in `share/eka-ci/static`; point `static_dir` there
(`/path/to/result/share/eka-ci/static`) to serve it. The NixOS module does this by default.

## Verify the install

Ask the server for its status over the socket (as the service user or root):

```bash
sudo ekaci --socket /run/eka-ci/ekaci.socket info
```

Then check that the web server answers and that the webhook endpoint is reachable through
your reverse proxy. GitHub's "Recent Deliveries" tab on the App shows whether webhooks
arrive. Prometheus metrics are served at `/v1/metrics`, which requires an admin login (see
[Monitoring & Metrics](./monitoring.md)).

If both succeed, continue to [GitHub App Setup](./github-app-setup.md).
