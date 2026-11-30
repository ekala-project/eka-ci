# Repository Configuration

Repositories opt in to Eka CI by adding a `.ekaci/config.json` file. This file is
**untrusted**: it can reference caches, jobs, and checks defined on the server, but it can
never inject credentials, host paths, or arbitrary commands beyond what the server allows.

## Schema

```json
{
  "jobs": {
    "package-name": {
      "file": "/path/to/file.nix",
      "allow_eval_failures": true,
      "rebuild_strategy": "all",
      "caches": ["cache-id-from-server-config"],
      "size_check": {
        "max_increase_percent": 10.0,
        "base_branch": "main"
      },
      "passthru_tests": { "enable": false }
    }
  },
  "checks": {
    "check-name": {
      "shell": "shell-derivation-attr",
      "command": "command to run",
      "allow_network": false
    }
  },
  "skills": {
    "skill-name": {
      "prompt_file": ".ekaci/skills/review.md",
      "advisory": true
    }
  },
  "flake": {
    "checks": { "enable": false },
    "packages": { "enable": false }
  },
  "package_change_summary": { "enabled": true },
  "rebuild_impact": { "enabled": true }
}
```

Every top-level block is optional. Unknown keys (for example a misspelled field) do not
fail the configuration: Eka CI ignores them and logs a warning naming each one, such as
`jobs.pkgs.allow_evl_failures`. A value of the wrong type, a missing required field, or
invalid JSON does fail it.

Checks, skills and flake gates are reported as GitHub check runs and currently run for
GitHub repositories only.

## Jobs

A *job* describes a Nix expression to evaluate and the derivations to build from it.

