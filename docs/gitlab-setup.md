# GitLab Setup Guide (Experimental)

> **Experimental.** Eka CI evaluates and builds GitLab merge requests and reports the results
> as commit statuses, but several features are still GitHub-only: change-summary
> comments, custom checks, AI review skills, per-package statuses, the eval
> reconciler, release-channel promotion and approval-based auto-merge. While
> `require_approval` is enabled (the default), MRs from forks are not built. Use [GitHub](github-app-setup.md) for production CI.

This page describes how to wire up a GitLab instance and what works today.

## What works today

| Area | Status |
|---|---|
| Webhook endpoint `/gitlab/webhook` with `X-Gitlab-Token` verification | Works |
| Merge request events: the MR is stored | Works |
| Note (comment) events: `@eka-ci merge [method\|cancel]` merges once the MR head built | Works |
| Evaluating and building merge requests | Works (fork MRs are skipped while `require_approval` is on) |
| Commit statuses (`ekaci/configure`, `ekaci/eval/{job}`, `ekaci/build/{job}`) | Works |
| Change-summary comments | Not implemented |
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

Only merge requests of configured instances are built: a hook whose project URL names
another host is ignored. Repositories are cloned anonymously over HTTPS, so the target
project (and the source project of a fork MR) must be publicly readable.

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

## Merge request evaluation

Eka CI evaluates the MR head on these merge request actions:

- **open** - start CI for a new MR
- **update** with new commits (the hook carries `oldrev`) - rebuild
- **reopen** - restart CI when the MR is reopened

Other updates (title, labels, approvals) do not re-evaluate.

## Commit statuses

Eka CI posts these statuses on the head commit:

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

`@eka-ci merge` is accepted from users with at least the Developer role, or from a
maintainer of every changed package. It is pinned to the MR head at the time of the
comment (a later push cancels it) and merges once every `ekaci/build/{job}` status of
that head succeeded. MRs that change no package are not merged. GitLab has no per-merge
method choice: `squash` squashes the MR's commits (if the project allows squashing),
while `merge` and `rebase` merge with the project's configured merge method. The merge
is refused if the MR head moved after its builds passed. Approval-based auto-merge (merging once package maintainers approve) cannot be
enabled for GitLab yet.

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
