# Security Policy

EkaCI runs untrusted code from pull requests and holds forge, cache and
cloud credentials, so we take security reports seriously.

## Supported versions

EkaCI is pre-1.0. Only the latest release and the `master` branch receive
security fixes.

## Reporting a vulnerability

Please **do not open a public issue** for security problems.

Report vulnerabilities privately by email to
<jonringer117@gmail.com> with "EkaCI security" in the subject. Include:

- the affected version or commit,
- a description of the issue and its impact,
- steps to reproduce or a proof of concept, if you have one.

You should receive an acknowledgement within a week. We will keep you
informed while a fix is prepared and credit you in the release notes
unless you prefer otherwise.

## Scope

Examples of issues we especially want to hear about:

- escaping the evaluation/check sandbox (bubblewrap, landlock, pasta),
- leaking server credentials to repository configs, hooks or build logs,
- bypassing webhook signature verification or PR approval
  (`require_approval`),
- bypassing cache or GitHub App permission checks (`allowed_repos`,
  `allowed_branches`),
- authentication or authorization flaws in the web UI and HTTP API.

## Hardening recommendations

- Always configure a webhook secret (`GITHUB_WEBHOOK_SECRET`); never set
  `allow_insecure_webhooks` in production.
- Keep `require_approval = true` (the default) and declare `[[admins]]`.
- Restrict binary-cache pushes with `allowed_repos` and `allowed_branches`.
- Deploy with the NixOS module, which applies systemd hardening.
