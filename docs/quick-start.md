# Quick Start

This page walks through the minimum set of steps required to get Eka CI watching a single
repository. For deeper detail on each step, follow the linked pages.

## Prerequisites

- Nix package manager installed (with flakes enabled)
- A GitHub organization or account with admin access
- A publicly reachable HTTPS endpoint for receiving webhooks

## 1. Create a GitHub App

Eka CI authenticates to GitHub as a GitHub App. Create one at
`https://github.com/organizations/YOUR_ORG/settings/apps` with:

- **Webhook URL**: `https://your-server.example.com/github/webhook`
- **Webhook secret**: a random string (`openssl rand -hex 32`); the server needs the same value
- **Repository permissions**: Checks (read & write), Contents (read & write), Issues (read &
  write), Pull requests (read & write), Metadata (read)
- **Events**: Pull request, Pull request review, Issue comment, Merge group, Workflow run,
  Installation, Installation repositories, Push

Note the App ID and generate a private key. The full walkthrough, including why each
permission is needed and every credential source, lives in
[GitHub App Setup](./github-app-setup.md).

## 2. Configure the server

Store the App credentials in a JSON file readable only by the server user:

```bash
sudo install -d -m 700 /etc/eka-ci
jq -n --arg id 123456 --rawfile key your-app.private-key.pem \
  '{GITHUB_APP_ID: $id, GITHUB_APP_PRIVATE_KEY: $key}' \
  | sudo tee /etc/eka-ci/github-app.json > /dev/null
sudo chmod 600 /etc/eka-ci/github-app.json
```

Create `~/.config/ekaci/ekaci.toml`:

```toml
# PR builds need an approved author by default (require_approval = true).
# Admins are always approved and can approve others from the web UI.
[[admins]]
username = "octocat"
github_id = 583231   # gh api users/octocat -q .id

[[github_apps]]
id = "main"
credentials = { file = { path = "/etc/eka-ci/github-app.json" } }

# Optional: push successful builds to a binary cache
[[caches]]
id = "production-s3"
cache_type = "nix-copy"
destination = "s3://my-bucket/nix-cache?region=us-east-1"
credentials = { env = { vars = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"] } }

[caches.permissions]
allow_all = false
allowed_repos = ["myorg/*"]
allowed_branches = ["main", "release/*"]
```

See [Server Configuration](./server-configuration.md) and
[Configuring Caches](./configure-caches.md) for the full set of options.

## 3. Configure the repository

Add `.ekaci/config.json` at the root of any repository you want Eka CI to build:

```json
{
  "jobs": {
    "my-package": {
      "file": "default.nix",
      "allow_eval_failures": true,
      "caches": ["production-s3"]
    }
  },
  "checks": {
    "nixfmt": {
      "shell": "formatting",
      "command": "nixfmt --check **/*.nix",
      "allow_network": false
    }
  }
}
```

See [Repository Configuration](./repository-configuration.md) for the full schema.

## 4. Run the server

The server refuses to start without the webhook secret from step 1:

```bash
nix build
export GITHUB_WEBHOOK_SECRET=the-secret-from-step-1
./result/bin/eka_ci_server
```

It listens on `127.0.0.1:3030`. Put a TLS reverse proxy in front of it so GitHub can reach
`/github/webhook`. For a long-running deployment, use the [NixOS module](./nixos-module.md)
or the systemd unit in [Installation](./installation.md).

## 5. Open a pull request

Once the server is running and the GitHub App is installed on a repository, a pull request
from an approved author (an admin, or a user an admin approved) will trigger:

1. An evaluation of the repository against the PR head and base.
2. A diff of derivations and a queued build for the changes.
3. One or more check runs reporting build status.
4. A `EkaCI: Change Summary` check posting a per-PR summary of changed packages and rebuild
   impact (see [Change Summaries](./change-summaries.md)).

To build every PR regardless of author, set `require_approval = false` (not recommended for
public repositories).

From there, reviewers can merge through the GitHub UI or by commenting `@eka-ci merge` —
see [PR Comment Commands](./pr-commands.md).
