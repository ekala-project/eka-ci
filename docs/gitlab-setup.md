# GitLab Setup Guide (Experimental)

> **Experimental.** GitLab support is not functional end to end yet. Eka CI accepts and
> verifies GitLab webhooks and records merge requests, but it does **not** evaluate or
> build merge requests, and it reports no commit statuses or change summaries to GitLab.
> Because nothing is built, `@eka-ci merge` requests are recorded but never complete.
> Release-channel promotion is GitHub-only. Use [GitHub](github-app-setup.md) for
> production CI.

This page describes the configuration that exists today, so you can wire up a GitLab
instance ahead of full support.

## What works today

| Area | Status |
|---|---|
| Webhook endpoint `/gitlab/webhook` with `X-Gitlab-Token` verification | Works |
| Merge request events: the MR is stored | Works |
| Note (comment) events: `@eka-ci merge [method\|cancel]` is parsed and queued | Works, but no merge can complete |
| Evaluating and building merge requests | Not implemented |
| Commit statuses, change-summary comments | Not implemented |
| Release channels | GitHub only |

## Step 1: Create an access token

In your GitLab project, go to **Settings → Access Tokens** and create a project access
token with the `api` scope and at least the `Developer` role. Copy it; GitLab shows it
only once.

## Step 2: Configure the Eka CI server

Add the instance to `ekaci.toml`:

```toml
[[gitlab_instances]]
domain = "gitlab.com"   # or your self-hosted domain, without protocol
token = "glpat-xxxxxxxxxxxxxxxx"
```

`token` is required for every `[[gitlab_instances]]` entry. Repeat the block for more
instances.

To keep the token out of the config file for a single instance, omit
`[[gitlab_instances]]` and set **both** environment variables instead:

```bash
GITLAB_TOKEN=glpat-xxxxxxxxxxxxxxxx
GITLAB_DOMAIN=gitlab.com
```

With the NixOS module, put those two lines in the file named by
`services.eka-ci.environmentFile` and leave `settings.gitlab_instances` empty. Setting
`token` in Nix puts it in the world-readable Nix store.

## Step 3: Configure the webhook

Eka CI uses one webhook secret for all forges. Generate one:

```bash
openssl rand -hex 32
```

Give it to the server through the `GITHUB_WEBHOOK_SECRET` environment variable, or in
`ekaci.toml`:

```toml
[security]
webhook_secret = "your-generated-secret"
```

The server refuses to start without a webhook secret unless
`allow_insecure_webhooks = true`.

In GitLab, go to **Settings → Webhooks → Add new webhook**:

- **URL**: `https://your-ekaci-server.example/gitlab/webhook`
- **Secret token**: the secret from above
- **Trigger**: Push events, Merge request events, Comments
- **SSL verification**: enabled

Use **Test → Push events** to check delivery:

- **204**: accepted
- **401**: missing or wrong secret token
- **503**: the server has no webhook secret configured
- **400**: missing `X-Gitlab-Event` header or invalid JSON

## Step 4: Repository configuration

Repositories use the same `.ekaci/config.json` as on GitHub; see
[Repository Configuration](repository-configuration.md). For example:

```json
{
  "jobs": {
    "default": {
      "file": "/ci.nix"
    }
  },
  "package_change_summary": {
    "max_packages_listed": 50
  }
}
```

The file is not yet acted on for GitLab merge requests.

## Comment commands

The comment syntax matches [GitHub](pr-commands.md), with two differences: on GitLab the
comment must **start** with the command, and matching is case-sensitive (lowercase).

```
@eka-ci merge
@eka-ci merge squash
@eka-ci merge cancel
```

`merge`, `squash` and `rebase` are accepted methods. There are no `retry`, `cancel`
(build) or `status` commands.

## Troubleshooting

Check the server logs for webhook handling:

```bash
journalctl -u eka-ci -f | grep -i gitlab
```

Check that the token works:

```bash
curl --header "PRIVATE-TOKEN: $GITLAB_TOKEN" "https://gitlab.com/api/v4/user"
```

## Support

- Open an issue: https://github.com/ekala-project/eka-ci/issues
