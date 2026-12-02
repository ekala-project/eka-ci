# Gitea Setup Guide (Experimental)

> **Experimental.** Eka CI evaluates and builds Gitea pull requests and reports the results
> as commit statuses, but several features are still GitHub-only: change-summary
> comments, check runs, custom checks, AI review skills, per-package statuses, the eval
> reconciler, release-channel promotion and approval-based auto-merge. While
> `require_approval` is enabled (the default), PRs from forks are not built. Use [GitHub](github-app-setup.md) for production CI.

This page describes how to wire up a Gitea instance and what works today.

## What works today

| Area | Status |
|---|---|
| Webhook endpoint `/gitea/webhook` with `X-Gitea-Signature` (HMAC-SHA256) verification | Works |
| Pull request events: the PR is stored | Works |
| Issue comment events: `@eka-ci merge [method\|cancel]` merges once the PR head built | Works |
| Pull request review events | Ignored |
| Evaluating and building pull requests | Works (fork PRs are skipped while `require_approval` is on) |
| Commit statuses (`ekaci/configure`, `ekaci/eval/{job}`, `ekaci/build/{job}`) | Works |
| Check runs (Gitea has no check-runs API), change-summary comments | Not implemented |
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

Only pull requests of configured instances are built: a hook whose repository URL names
another host is ignored. Repositories are cloned anonymously over HTTPS, so the target
repository (and the source repository of a fork PR) must be publicly readable.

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

## Pull request evaluation

Eka CI evaluates the PR head on these pull request actions:

- **opened** - start CI for a new PR
- **synchronized** - rebuild when commits are added
- **reopened** - restart CI when the PR is reopened

## Commit statuses

Gitea has no check-runs API, so Eka CI always uses the commit status API. Eka CI posts these statuses on the head commit:

| Context | Meaning |
|---------|---------|
| `ekaci/configure` | `.ekaci/config.json` was read |
| `ekaci/eval/{job}` | the job evaluated without errors |
| `ekaci/build/{job}` | every new or changed package of the job built |

`ekaci/build/{job}` stays pending while builds run and turns to success or failure once
every build of the job concluded. Require the contexts you care about in your branch
protection settings.

## Comment commands

The comment syntax matches [GitHub](pr-commands.md); every forge uses the same parser,
so the mention may start any line of the comment and matching is case-insensitive.

```
@eka-ci merge
@eka-ci merge squash
@eka-ci merge cancel
```

`merge`, `squash` and `rebase` are accepted methods. There are no `retry`, `cancel`
(build) or `status` commands.

`@eka-ci merge` is accepted from users with write access to the repository, or from a
maintainer of every changed package. It is pinned to the PR head at the time of the
comment (a later push cancels it) and merges once every `ekaci/build/{job}` status of
that head succeeded, and is refused if the PR head moved after its builds passed. PRs
that change no package are not merged. Approval-based auto-merge (merging once package
maintainers approve) cannot be enabled for Gitea yet.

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
