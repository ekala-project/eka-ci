# Architecture

This page is a map of the EkaCI backend: which services exist, how work
flows between them, and the rules the build scheduler follows. For
message-level detail (every task variant, gate lifecycle, reconciliation
loops) see [`backend/docs/message_flow.md`][message-flow]. Release channels
are covered in [`backend/docs/channels.md`][channels].

[message-flow]: https://github.com/ekala-project/eka-ci/blob/master/backend/docs/message_flow.md
[channels]: https://github.com/ekala-project/eka-ci/blob/master/backend/docs/channels.md

## Overview

EkaCI is a Nix-focused CI server written in Rust on Tokio. It evaluates a
repository's jobs with `iets eval-jobs`, walks the resulting derivation
graph, builds whatever is not already built or substitutable, and reports
results to the forge as check runs.

The central idea is a global derivation cache: a `.drv` path identifies a
build uniquely, so a derivation is built at most once (plus one retry)
regardless of which commit, PR or repository asked for it.

The backend is an actor system. Each service owns a bounded `tokio::mpsc`
queue, processes typed task messages, and talks to other services only by
sending messages. State lives in SQLite (via `sqlx`), with an in-memory
dependency graph in front of it for the hot scheduling queries.

## Crates

The Rust workspace is in `backend/` (see `AGENTS.md` for the full tree):

| Crate | Role |
|---|---|
| `server` (`eka_ci_server`) | The server binary: services, scheduler, web API, forges |
| `graph` | In-memory dependency graph with LRU eviction (`GraphService`) |
| `evaluator` | Nix evaluation and drv traversal helpers |
| `sandbox` | bubblewrap + landlock sandbox and `ekaci-sandbox-helper` |
| `nix_store` | `NixStore` trait with subprocess and daemon-protocol backends |
| `change_summary` | Package diffs and rebuild-impact analysis |
| `ci_config` | `.ekaci/config.json` types |
| `search_index` | Search database generators (packages, files, SQLite) |
| `git` | Git operations |
| `client` (`ekaci`) | CLI talking to the server over a Unix socket |
| `builder_proto` | gRPC builder protocol codegen (experimental, registration only) |
| `shared` | Types shared across crates |

## Services

All services are constructed and started in
`backend/server/src/services/mod.rs` (`start_services`).

