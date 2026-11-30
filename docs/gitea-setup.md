# Gitea Setup Guide (Experimental)

> **Experimental.** Gitea support is not functional end to end yet. Eka CI accepts and
> verifies Gitea webhooks and records pull requests, but it does **not** evaluate or build
> pull requests, and it reports no commit statuses, check runs or change summaries to
> Gitea. Because nothing is built, `@eka-ci merge` requests are recorded but never
> complete. Release-channel promotion is GitHub-only. Use [GitHub](github-app-setup.md)
> for production CI.

This page describes the configuration that exists today, so you can wire up a Gitea
instance ahead of full support.

## What works today

| Area | Status |
|---|---|
| Webhook endpoint `/gitea/webhook` with `X-Gitea-Signature` (HMAC-SHA256) verification | Works |
| Pull request events: the PR is stored | Works |
| Issue comment events: `@eka-ci merge [method\|cancel]` is parsed and queued | Works, but no merge can complete |
| Pull request review events | Ignored |
| Evaluating and building pull requests | Not implemented |
| Commit statuses, check runs, change-summary comments | Not implemented |
| Release channels | GitHub only |

## Step 1: Create an access token

In Gitea, go to **Settings → Applications → Generate New Token**. Give the token read and
write access to repositories and issues, and read access to users. Copy it; Gitea shows
it only once.

## Step 2: Configure the Eka CI server

Add the instance to `ekaci.toml`:

```toml
[[gitea_instances]]
domain = "gitea.example.com"   # without protocol
token = "a1b2c3d4e5f6..."
```

`token` is required for every `[[gitea_instances]]` entry. Repeat the block for more
instances.

To keep the token out of the config file for a single instance, omit
`[[gitea_instances]]` and set **both** environment variables instead:

```bash
GITEA_TOKEN=a1b2c3d4e5f6...
GITEA_DOMAIN=gitea.example.com
```

With the NixOS module, put those two lines in the file named by
`services.eka-ci.environmentFile` and leave `settings.gitea_instances` empty. Setting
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

In your repository, go to **Settings → Webhooks → Add Webhook → Gitea**:

- **Target URL**: `https://your-ekaci-server.example/gitea/webhook`
- **HTTP Method**: `POST`, **Content Type**: `application/json`
- **Secret**: the secret from above
- **Trigger On**: Push, Pull Request, Issue Comment

Use **Test Delivery** to check it:

- **204**: accepted
- **401**: missing or invalid signature
- **503**: the server has no webhook secret configured
- **400**: missing `X-Gitea-Event` header or invalid JSON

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

The file is not yet acted on for Gitea pull requests.

## Comment commands

The comment syntax matches [GitHub](pr-commands.md), with two differences: on Gitea the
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
journalctl -u eka-ci -f | grep -i gitea
```

Check that the token works:

```bash
curl -H "Authorization: token $GITEA_TOKEN" "https://gitea.example.com/api/v1/user"
```

## Support

- Open an issue: https://github.com/ekala-project/eka-ci/issues