| Field | Required | Description |
|---|---|---|
| `file` | yes | Path of the `.nix` file to evaluate. It must be absolute, where `/` is the repository root: `"/release.nix"`, `"/ci/jobs.nix"`. Relative paths and `..` components are rejected. |
| `allow_eval_failures` | no | Default `true`: attributes that fail to evaluate are reported but do not fail the evaluation check. Set `false` to fail the evaluation check on any evaluation error. Also accepted as `allow-eval-failures`. |
| `rebuild_strategy` | no | Which rebuilt packages a pull request builds: `all` (default) or `direct-referrers` (also accepted as `direct_referrers`). See [Rebuild strategy](#rebuild-strategy). |
| `caches` | no | List of cache IDs (defined server-side) to push successful builds to. See [Cache references](#cache-references). |
| `size_check` | no | Configures output- and closure-size monitoring. |
| `passthru_tests` | no | `{ "enable": true }` also evaluates and builds the `passthru.tests` of packages the pull request changes directly (found from `meta.position` and the pull request's diff). Default off. |

### Size checks

```json
"size_check": {
  "max_increase_percent": 10,
  "max_closure_increase_percent": 25,
  "base_branch": "master"
}
```

| Field | Required | Description |
|---|---|---|
| `max_increase_percent` | yes | Warn when the output (NAR) size grows by more than this percentage. |
| `max_closure_increase_percent` | no | Warn when the closure size grows by more than this percentage. Defaults to `max_increase_percent`. |
| `base_branch` | no | Branch whose baselines builds are compared against. Defaults to `main`. |

When `size_check` is set, Eka CI:

1. Calculates the output (NAR) size and the closure size (the outputs plus their
   runtime dependencies, each store path counted once) of each successful build that
   Eka CI built itself. Sizes are not measured for substituted outputs. Measuring runs
   in the background and does not delay the build's status.
2. Stores sizes in historical tables, keyed by commit and repository, and keeps a
   baseline per job, attribute path and system for each base branch. The baseline is
   recorded from the sizes of the derivations a base-branch evaluation (the pull
   request base or a push to a tracked branch) references, as far as Eka CI has
   measured them.
3. If a pull request changes an attribute that has no baseline yet, measures the
   pull request's base-commit derivation of that attribute where its outputs already
   are: in the local store or, using only `.narinfo` files, in one of the server's
   configured substituters. The result becomes the baseline.
4. Compares both sizes of a pull request's build against the baseline of the same
   attribute on `base_branch`.
5. When an increase exceeds its threshold, completes the build's check run with a
   *neutral* conclusion and a size comparison for every size that grew too much. The
   warning is not part of the change summary, which is posted before builds finish.

### Rebuild strategy

By default (`"rebuild_strategy": "all"`) a pull request builds every package whose
derivation changed. For a change deep in the dependency graph, such as an `openssl`
update, that is most of the package set.

With `"rebuild_strategy": "direct-referrers"`, Eka CI builds only:

- the packages the pull request changes (*seeds*), and
- every rebuilt package that lists a seed among its direct build inputs (`inputDrvs`).

A rebuilt package is a *seed* when it is new, when the file holding its
`meta.position` is part of the pull request's diff, when its version changed, or when
none of its direct inputs were rebuilt (the change originates in it, for example from a
shared builder). For an `openssl` bump that means `openssl` plus the few hundred
packages that build against it directly, instead of every transitive dependent.

The other rebuilt packages are marked *skipped*: they get no check runs, are not
scheduled, and do not hold back the jobset's completion, auto-merge, or the progress
shown in the web UI. Dependencies of the selected packages are still built when they
are not cached, because Nix needs them. The eval check run lists how many packages
were selected and skipped and why each seed was chosen.

Packages are compared by their output paths, so a derivation that changed without
changing its outputs (fixed-output derivation churn) is not rebuilt. When the strategy
cannot be applied (the base commit has no complete evaluation, its evaluation predates
output-path tracking, the evaluation reported no `inputDrvs`, or `git diff` failed),
every rebuilt package is built and the eval check run says why. Only GitHub
repositories support `direct-referrers`; other forges build everything.

## Checks

A *check* runs a sandboxed command in a shell derivation defined in the repository.

| Field | Required | Description |
|---|---|---|
| `shell` | no | Dev shell providing the tools: `devShells.<system>.<shell>` of `flake.nix`, or attribute `<shell>` of `shell.nix`. The default shell when omitted. |
| `shell_nix` | no | Default `false`. Use `shell.nix` (`nix-shell`) instead of `flake.nix` (`nix develop`). |
| `command` | yes | The command line to run inside the sandbox. |
| `allow_network` | no | Default `false`. When `true`, the check command gets filtered internet access (no direct access to the server or its private networks). The dev shell capture always has it. |

Checks run in a bubblewrap + landlock sandbox with no filesystem write access outside
their checkout, only the dev shell's environment, and no direct network access by default.
The dev shell capture (`nix develop` / `nix-shell`, which evaluates the repository's
`flake.nix` or `shell.nix`) runs before the check in the same sandbox and always has
filtered network access, to fetch flake inputs; `allow_network` only controls the check
command.
With `allow_network`, network access is filtered server-side to the internet only, so a pull
request enabling it gains no direct access to the server or its private networks. Builds
requested through the Nix daemon use the daemon's network either way; see the caveat in
[Server Configuration](./server-configuration.md#sandbox) and the security model in
[Architecture](./architecture.md#security-model).

### Running checks locally

`ekaci check run [--check NAME]` runs the checks of the current repository sandboxed:

- **Linux**: the same sandbox as the server (needs `bwrap` and `pasta` on `PATH`).
  `--network-allow CIDR` (repeatable) opens a private IPv4 prefix to checks with
  `allow_network` and to the dev shell capture.
  An existing `.git` is read-only. In a directory without one, a `.git` the check creates
  is deleted when the check exits, so host `git` never runs hooks or config planted by it.
- **macOS**: Seatbelt (`sandbox-exec`). Reads are limited to `/nix/store`, a few system
  paths and the checkout, writes to the checkout (not `.git`). Seatbelt cannot filter by
  address, so `allow_network` there allows outbound traffic to everything except
  localhost (private networks included), and so does the dev shell capture of every
  check; a warning is printed. File metadata (`stat`)
  stays visible everywhere; `/etc/nix` is not readable.
- On macOS and with `--no-sandbox`, `--timeout` kills the check's process group; a process
  that leaves it (`setsid`) keeps running after `ekaci` exits. Only Linux confines the whole
  process tree (pid namespace).

`--timeout SECS` (default 1800) limits each check command; `--no-sandbox` runs checks
directly on the host.

## Skills

A *skill* is an AI review gate. Eka CI sends the pull request's diff and a prompt file
to a model configured on the server, and posts the verdict as a check run named
`skill/<name>`. Skills run only for pull requests (they need a base commit to diff
against).

| Field | Required | Description |
|---|---|---|
| `prompt_file` | yes | Path of the prompt or checklist file, relative to the repository root. |
| `model` | no | ID of a model defined in the server configuration. The server's default model when omitted. |
| `advisory` | no | Default `false`. When `true`, the check run is neutral instead of passing or failing. |

## Flake outputs

```json
"flake": {
  "checks": { "enable": true },
  "packages": { "enable": true }
}
```

With `checks.enable`, every output under the flake's `checks` becomes its own gate;
with `packages.enable`, every output under `packages` does. Each is built in the check
sandbox with network access. Both default to `false`.

## Change summary

The `package_change_summary` and `rebuild_impact` blocks tune the change summary posted
on pull requests. See [Change Summaries](./change-summaries.md#per-repo-configuration)
for their fields and defaults.

## Cache references

The `caches` field on a job lists **cache IDs**: string identifiers from the server's
`[[caches]]` blocks. The repository never sees the underlying credentials, destinations, or
permissions.

A push happens only if the cache's permissions allow it:

- `allowed_repos` lists `owner/repo` names or glob patterns (`myorg/*`, `*/repo`, `*`).
- `allowed_branches` lists branch names or patterns (`main`, `release/*`). A built
  derivation is pushed if any evaluation that references it is on an allowed branch:
  a push to a tracked branch, or a pull request's base-branch evaluation. A derivation
  referenced only by pull request heads has no branch, so it is **not** pushed to a cache
  with `allowed_branches` set. With `allowed_branches` empty, pull request builds are
  pushed too (subject to `allowed_repos`).

When a push is not allowed, it is skipped and a warning is logged. The build itself still
succeeds. See [Configuring Caches](./configure-caches.md).
