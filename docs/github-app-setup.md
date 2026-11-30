# GitHub App Setup and Configuration Guide

Complete guide for creating, configuring, and securing GitHub Apps for eka-ci.

## Table of Contents

- [Introduction](#introduction)
  - [What is a GitHub App?](#what-is-a-github-app)
  - [Why GitHub Apps?](#why-github-apps)
  - [Prerequisites](#prerequisites)
- [Part 1: Creating the GitHub App](#part-1-creating-the-github-app)
  - [Step 1: Navigate to GitHub App Settings](#step-1-navigate-to-github-app-settings)
  - [Step 2: Configure Basic Information](#step-2-configure-basic-information)
  - [Step 3: Configure Webhook Settings](#step-3-configure-webhook-settings)
  - [Step 4: Configure Permissions](#step-4-configure-permissions)
  - [Step 5: Subscribe to Events](#step-5-subscribe-to-events)
  - [Step 6: Installation Scope](#step-6-installation-scope)
  - [Step 7: Create the App](#step-7-create-the-app)
- [Part 2: Obtaining Credentials](#part-2-obtaining-credentials)
  - [App ID](#app-id)
  - [Private Key](#private-key)
- [Part 3: Securing Your Credentials](#part-3-securing-your-credentials)
  - [Development: Environment Variables](#development-environment-variables)
  - [Production Option 1: File-Based with Restricted Permissions](#production-option-1-file-based-with-restricted-permissions)
  - [Production Option 2: GitHub App Key File](#production-option-2-github-app-key-file)
  - [Production Option 3: HashiCorp Vault (Recommended)](#production-option-3-hashicorp-vault-recommended)
  - [Production Option 4: AWS Secrets Manager](#production-option-4-aws-secrets-manager)
  - [Production Option 5: systemd Credentials](#production-option-5-systemd-credentials)
  - [Sources that don't work for GitHub Apps](#sources-that-dont-work-for-github-apps)
- [Part 4: Installing the GitHub App](#part-4-installing-the-github-app)
  - [Step 1: Install on Your Organization](#step-1-install-on-your-organization)
  - [Step 2: Verify Installation](#step-2-verify-installation)
- [Part 5: Configuring eka-ci Server](#part-5-configuring-eka-ci-server)
  - [Basic Configuration](#basic-configuration)
  - [Permission Controls](#permission-controls)
  - [Complete Configuration Examples](#complete-configuration-examples)
- [Part 6: Testing the Setup](#part-6-testing-the-setup)
  - [Test 1: Check Server Startup](#test-1-check-server-startup)
  - [Test 2: Create a Test Pull Request](#test-2-create-a-test-pull-request)
  - [Test 3: Verify Webhook Delivery](#test-3-verify-webhook-delivery)
- [Security Best Practices](#security-best-practices)
  - [Protect Your Private Key](#protect-your-private-key)
  - [Rotate Credentials Regularly](#rotate-credentials-regularly)
  - [Use Webhook Secrets](#use-webhook-secrets)
  - [Principle of Least Privilege](#principle-of-least-privilege)
  - [Monitor and Audit](#monitor-and-audit)
  - [Network Security](#network-security)
  - [Secure the Server](#secure-the-server)
- [Troubleshooting](#troubleshooting)
  - [GitHub App Registration Fails](#github-app-registration-fails)
  - [Webhooks Not Received](#webhooks-not-received)
  - [Permission Denied Errors](#permission-denied-errors)
  - [Check Runs Not Appearing](#check-runs-not-appearing)
  - [Private Key Format Errors](#private-key-format-errors)
  - [Vault Connection Fails](#vault-connection-fails)
  - [AWS Secrets Manager Fails](#aws-secrets-manager-fails)
  - [Using Multiple GitHub Apps](#using-multiple-github-apps)
- [Advanced Topics](#advanced-topics)
  - [Approval Workflow Integration](#approval-workflow-integration)
  - [Merge Queue Support](#merge-queue-support)
  - [OAuth Integration (Optional)](#oauth-integration-optional)
  - [Migration from Environment Variables](#migration-from-environment-variables)
- [FAQ](#faq)
- [Related Documentation](#related-documentation)
- [Contributing](#contributing)

---

## Introduction

### What is a GitHub App?

A GitHub App is a first-class integration with GitHub that provides:
- Fine-grained permissions
- Webhook-based event delivery
- Organization-wide installation
- Higher API rate limits
- Better security than personal access tokens

### Why GitHub Apps?

eka-ci uses GitHub Apps because they:

- ✅ **Fine-grained permissions** - Request only the access you need
- ✅ **Organization-wide installation** - One setup for all repositories
- ✅ **Better security** - Credentials can't be used to access user data
- ✅ **Webhook integration** - Automatic notifications for CI events
- ✅ **Rate limit advantages** - Higher API rate limits (5,000 vs 1,000 requests/hour)

### Prerequisites

Before you begin:

1. **Administrative access** to the GitHub organization where you want to install eka-ci
2. **A running eka-ci server** with a publicly accessible URL (for webhooks)
3. **Access to secure credential storage** (Vault, AWS Secrets Manager, or similar for production)

---

## Part 1: Creating the GitHub App

### Step 1: Navigate to GitHub App Settings

1. Go to your organization's settings page:
   ```
   https://github.com/organizations/YOUR_ORG/settings/apps
   ```

   Or for personal accounts:
   ```
   https://github.com/settings/apps
   ```

2. Click **"New GitHub App"**

### Step 2: Configure Basic Information

Fill in the basic app information:

| Field | Value | Notes |
|-------|-------|-------|
| **GitHub App name** | `eka-ci` (or your preferred name) | Must be unique across GitHub |
| **Homepage URL** | `https://your-eka-ci-server.com` | Your eka-ci server's public URL |
| **Description** | `Continuous Integration for Nix projects` | Optional but recommended |
| **Callback URL** | `https://your-eka-ci-server.com/github/auth/callback` | Only needed if you use this App's client ID/secret for web UI login (see [OAuth](#oauth-integration-optional)); otherwise leave empty |
| **Setup URL** | Leave empty | Not used by eka-ci |

### Step 3: Configure Webhook Settings

This is **critical** for eka-ci to receive events:

| Field | Value | Notes |
|-------|-------|-------|
| **Webhook URL** | `https://your-eka-ci-server.com/github/webhook` | Must be publicly accessible |
| **Webhook secret** | Generate a strong secret | **Required**: the server needs the same value |

**Generating a webhook secret:**

```bash
openssl rand -hex 32
```

eka-ci verifies the `X-Hub-Signature-256` HMAC of every delivery and **refuses to start**
without a secret. Give the server the same value through the `GITHUB_WEBHOOK_SECRET`
environment variable (preferred) or `[security] webhook_secret` in `ekaci.toml`. The same
secret is used for GitLab and Gitea webhooks.

**Webhook settings:**
- **Content type:** `application/json`
- **SSL verification:** ✅ Enable SSL verification (required for production)

### Step 4: Configure Permissions

eka-ci requires these **Repository permissions**:

| Permission | Access Level | Purpose |
|------------|--------------|---------|
| **Checks** | Read & Write | Create and update CI check runs, including the change summary |
| **Contents** | Read & Write | Merge PRs (`@eka-ci merge`, auto-merge) and fast-forward release-channel branches. Read-only is enough if you use neither. Cloning is unauthenticated, so private repositories are not supported yet |
| **Issues** | Read & Write | Reply to and react on `@eka-ci` PR comments |
| **Pull requests** | Read & Write | Read PR metadata and merge PRs |
| **Metadata** | Read only | Default permission (automatically included); also used to check a commenter's repository permission |

**Do NOT grant:**
- Administration, Workflows, Secrets or other repository permissions
- Any Organization permissions
- Any Account permissions

### Step 5: Subscribe to Events

Enable these webhook events:

- ✅ **Pull request** - Triggers builds on PR open, update, close
- ✅ **Pull request review** - Re-checks auto-merge eligibility when maintainers approve or dismiss reviews
- ✅ **Issue comment** - `@eka-ci merge` and other PR comment commands ([PR Comment Commands](pr-commands.md))
- ✅ **Workflow run** - Re-queues a PR when its workflow run is approved
- ✅ **Merge group** - For GitHub merge queue support
- ✅ **Installation** - Tracks when app is installed/uninstalled
- ✅ **Installation repositories** - Tracks repository access changes
- ✅ **Push** - Only needed if you use release channels or search indexes (evaluates and promotes pushed commits)

Other events are ignored; leaving them off avoids unnecessary webhook traffic.

### Step 6: Installation Scope

Choose **"Only on this account"** unless you plan to distribute eka-ci as a public service.

### Step 7: Create the App

1. Review your settings
2. Click **"Create GitHub App"**
3. You'll be redirected to your app's settings page

---

## Part 2: Obtaining Credentials

After creating the app, you need two pieces of information:

### App ID

1. On your GitHub App's settings page, find **"App ID"** near the top
2. It's a numeric value like `123456`
3. Save this - you'll need it for eka-ci configuration

### Private Key

1. Scroll down to the **"Private keys"** section
2. Click **"Generate a private key"**
3. A `.pem` file will download automatically
4. **CRITICAL**: Store this file securely - it cannot be recovered if lost!

The downloaded file looks like:

```
your-app-name.YYYY-MM-DD.private-key.pem
```

Contents:
```
-----BEGIN RSA PRIVATE KEY-----
MIIEpAIBAAKCAQEA1234567890abcdefghijklmnopqrstuvwxyz...
...multiple lines of base64-encoded key data...
-----END RSA PRIVATE KEY-----
```

---

## Part 3: Securing Your Credentials

**⚠️ NEVER commit credentials to version control!**

Whatever the source, eka-ci needs two values from it: `GITHUB_APP_ID` and
`GITHUB_APP_PRIVATE_KEY` (the PEM contents). The options below differ only in where those
values live. Remember that TOML inline tables (`{ ... }`) must fit on one line.

### Development: Environment Variables

**Pros:** Simple, quick setup
**Cons:** Not suitable for production, credentials in memory

```bash
export GITHUB_APP_ID=123456
export GITHUB_APP_PRIVATE_KEY="$(cat your-app-name.private-key.pem)"
export GITHUB_WEBHOOK_SECRET=your-webhook-secret
./result/bin/eka_ci_server
```

**eka-ci configuration** (`~/.config/ekaci/ekaci.toml`):
```toml
[[github_apps]]
id = "dev-app"
credentials = { env = { vars = ["GITHUB_APP_ID", "GITHUB_APP_PRIVATE_KEY"] } }
```

The `[[github_apps]]` entry is required even here: without one the server still
authenticates from the environment variables (a deprecated fallback), but no app permission
covers any repository, so every PR is skipped.

⚠️ **Not recommended for production!** Use one of the secure methods below.

### Production Option 1: File-Based with Restricted Permissions

**Pros:** Simple, no external dependencies
**Cons:** Credentials on disk, manual rotation

1. Create a secure directory:
```bash
sudo mkdir -p /etc/eka-ci
sudo chmod 700 /etc/eka-ci
```

2. Create a credentials file (JSON format; `jq` takes care of escaping the key's newlines):
```bash
jq -n --arg id 123456 --rawfile key your-app-name.private-key.pem \
  '{GITHUB_APP_ID: $id, GITHUB_APP_PRIVATE_KEY: $key}' \
  | sudo tee /etc/eka-ci/github-app.json > /dev/null

sudo chmod 600 /etc/eka-ci/github-app.json
sudo chown eka-ci:eka-ci /etc/eka-ci/github-app.json
```

3. Configure eka-ci:
```toml
[[github_apps]]
id = "production"
credentials = { file = { path = "/etc/eka-ci/github-app.json" } }
```

The file must be a JSON object of strings:

```json
{
  "GITHUB_APP_ID": "123456",
  "GITHUB_APP_PRIVATE_KEY": "-----BEGIN RSA PRIVATE KEY-----\n...\n-----END RSA PRIVATE KEY-----\n"
}
```

`KEY=VALUE` files are also accepted, but only one line per value, so they cannot hold a
multi-line PEM key. Use JSON, or Option 2 below.

### Production Option 2: GitHub App Key File

**Pros:** Keeps private key in original PEM format
**Cons:** Credentials on disk

1. Store the private key securely:
```bash
sudo cp your-app-name.private-key.pem /etc/eka-ci/github-app-key.pem
sudo chmod 600 /etc/eka-ci/github-app-key.pem
sudo chown eka-ci:eka-ci /etc/eka-ci/github-app-key.pem
```

2. Configure eka-ci:
```toml
[[github_apps]]
id = "production"

[github_apps.credentials.github-app-key-file]
app_id_env = "GITHUB_APP_ID"
key_file = "/etc/eka-ci/github-app-key.pem"
```

3. Set the App ID in the server's environment:
```bash
export GITHUB_APP_ID=123456
```

### Production Option 3: HashiCorp Vault (Recommended)

**Pros:** Best security, audit logs, automatic rotation
**Cons:** Requires Vault infrastructure

1. Store credentials in Vault (KV v2 engine, mounted at `secret` here):
```bash
vault kv put secret/eka-ci/github-app \
  GITHUB_APP_ID="123456" \
  GITHUB_APP_PRIVATE_KEY=@your-app-name.private-key.pem
```

2. Configure eka-ci (`secret_path` is relative to the KV v2 mount, set with `mount`, default `secret`):
```toml
[[github_apps]]
id = "production"

[github_apps.credentials.vault]
address = "https://vault.example.com:8200"
secret_path = "eka-ci/github-app"
mount = "secret"          # Optional, KV v2 mount, defaults to "secret"
token_env = "VAULT_TOKEN"
namespace = "production"  # Optional, for Vault Enterprise
```

3. Provide the Vault token to the server, e.g. `VAULT_TOKEN=...` in its environment file.

### Production Option 4: AWS Secrets Manager

**Pros:** Managed service, integrates with IAM
**Cons:** AWS-specific, costs money

1. Create secret in AWS Secrets Manager:
```bash
jq -n --arg id 123456 --rawfile key your-app-name.private-key.pem \
  '{GITHUB_APP_ID: $id, GITHUB_APP_PRIVATE_KEY: $key}' > /tmp/github-app.json

aws secretsmanager create-secret \
  --name eka-ci/github-app \
  --description "eka-ci GitHub App credentials" \
  --secret-string file:///tmp/github-app.json

shred -u /tmp/github-app.json
```

2. Configure eka-ci:
```toml
[[github_apps]]
id = "production"

[github_apps.credentials.aws-secrets-manager]
secret_name = "eka-ci/github-app"
region = "us-east-1"  # Optional, defaults to the AWS SDK's region resolution
```

The server authenticates to Secrets Manager with the standard AWS SDK chain (environment,
profile, or an EC2 instance role).

3. Ensure eka-ci has IAM permissions:
```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "secretsmanager:GetSecretValue",
      "Resource": "arn:aws:secretsmanager:us-east-1:ACCOUNT_ID:secret:eka-ci/github-app-*"
    }
  ]
}
```

### Production Option 5: systemd Credentials

**Pros:** Encrypted at rest (TPM2 or host key), no external dependencies
**Cons:** Requires systemd 250+

1. Create the credential (JSON, so it can hold both values) and encrypt it:
```bash
jq -n --arg id 123456 --rawfile key your-app-name.private-key.pem \
  '{GITHUB_APP_ID: $id, GITHUB_APP_PRIVATE_KEY: $key}' \
  | sudo systemd-creds encrypt --name=github-app-credentials - \
      /etc/credstore.encrypted/github-app-credentials
```

2. Configure the systemd service:
```ini
[Service]
LoadCredentialEncrypted=github-app-credentials
```

On NixOS, use `services.eka-ci.credentials` instead (see [NixOS Module](nixos-module.md)).

3. Configure eka-ci:
```toml
[[github_apps]]
id = "production"
credentials = { systemd-credential = { name = "github-app-credentials" } }
```

### Sources that don't work for GitHub Apps

`instance-metadata` and `aws-profile` only produce AWS keys (`AWS_ACCESS_KEY_ID`, ...), never
`GITHUB_APP_ID` or `GITHUB_APP_PRIVATE_KEY`, so registration fails with
`GITHUB_APP_ID not found in credentials`. On EC2, use AWS Secrets Manager (Option 4) instead:
it authenticates with the instance role automatically. `cachix-token` and `none` are for
caches only.



---

## Part 4: Installing the GitHub App

### Step 1: Install on Your Organization

1. Go to your GitHub App's settings page
2. Click **"Install App"** in the left sidebar
3. Select your organization
4. Choose repository access:
   - **"All repositories"** - eka-ci will build all repos (recommended)
   - **"Only select repositories"** - Choose specific repos

5. Click **"Install"**

### Step 2: Verify Installation

eka-ci tracks installations via webhooks. In GitHub, check that the `installation` delivery
under **Advanced → Recent Deliveries** succeeded (HTTP 200). With `RUST_LOG=debug`, the server
logs:

```
DEBUG eka_ci_server::github::webhook::installations: Received installation event: Created for installation 12345678 (myorg)
```

---

## Part 5: Configuring eka-ci Server

### Basic Configuration

Create or edit `~/.config/ekaci/ekaci.toml`:

```toml
# require_approval defaults to true: only approved users trigger PR builds.
# Admins are always approved and can approve others in the web UI.
[[admins]]
username = "octocat"
github_id = 583231   # gh api users/octocat -q .id

# GitHub App configuration
[[github_apps]]
id = "main"

# Choose ONE credential source from Part 3
credentials = { file = { path = "/etc/eka-ci/github-app.json" } }

# Permissions (optional; allow all repositories by default)
[github_apps.permissions]
allow_all = true
```

Plus the webhook secret, in the environment: `GITHUB_WEBHOOK_SECRET=...`. See
[Server Configuration](server-configuration.md) for every key and
[credential source](server-configuration.md#credentials).



### Permission Controls

GitHub App permissions allow you to restrict which repositories and branches can use specific GitHub App credentials.

#### Allow All (Default)

```toml
[[github_apps]]
id = "unrestricted-app"
credentials = { file = { path = "/etc/eka-ci/github-app.json" } }

[github_apps.permissions]
allow_all = true
```

#### Repository Restrictions

Only specific repositories can use this GitHub App:

```toml
[[github_apps]]
id = "restricted-app"
credentials = { file = { path = "/etc/eka-ci/github-app.json" } }

[github_apps.permissions]
allow_all = false
allowed_repos = [
    "myorg/repo1",
    "myorg/repo2",
    "anotherorg/special-repo"
]
```

#### Branch Restrictions

Restrict to specific base branches or branch patterns:

```toml
[[github_apps]]
id = "production-only-app"
credentials = { file = { path = "/etc/eka-ci/github-app.json" } }

[github_apps.permissions]
allow_all = false
allowed_repos = ["myorg/*"]
allowed_branches = [
    "main",
    "master",
    "release/*",
    "hotfix/*"
]
```

PRs and merge groups are matched against their **base** branch. A PR is only processed if at
least one configured app allows its repository and base branch.

**Pattern support** (both `allowed_repos` and `allowed_branches`):
- `"main"` - exact match
- `"release/*"` - prefix match including the slash (`release/v1.0`, not `releasefoo`)
- `"*/staging"` - suffix match including the slash
- `"*"` - match all
- Other wildcard positions (`"myorg/prod-*"`) are not supported and compare literally

### Complete Configuration Examples

#### Development Setup

Simple environment variable-based setup:

```toml
[[admins]]
username = "octocat"
github_id = 583231

[[github_apps]]
id = "dev"
credentials = { env = { vars = ["GITHUB_APP_ID", "GITHUB_APP_PRIVATE_KEY"] } }

[security]
allow_insecure_webhooks = true   # local testing only; set GITHUB_WEBHOOK_SECRET otherwise
```

#### Production with Vault

```toml
[[admins]]
username = "octocat"
github_id = 583231

[[github_apps]]
id = "production"

[github_apps.credentials.vault]
address = "https://vault.prod.example.com:8200"
secret_path = "eka-ci/github-app-prod"
token_env = "VAULT_TOKEN"
namespace = "production"

[github_apps.permissions]
allow_all = false
allowed_repos = ["company/*"]
allowed_branches = ["main", "release/*"]
```

One server can also serve several apps, each routed to its own repositories (see
[Using Multiple GitHub Apps](#using-multiple-github-apps)).

#### AWS-Based Production

Using AWS Secrets Manager, authenticated by the EC2 instance role:

```toml
[[admins]]
username = "octocat"
github_id = 583231

[[github_apps]]
id = "aws-production"

[github_apps.credentials.aws-secrets-manager]
secret_name = "prod/eka-ci/github-app"
region = "us-east-1"

[github_apps.permissions]
allow_all = false
allowed_repos = ["mycompany/*"]
allowed_branches = ["main", "release/*"]
```

---

## Part 6: Testing the Setup

### Test 1: Check Server Startup

Start eka-ci and verify GitHub App registration:

```bash
GITHUB_WEBHOOK_SECRET=... ./result/bin/eka_ci_server

# Expected log output (among others):
# INFO eka_ci_server::github: Registering GitHub App from configuration: main
# INFO eka_ci_server::github: Successfully registered as GitHub app
# INFO ... Eka CI v0.2.0 — startup complete
# INFO ...   GitHub App: main
```

If it exits with `GitHub webhook secret is not configured`, set `GITHUB_WEBHOOK_SECRET`.

### Test 2: Create a Test Pull Request

1. Create a test branch in one of your repositories (it needs a `.ekaci/config.json`)
2. Make a trivial change and open a PR **as an admin or approved user**
3. Check that eka-ci creates check runs on the PR

**What to look for:**
- Check runs appear on the PR, including `EkaCI: Change Summary`
- A PR from an unapproved author gets an `EkaCI: Approval Required (User: @name)` check
  instead; approve the user in the web UI and push again
- `No GitHub App has permission for repository ...` in the log means the app's
  `permissions` don't cover the repository or base branch

### Test 3: Verify Webhook Delivery

On GitHub:

1. Go to your GitHub App's settings
2. Click **"Advanced"** tab
3. Scroll to **"Recent Deliveries"**
4. Verify webhooks are being delivered successfully (green checkmarks)
5. If you see red X's, click to view the error details

---

## Security Best Practices

### Protect Your Private Key

- ✅ **DO**: Store in a secret manager (Vault, AWS Secrets Manager)
- ✅ **DO**: Use file permissions 600 (owner read/write only)
- ✅ **DO**: Encrypt with TPM2 (systemd credentials)
- ❌ **DON'T**: Commit to Git
- ❌ **DON'T**: Store in Docker images
- ❌ **DON'T**: Share via chat/email
- ❌ **DON'T**: Log to files or stdout

### Rotate Credentials Regularly

**How to rotate the private key:**

1. Generate a new private key on GitHub App settings
2. Update the key in your secret manager
3. Restart eka-ci to load the new key
4. Delete the old key from GitHub

**Recommended rotation schedule:**
- Production: Every 90 days
- Staging: Every 180 days
- Development: Yearly

### Use Webhook Secrets

eka-ci verifies the HMAC-SHA256 signature (`X-Hub-Signature-256`) of every GitHub delivery
and rejects unsigned or mismatched payloads. Keep the secret out of `ekaci.toml` and the Nix
store: pass it as `GITHUB_WEBHOOK_SECRET` from an environment file or secret manager.
`allow_insecure_webhooks = true` disables verification and is for local development only.

### Principle of Least Privilege

Only grant the permissions listed in [Step 4](#step-4-configure-permissions):

- ✅ Checks, Contents, Issues, Pull requests: Read & Write (Contents read-only if you use
  neither merging nor release channels)
- ✅ Metadata: Read
- ❌ **Never** grant Administration, Workflows or Secrets
- ❌ **Never** grant Organization or Account permissions
- Restrict `[github_apps.permissions]` to the repositories eka-ci should build

### Monitor and Audit

**Monitor webhook delivery:**
```bash
# Check for webhook failures
journalctl -u eka-ci | grep -i "webhook.*error"

# Monitor installation changes
journalctl -u eka-ci | grep -i "installation"
```

**Audit credential access:**
- Enable Vault audit logging
- Enable AWS CloudTrail for Secrets Manager
- Review systemd journal for credential loads

**Additional security practices:**
- Never commit credentials to version control
- Use `.gitignore` for credential files
- Always use secret management systems in production
- Create separate GitHub Apps for different environments
- Use permission restrictions to limit blast radius
- Enable audit logging in Vault/AWS
- Monitor who accesses GitHub App credentials
- Review permission configurations regularly
- On EC2, let AWS Secrets Manager authenticate with the instance role instead of storing long-lived AWS keys

### Network Security

**Webhook endpoint security:**
- ✅ Use HTTPS (required for production)
- ✅ Use a valid SSL certificate
- ✅ Configure firewall to allow GitHub IPs only (optional)
- ✅ Always configure a webhook secret

**GitHub IP ranges** (for firewall rules):
```bash
# Download GitHub's IP ranges
curl https://api.github.com/meta | jq -r '.hooks[]'
```

### Secure the Server

**Server hardening checklist:**
- ✅ Run eka-ci as non-root user
- ✅ Use systemd sandboxing features
- ✅ Enable SELinux or AppArmor
- ✅ Keep dependencies updated
- ✅ Enable automatic security updates
- ✅ Monitor logs for suspicious activity

---

## Troubleshooting

### GitHub App Registration Fails

**Errors:** `GITHUB_APP_ID not found in credentials`, `Failed to load GitHub App credentials`,
or (without `[[github_apps]]`) `failed to locate $GITHUB_APP_ID`

**Cause**: Credentials not properly configured. The server logs
`Skipping GitHub app registration` and keeps running without GitHub access.

**Solution**:
1. Check your configuration file syntax (inline tables on one line)
2. Verify the credential source yields both `GITHUB_APP_ID` and `GITHUB_APP_PRIVATE_KEY`
3. Verify the credentials file exists and is readable by the service user
4. For Vault/AWS, verify connectivity and permissions

### Webhooks Not Received

**Symptoms**: PRs don't trigger builds

**Debugging steps**:

1. **Verify webhook URL is correct:**
   ```bash
   curl -i https://your-eka-ci-server.com/github/webhook
   # Should return 405 Method Not Allowed (GET not supported)
   ```

2. **Check GitHub webhook deliveries:**
   - Go to GitHub App settings → Advanced → Recent Deliveries
   - Look for failed deliveries (red X)
   - `401` responses usually mean the webhook secret differs from `GITHUB_WEBHOOK_SECRET`

3. **Common webhook errors:**
   - **SSL certificate error**: Fix your SSL cert or disable verification (dev only)
   - **Timeout**: Server is slow or down
   - **Connection refused**: Firewall blocking GitHub IPs

4. **Check eka-ci logs:**
   ```bash
   journalctl -u eka-ci -n 100 | grep -i webhook
   ```

### Permission Denied Errors

**Log:** `No GitHub App has permission for repository myorg/myrepo branch main. Skipping PR #12`

**Solution:** Update permissions in config:
```toml
[github_apps.permissions]
allow_all = false
allowed_repos = ["myorg/*"]
```

If GitHub API calls fail instead (`Resource not accessible by integration`), the GitHub App
lacks a permission:

1. Go to GitHub App settings → Permissions
2. Compare with [Step 4](#step-4-configure-permissions)
3. If you changed permissions, accept them on each installation:
   - Go to Installations
   - Click "Configure"
   - Accept new permissions

### Check Runs Not Appearing

**Symptoms**: Webhook received but no check run created

**Debugging:**

1. Check logs for errors:
   ```bash
   journalctl -u eka-ci -f | grep -iE "(check|error)"
   ```

2. Verify repository is configured:
   - Repository must have `.ekaci/config.json`
   - Configuration must define jobs

3. Verify the PR author is approved (see [Approval Workflow](#approval-workflow-integration))
   and the PR is not a draft.

### Private Key Format Errors

**Error**: "invalid value for $GITHUB_APP_PRIVATE_KEY"

**Cause**: The private key lost its newlines or was truncated.

**Solution**: build JSON with `jq --rawfile` (Part 3) rather than by hand, and for
environment variables preserve newlines:
```bash
export GITHUB_APP_PRIVATE_KEY="$(cat key.pem)"
```

### Vault Connection Fails

**Error:** `Failed to read secret from Vault path`

**Checklist:**
- Verify Vault address is correct
- Check the token variable (`token_env`, default `VAULT_TOKEN`) is set for the server
- Verify the secret exists in the KV v2 mount (`mount`, default `secret`): `vault kv get secret/eka-ci/github-app`
- `secret_path` must be relative to that mount (no `secret/` or `secret/data/` prefix)
- Check Vault namespace if using enterprise Vault
- Ensure Vault token has read permissions on `secret/data/<path>`

### AWS Secrets Manager Fails

**Error:** `Failed to retrieve secret from AWS Secrets Manager`

**Checklist:**
- Verify AWS credentials are configured (env vars or instance profile)
- Check secret name is correct
- Verify region setting
- Ensure IAM permissions include `secretsmanager:GetSecretValue`
- Check secret is in JSON format with correct keys

### Using Multiple GitHub Apps

Several `[[github_apps]]` entries can be configured at once, for example one
app per organization, or separate apps for different repositories of the same
organization. Each app is registered with its own credentials, and eka-ci
discovers the installations of every app at startup (and tracks new ones
through `installation` webhooks). Every GitHub API call then uses the app
that serves the repository:

- Events (pull requests, merge groups, workflow runs) are handled by the app
  that owns the event's installation, and are skipped when that app's
  `permissions` do not admit the repository and base branch.
- Check runs, comments, reactions and merges for a repository use the first
  app, in config-file order, that is installed on the repository's owner and
  whose `allowed_repos` admit the repository.
- Channel promotion pushes with the first such app whose permissions also
  admit the channel's target branch.

```toml
[[github_apps]]
id = "prod"
credentials = { file = { path = "/etc/eka-ci/prod-app.json" } }

[github_apps.permissions]
allow_all = false
allowed_repos = ["myorg/prod-service", "myorg/prod-infra"]

[[github_apps]]
id = "dev"
credentials = { file = { path = "/etc/eka-ci/dev-app.json" } }
```

Notes:

- `allowed_repos` uses the same patterns as everywhere else (exact `owner/repo`,
  `myorg/*`, ...; see [Permissions](./server-configuration.md#permissions)).
- All apps deliver webhooks to the same `/github/webhook` endpoint, which
  verifies them with the single server-wide webhook secret, so configure the
  same webhook secret on every app.
- An app whose credentials cannot be loaded is skipped with a warning; the
  other apps keep working.

---

## Advanced Topics

### Approval Workflow Integration

`require_approval` defaults to `true`, so builds only run for PRs whose author is on the
approved-users list (to keep untrusted code off your builders):

1. Declare at least one admin with `[[admins]]`; admins are always approved. The server
   warns at startup if approval is required and no admins are configured.
2. A PR from anyone else gets an `EkaCI: Approval Required (User: @name)` check run and is not
   built.
3. An admin approves the user in the web UI (or `POST /v1/admin/approved-users`); the next
   push to the PR builds.

To build every PR, set `require_approval = false` in `ekaci.toml`, pass
`--require-approval false`, or set `EKA_CI_REQUIRE_APPROVAL=false`. Merge-queue builds have a
separate `merge_queue_require_approval` (default `false`).

### Merge Queue Support

eka-ci supports GitHub's merge queue feature:

1. Enable merge queue on your repository (Settings → General → Merge queue)
2. eka-ci will automatically receive `merge_group` events
3. Builds will run for merge queue entries

### OAuth Integration (Optional)

eka-ci also supports GitHub OAuth login for the web UI (needed for admin actions such as
approving users). Use a GitHub OAuth App, or this GitHub App's client ID and secret, with the
callback URL `https://your-eka-ci-server.com/github/auth/callback`:

```toml
[oauth]
client_id = "your-oauth-client-id"
redirect_url = "https://your-eka-ci-server.com/github/auth/callback"
```

Supply the secrets through the environment: `GITHUB_OAUTH_CLIENT_SECRET` and `JWT_SECRET`
(without `JWT_SECRET`, sessions end at every restart).

### Migration from Environment Variables

#### From Environment Variables to Vault

**Before:**
```bash
export GITHUB_APP_ID=123456
export GITHUB_APP_PRIVATE_KEY="-----BEGIN RSA PRIVATE KEY-----..."
```

**After:**

1. Store credentials in Vault:
```bash
vault kv put secret/eka-ci/github-app \
  GITHUB_APP_ID="123456" \
  GITHUB_APP_PRIVATE_KEY=@key.pem
```

2. Update configuration:
```toml
[[github_apps]]
id = "main"

[github_apps.credentials.vault]
address = "https://vault.example.com:8200"
secret_path = "eka-ci/github-app"
token_env = "VAULT_TOKEN"
```

3. Replace the two variables with `VAULT_TOKEN` in the server's environment and restart.

---

## FAQ

**Q: Can I use the same GitHub App for multiple eka-ci servers?**
A: Not recommended. Each eka-ci instance should have its own GitHub App to avoid conflicts.

**Q: What happens if my private key is compromised?**
A: Immediately revoke it on GitHub App settings and generate a new one. Update your secret manager and restart eka-ci.

**Q: Can I use a GitHub Personal Access Token instead?**
A: No, eka-ci requires a GitHub App. Personal access tokens don't support the required webhooks and permissions model.

**Q: Do I need a separate GitHub App for each repository?**
A: No, one GitHub App can be installed on multiple repositories in the same organization.

**Q: Is webhook signature verification implemented?**
A: Yes. The server verifies every delivery and refuses to start without a webhook secret.

**Q: Which credential source should I use for production?**
A: HashiCorp Vault or AWS Secrets Manager where available; systemd credentials for single-server deployments (including NixOS with sops-nix or agenix).

**Q: Can I configure multiple GitHub Apps?**
A: Yes. Configure one `[[github_apps]]` entry per app; each repository is served by the app installed on it whose permissions admit it. See [Using Multiple GitHub Apps](#using-multiple-github-apps).

---

## Related Documentation

- [Server Configuration](server-configuration.md) - Every `ekaci.toml` key and credential source
- [Configuring Caches](configure-caches.md) - Similar credential source configuration for caches
- [NixOS Module](nixos-module.md) - Deployment with systemd credentials
- [PR Comment Commands](pr-commands.md) - `@eka-ci merge`

---

## Contributing

If you encounter issues with this setup process:

1. Check existing issues: https://github.com/ekala-project/eka-ci/issues
2. Report bugs with detailed logs and configuration (redact secrets!)
3. Contribute improvements to this documentation