| Service | Source | Responsibility |
|---|---|---|
| `DbService` | `server/src/db/` | SQLite pool and queries (not an actor) |
| `GraphService` | `backend/graph/` | In-memory drv graph: states, edges, failure propagation |
| `GitService` | `server/src/git/` | Clone/fetch, worktrees for base and head commits |
| `RepoReader` | `server/src/ci/` | Read `.ekaci/config.json`, dispatch jobs, checks and skills |
| `EvalService` | `server/src/nix/` | Run `iets eval-jobs` (sandboxed), traverse drvs, open/close eval gates |
| `SchedulerService` | `server/src/scheduler/` | Ingress, build queue, builders, recorder, hooks |
| `ChecksExecutor` | `server/src/services/checks.rs` | Run `checks` commands in the sandbox |
| `SkillsExecutor` | `server/src/services/skills.rs` | AI review skills; only started when models are configured |
| `GitHubService` | `server/src/github/` | Check runs, comments, auto-merge, change summaries |
| `EvalReconciler` | `server/src/github/reconciler/` | Periodic backstop for missed webhooks and lost tasks |
| `GitLabService`, `GiteaService` | `server/src/gitlab/`, `server/src/gitea/` | **Experimental**, see [Forges](#forges) |
| `ChannelService` | `server/src/channels/` | Release-channel promotion (GitHub only) |
| `SearchIndexService` | `server/src/search_index/` | Search database generation; only with `[search_index]` |
| `WebService` | `server/src/web/` | HTTP API, webhooks, OAuth, static web UI, `/v1/mcp` |
| `WebSocketService` | `server/src/services/websocket.rs` | Live build events for `/v1/ws/builds` |
| `UnixService` | `server/src/client.rs` | Unix-socket API for the `ekaci` CLI |

Most services implement the `AsyncService` trait
(`services/async_service.rs`), which gives them a uniform run loop and a
`TaskJournal`: a task is written to SQLite when the service dequeues it
and deleted when its handler succeeds, so in-flight work survives a crash
(at-least-once delivery, at most 3 replays).

## High-level flow

```
forge webhook ──▶ WebService ──GitTask──▶ GitService ──RepoTask──▶ RepoReader
                                                                     │
                     ┌───────────────────────────┬───────────────────┤
                  EvalTask                    CheckTask          SkillTask
                     ▼                           ▼                   ▼
                EvalService                ChecksExecutor     SkillsExecutor
                     │ GraphCommand::InsertDrvs  │                   │
                     │ GitHubTask::CreateJobSet  └──────┬────────────┘
                     │ IngressTask::EvalRequest         │ GitHubTask
                     ▼                                  ▼
        Ingress ─▶ BuildQueue ─▶ Builders ─▶ Recorder ─▶ GitHubService
           ▲                                   │  │
           └──────── BuildabilityQueue ────────┘  └─▶ ChannelService ─▶ SearchIndexService
```

1. A webhook (PR, push, merge group, comment) is verified and turned into a
   `GitTask`. The `EvalReconciler` re-queues anything a missed webhook or a
   restart lost.
2. `GitService` prepares worktrees for the PR base and head and sends one
   `RepoTask::ReadGitHub` per commit, base first.
3. `RepoReader` opens the `EkaCI: Configure` gate and dispatches each job to
   `EvalService`, each check to `ChecksExecutor`, each skill to
   `SkillsExecutor`.
4. `EvalService` opens `EkaCI: Evaluate Job (<job>)`, evaluates the job,
   inserts drvs and edges into the graph and DB, sends `CreateJobSet` (which
   diffs head against base and creates per-package check runs), sends
   `EvalRequest`s to the scheduler, and completes the eval gate. The eval
   gate does not wait for builds.
5. The scheduler builds; the recorder updates state, notifies the forge
   and, once every job of a jobset is terminal, sends
   `ChannelTask::JobsetComplete` and an auto-merge check.

A job's `rebuild_strategy` (`all` or `direct-referrers`) decides which
rebuilt jobs are traversed and built; see message_flow.md.

### Check runs

- `EkaCI: Configure`, `EkaCI: Evaluate Job (<job>)`, `EkaCI: Check (<name>)`,
  `EkaCI: Change Summary`, `EkaCI: Dependency Changes`,
  `EkaCI: Approval Required (User: @<user>)`, and `release/<channel>`.
- Per-package gates are titled `<attr> / New|Changed (<job>)`. Jobs that
  share a dotted prefix (`python313Packages.*`) are coalesced into one gate.
- Below 500 gates per jobset, per-package check runs are created eagerly.
  At or above that, only the eval gate is shown and a check run is created
  lazily for each failure (`github/service/jobsets.rs`).
- A successful build's check run shows its outputs, NAR and closure sizes,
  build time and a comparison with the base branch; it turns neutral when a
  configured size threshold is exceeded.

## Scheduler

`SchedulerService` (`server/src/scheduler/service.rs`) wires four internal
stages together:

1. **IngressService** (`scheduler/ingress.rs`). For an `EvalRequest` it runs
   `nix-store --realise --dry-run`; a drv that is already valid or
   substitutable is recorded as a success without building. Otherwise it
   asks the graph whether every dependency is `Completed(Success)`; if so,
   the drv becomes `Buildable` and goes to the build queue. A drv whose
   required system features no builder offers becomes
   `UnsatisfiableRequirements`. Ingress also drains the `BuildabilityQueue`
   (re-checks pushed by the recorder) and periodically sweeps for queued drvs
   whose dependencies are all done.
2. **BuildQueue** (`scheduler/build/queue.rs`) keeps a FIFO per platform
   (`drv.system`) and hands work to that platform's `PlatformQueue`.
3. **PlatformQueue** (`scheduler/build/system_queue.rs`) picks a builder:
   fixed-output derivations go to a dedicated local FOD pool (10 jobs),
   `preferLocalBuild` drvs to the local builder (40 jobs per platform), and
   the rest to local or remote builders with free capacity and matching
   features. Each `BuilderThread` (`scheduler/build/builder_thread.rs`) runs up
   to `max_jobs` concurrent `nix-build` processes and streams their output to
   `{logs_dir}/…/build.log`.
4. **RecorderService** (`scheduler/recorder/`) applies results to the DB and
   graph, propagates or clears failures, pushes dependents onto the
   `BuildabilityQueue`, runs post-build hooks (cache pushes), measures output
   sizes, broadcasts WebSocket events, and notifies the forge and channels.

Remote builders come from `/etc/nix/machines`. Before dispatch a remote is
checked with `nix store ping`, and a circuit breaker
(`scheduler/build/circuit_breaker.rs`) disables a remote after 3 connection
failures within 120 s, probing it again with backoff from 30 s to 10 min.

### Build timeouts

| Setting | Default | Meaning |
|---|---|---|
| `build_no_output_timeout_seconds` | 1200 | Kill a build that prints nothing for this long |
| `build_max_duration_seconds` | 14400 | Hard wall-clock cap, regardless of output |

A timed-out build is recorded as `Interrupted(Timeout)`.

## Build state machine

`DrvBuildState` is defined in `backend/shared/src/types/build_state.rs`
(and mirrored in `server/src/db/model/build_event.rs`). The formal model is
`spec/ekaci.qnt`; every transition is also written to `DrvBuildEvent`.

```
Queued ──▶ Buildable ──▶ Building ──▶ Completed(Success)
  ▲                         │
  │                         ├─ failure / retryable interrupt ─▶ FailedRetry ─▶ (re-checked, built again)
  │                         │      second failure ─▶ Completed(Failure) ─▶ dependents: TransitiveFailure
  │                         └─ non-retryable interrupt ─▶ Interrupted(kind) ─▶ dependents: TransitiveFailure
  │
  └── TransitiveFailure, when the failed dependency is rebuilt successfully

Queued ──▶ UnsatisfiableRequirements   (no builder has the required features)
```

- **Retry budget**: two attempts. A failure, or a retryable interruption
  (`OutOfMemory`, `Timeout`, `ProcessDeath`), moves a drv to `FailedRetry`;
  a second one makes it `Completed(Failure)`.
- **Non-retryable** interruptions (`Cancelled`, `SchedulerDeath`) record
  `Interrupted(kind)` and propagate `TransitiveFailure`.
- **Failure propagation**: the graph marks every transitive dependent
  `TransitiveFailure` and records the pair in the `TransitiveFailure` table.
  When the failed drv later succeeds (manual rebuild), those dependents are
  cleared back to `Queued` and re-checked.
- `Completed(_)` is terminal; only an explicit rebuild
  (`POST /v1/drvs/{drv}/rebuild`, `/v1/admin/rebuild-all-failed`) starts over.

## Dependency graph

`GraphService` keeps nodes (drv, state, attempts) and edges in memory so
buildability checks, failure propagation and rebuild-impact traversals do
not hit SQLite. It is an LRU cache over the DB, sized by
`graph_lru_capacity` (default 100 000); evicted nodes are reloaded on
demand. See [LRU Cache Tuning](./lru-cache-tuning.md).

## Sandboxing

Untrusted repository content runs in the `sandbox` crate: bubblewrap plus
landlock, launched through the `ekaci-sandbox-helper` binary.

- **Evaluation** (`iets eval-jobs`, and re-evaluation of garbage-collected
  drvs) runs in an eval sandbox with `[eval]` time and memory limits.
- **Checks** run in a fresh clone in a check sandbox. Only `/nix/store`
  (read-only), the checkout (its `.git` read-only) and a few `/etc` files are
  visible, and the environment is exactly the dev shell's
  (`nix develop .#<shell>` or `nix-shell -A <shell>`, captured inside the
  sandbox).
- `allow_network = false` (the default) leaves only the Nix daemon socket.
  `allow_network = true` gives egress through `pasta`, with private,
  link-local and reserved ranges and the server's own addresses unreachable;
  tune this with `[sandbox] network_allow` / `network_deny`.
- `[checks]` and `[eval]` default to 30 minutes and 8192 MB; the whole
  process tree is killed on timeout.

The server runs a sandbox preflight at startup and refuses to start if
the sandbox is unavailable.

Builds themselves rely on the Nix sandbox of the daemon or remote builder.

## Forges

Each forge has its own service, task enum, webhook handler and tables
(`GitHubJobSets`, `GitLabJobSets`, `GiteaJobSets`, …). This is deliberate:
event models, auth and status APIs differ enough that sharing one
abstraction would couple them. Forge-independent logic lives in shared
modules and crates: `graph`, `change_summary`, `auto_merge`, and the
`JobsetData` struct. The `Job` and `Drv` tables are shared.

- **GitHub** is the supported forge: a GitHub App with check runs,
  HMAC-SHA256 webhook verification and GitHub OAuth for the web UI.
- **GitLab and Gitea are experimental.** Merge/pull requests are
  evaluated and built through the shared pipeline and reported as
  `ekaci/*` commit statuses; `@eka-ci merge` merges once the head's
  builds succeeded. Change summaries, custom checks, skills,
  per-package statuses, approval-based auto-merge and the eval
  reconciler do not work yet, and fork MRs/PRs are not built while `require_approval` is on.
- Release-channel promotion is GitHub-only.
- Multiple `[[github_apps]]`: permission checks consider every app, but
  API credentials come only from the first configured app.

All forges share one webhook secret, `GITHUB_WEBHOOK_SECRET` (or
`[security] webhook_secret`). The server refuses to start without it
unless `allow_insecure_webhooks = true`.

## Configuration sources

The server reads, in order of precedence:

1. CLI flags (`--config-file`, `--port`, …).
2. `EKA_CI_*` environment variables, with `__` separating nested keys
   (`EKA_CI_GRAPH_LRU_CAPACITY=150000`).
3. `ekaci.toml`, located by `--config-file`, then `$EKA_CI_CONFIG_FILE`, then the
   XDG config directory (`~/.config/ekaci/ekaci.toml`).

Secrets come from dedicated variables or credential files:
`GITHUB_WEBHOOK_SECRET`, `JWT_SECRET`, `GITHUB_OAUTH_CLIENT_ID` /
`_SECRET` / `_REDIRECT_URL`, and systemd `CREDENTIALS_DIRECTORY`. The web
server listens on port 3030 by default. `require_approval` defaults to
`true`. See [Server Configuration](./server-configuration.md) and the
[NixOS module](./nixos-module.md).

## HTTP surface

`WebService` serves:

- the JSON API under `/v1/…`, including `/v1/metrics` (Prometheus),
  `/v1/logs/{drv}`, `/v1/ws/builds`, and the change-summary endpoints;
- `/v1/mcp` when `[mcp]` is configured;
- `POST /github/webhook`, `/gitlab/webhook` and `/gitea/webhook`;
- `/github/auth/{login,callback,me}`;
- the static web UI for everything else.

The gRPC builder protocol (`builder_proto`, `server/src/grpc/`) is
**experimental**: when `[grpc]` is configured the server serves builder
registration (`Join`, `OpenTunnel`), but build dispatch over gRPC is not
implemented yet, so builds still go through `nix-build`.

## Crash recovery

- On startup the graph is loaded from SQLite. `Building`, `Buildable` and
  `Queued` are normalised to `Queued`; `FailedRetry` is kept so the retry
  budget is not reset.
- Every `Buildable` drv, and every `Queued` drv whose dependencies all
  succeeded, is pushed for a buildability re-check.
- Each service replays its `TaskJournal`.
- `EvalReconciler` (every 5 minutes, first pass 60 s after startup)
  re-queues PR heads, merge groups and channel heads that have no jobset.

## Shutdown

On SIGTERM or SIGINT the server cancels a shared `CancellationToken`. Each
service stops taking new work; builder threads stop accepting builds and
wait for in-flight `nix-build`s. Services that have not exited after 30 s
(`SHUTDOWN_DEADLINE`) are aborted, which kills any remaining build
processes. The interrupted tasks are recovered on the next start (see
above). Finally the SQLite pool is closed.

## Observability

- Prometheus metrics at `/v1/metrics`: see [Monitoring](./monitoring.md).
- Structured logs via `tracing`, controlled with `RUST_LOG`.
- Build logs under `logs_dir`, served at `/v1/logs/{drv}` and in the web UI.
  Logs are not rotated.

## Known limitations

- SQLite is a single writer, which bounds write throughput.
- Everything runs in one process; there is no horizontal scaling.
- Remote builders are static (`/etc/nix/machines`); there is no auto-scaling.
