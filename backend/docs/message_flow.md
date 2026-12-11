# EKA-CI Message Flow Architecture

## Overview

EKA-CI uses an **actor-based message passing architecture** where services communicate asynchronously via typed messages. Each service runs as an independent actor with a dedicated message queue, enabling concurrent processing and clean separation of concerns.

**Core Principles:**
- Services never call each other directly - all communication is via messages
- Messages are strongly-typed enums specific to each service
- State transitions are driven by message processing
- The in-memory dependency graph coordinates build orchestration
- Database provides persistent state, graph provides fast queries

## Service Architecture

| Service | Location | Role | Input Messages | Outputs |
|---------|----------|------|----------------|---------|
| **WebService** | `backend/server/src/web/mod.rs` | HTTP API & webhook receiver | HTTP requests, webhooks | GitTask, GitHubTask |
| **GitService** | `backend/server/src/git/mod.rs` | Git operations coordinator | GitTask | RepoTask |
| **RepoReader** | `backend/server/src/ci/mod.rs` | CI config parser | RepoTask | EvalTask, CheckTask, SkillTask, GitHubTask |
| **EvalService** | `backend/server/src/nix/mod.rs` | Nix evaluation executor | EvalTask | GraphCommand, IngressTask, GitHubTask |
| **IngressService** | `backend/server/src/scheduler/ingress.rs` | Build request filter | IngressTask | BuildRequest, RecorderTask |
| **BuildQueue** | `backend/server/src/scheduler/build/` | Build executor | BuildRequest | RecorderTask |
| **RecorderService** | `backend/server/src/scheduler/recorder/mod.rs` | Build result recorder | RecorderTask | BuildabilityQueue, GitHubTask, HookTask, ChannelTask |
| **GraphService** | `backend/graph/` (crate) | Dependency graph (in-memory) | GraphCommand | Responses via oneshot |
| **GitHubService** | `backend/server/src/github/` | GitHub operations | GitHubTask | GitHub API calls, EvalQueue, EvalTask |
| **ChecksExecutor** | `backend/server/src/services/checks.rs` | Custom check runner | CheckTask | GitHubTask |
| **HookExecutor** | `backend/server/src/hooks/` | Post-build hooks | HookTask | External cache APIs |
| **SkillsExecutor** | `backend/server/src/services/skills.rs` | AI review skills (only with models configured) | SkillTask | GitHubTask |
| **EvalReconciler** | `backend/server/src/github/reconciler/` | Level-triggered backstop | Timer (5 min) | GitTask, ChannelTask |
| **ChannelService** | `backend/server/src/channels/` | Release-channel promotion (GitHub only) | ChannelTask | GitHubTask, SearchIndexTask |
| **SearchIndexService** | `backend/server/src/search_index/` | Search DB generation (optional) | SearchIndexTask | Upload to S3/local path |
| **WebSocketService** | `backend/server/src/services/websocket.rs` | Live events for `/v1/ws/builds` | broadcast `ServerEvent` | WebSocket clients |
| **UnixService** | `backend/server/src/client.rs` | `ekaci` CLI socket | CLI requests | GitTask, RepoTask, EvalTask, IngressTask |
| **gRPC server** (experimental, opt-in `[grpc]`) | `backend/server/src/grpc/` | Builder self-registration (`Join`, `OpenTunnel`) | gRPC calls from builders | `BuilderRegistry` entries only; no messages to other services |

> **GitLab and Gitea (experimental).** A merge/pull request webhook sends
> `GitTask::ForgeCheckout(ChangeRequest)`. From there the pipeline is shared:
> `RepoTask::ReadGitHub` and the `EvalService` carry a `CICheckInfo` whose
> `forge` field names the forge, and report gates and jobsets through
> `ForgeSenders` (`server/src/forge/router.rs`). For GitHub these become
> `GitHubTask`s (check runs); for GitLab/Gitea they become
> `GitLabTask::Forge` / `GiteaTask::Forge` carrying a forge-neutral
> `ForgeTask` (`PostStatus`, `Configured`, `CreateJobSet`). `Configured`
> records the head's job count in `ForgeHeadConfig`. Forge jobsets live in
> `GitHubJobSets`/`Job` like GitHub's, plus a `ForgeJobSetTarget` row; the
> `RecorderService` posts the final `ekaci/build/{job}` commit status when such
> a jobset concludes, including through transitive failures
> (`forge::jobset::report_after_terminal_event`). Posting a
> successful build status makes the forge service queue its own
> `CheckAutoMerge` for the open MR/PR of that head, which merges a pending
> `@eka-ci merge` once every configured job has a head jobset and all of
> them succeeded. MRs/PRs of unconfigured hosts are never built, nor fork
> MRs/PRs while `require_approval` is enabled (the default).

## Message Types

### Core Message Types

| Message Type | Purpose | Key Variants |
|--------------|---------|--------------|
| **IngressTask** | Scheduler entry point | `EvalRequest`, `CheckBuildable`, `CheckSubstitution`, `RebuildFailed` |
| **BuildRequest** | Ready-to-build derivation | Wraps `Drv` with satisfied dependencies |
| **RecorderTask** | Build completion | Contains `derivation` + `result` (Success/Failure) |
| **GitHubTask** | GitHub operations | `CreateCIConfigureGate`, `CompleteCIConfigureGate`, `CreateCIEvalJob`, `CompleteCIEvalJob`, `CreateJobSet`, `UpdateBuildStatus`, `ReportBuildSuccess`, ~30 variants |
| **EvalTask** | Nix evaluation trigger | `Job`, `GithubJobPR`, `TraverseDrv`, `PassthruTests` |
| **GitTask** | Repository operations | `Checkout`, `GitHubCheckout`, `ChannelCheckout` |
| **RepoTask** | CI config discovery | `Read`, `ReadGitHub` |
| **CheckTask** | Custom check execution | Contains check config + shell command |
| **GraphCommand** | Graph operations | `UpdateState`, `InsertDrvs`, `PropagateFailure`, `ClearFailure`, `ReverseReachableFromSet`, … |
| **SkillTask** | AI skill execution | Contains skill config + PR context |
| **HookTask** | Post-build hook execution | Cache push for a built drv |
| **ChannelTask** | Release channels | `EvaluatePush`, `JobsetComplete`, `Reconcile` |
| **SearchIndexTask** | Search DB generation | `GenerateIndexes` |

### IngressTask Details

```rust
pub enum IngressTask {
    EvalRequest(Arc<DrvId>),        // New drv from eval, status unknown
    CheckBuildable(Arc<DrvId>),     // Recheck (manual); the recorder uses BuildabilityQueue
    CheckSubstitution(Arc<DrvId>),  // Check if available in cache
    RebuildFailed(Arc<DrvId>),      // User-requested retry
    RebuildAllFailed,               // Retry all failed builds
}
```

**Purpose:** IngressService filters these to determine if builds are needed or can be skipped (cache hit).

### BuildabilityQueue and EvalQueue

Two kinds of ingress work do not go through the bounded ingress channel:

- **Buildability re-checks** (`BuildabilityQueue`): referrers of a
  successful build, drvs it unblocked, retries after a first failure, and
  the periodic sweep's candidates.
- **Eval requests from the forge services** (`EvalQueue`): the new/changed
  packages of a jobset and their deps, plus the 3-minute re-dispatch rounds
  for packages that have not finished yet. GitHub, GitLab and Gitea all go
  through `scheduler::dispatch_changed_builds`
  (`scheduler/jobset_dispatch.rs`).

Both are a `DrvQueue` (`scheduler/ingress/drv_queue.rs`): an in-memory FIFO
plus a set, so pushing never blocks or drops and a drv already pending is
not queued twice. Ingress drains each in batches of 512 alongside the
channel. The `EvalQueue` is created in `start_services` and handed to the
forge services and the scheduler, since the forge services are built
first.

**Why no producer may block on ingress:** ingress blocks on the recorder
channel (cache hits), the recorder blocks on the GitHub channel (check-run
updates; GitLab/Gitea commit statuses likewise), and the forge services
are serial. When the GitHub service blocked
on a full ingress channel while dispatching a jobset, the three formed a
wait cycle; every builder slot then waited to report to the recorder and
nothing was built. For the same reason the GitHub service never awaits its
own channel or the eval channel (EvalService awaits the GitHub channel for
`CreateJobSet`): it uses `enqueue_self` / `services::send_or_spawn`.

The queues are not journaled; on startup every FailedRetry drv and every
Queued drv whose deps have all succeeded, or that has a failed dep, is
re-checked (spec: `crash_recovery`, `inv_buildable_check_pending`,
`inv_blocked_drv_pending`). The periodic sweep (every 60s) re-checks the
same set as a safety net. It never re-checks Buildable or Building drvs:
they are already in the build queue or being built.

### Build state tracking

The graph's shared view (`GraphServiceHandle::shared_view`) holds the
authoritative build state of every resident drv. Every scheduler state
change is a **compare-and-set** on it (`GraphServiceHandle::transition`),
which decides the new state from the drv's current one under the drv's
entry lock:

| Actor | Moves a drv | Otherwise |
|-------|-------------|-----------|
| Ingress (`dispatch_if_ready`) | `Queued`/`FailedRetry` → `Buildable`, then sends one `BuildRequest` | no-op: already dispatched, building or finished |
| Builder thread (`claim`) | `Buildable` → `Building`, then runs `nix-build` | drops the request (stale or duplicate) |
| Recorder (`transitions::next_state`) | failure/interruption only from `Building`; success from any other state | ignores the stale result (no forge update) |
| GraphService | `TransitiveFailure` ⇄ `Queued` (propagate/clear) | leaves immune states alone |

So re-checks, sweeps, jobset re-dispatch rounds and duplicate queue entries
are harmless: a drv is dispatched once per `Queued`/`FailedRetry` →
`Buildable` transition and built by at most one `nix-build` at a time
(spec: `inv_single_build`, `inv_building_is_running`,
`inv_buildable_dispatched`). Ingress sends to the build queue with a
lossless `send` (the build queue never waits on ingress).

The retry budget (`CachedNode::failed_attempts`) lives on the node, not in
the state, so it survives `FailedRetry` → `Buildable` → `Building`. The
recorder decides from the in-memory state, never from the DB row, which
is written behind.

**Write-behind.** Each applied transition marks the drv in a
deduplicated `StateSync` set; the GraphService copies the drv's *current*
shared-view state into its indexes and the DB in batches (one transaction
per batch). Because it copies the latest state instead of replaying
transitions, the order in which marks interleave does not matter. The
recorder calls `GraphServiceHandle::persist` (`GraphCommand::PersistStates`)
to make its transition durable before any follow-up and before it
acknowledges its journal entry.

**Restarts.** No build survives a restart: the graph loads `Building` and
`Buildable` drvs as `Queued` and resets them in the DB too
(`GraphDatabase::reset_transient_states`); `FailedRetry` is kept with one
attempt spent. The recorder journal replays only successes and
unsatisfiable results: a journaled failure belongs to a build that died
with the process and would otherwise fail the drv's next build.

**Inserting drvs.** `InsertDrvs` never replaces a resident node: its
in-memory state is current, while the DB row the eval service read may
lag. Newly inserted drvs have `Building`/`Buildable` normalized to
`Queued`, and dependencies that are not resident are loaded from the DB.
The LRU cache never evicts a non-terminal drv or a drv a non-terminal drv
depends on (it grows instead): the scheduler cannot work on a drv that is
not in the graph, and a referrer with an unknown dependency never looks
buildable.

### Build State Machine

```rust
pub enum DrvBuildState {
    Queued,                    // Initial state from eval
    Buildable,                 // All dependencies satisfied
    FailedRetry,               // First failure/retryable interrupt, will retry once
    Building,                  // Build in progress
    Completed(Success/Failure),// Terminal state
    Interrupted(kind),         // OutOfMemory | Timeout | Cancelled | ProcessDeath | SchedulerDeath
    TransitiveFailure,         // Blocked by failed dependency
    UnsatisfiableRequirements, // No builder offers the required system features
}
```

**State Transitions:**
```
Queued → Buildable         (all deps satisfied; dispatched once)
Buildable → Building       (claimed by a builder)
Building → Completed       (build finishes)
Building → FailedRetry     (first failure, or OOM/Timeout/ProcessDeath)
FailedRetry → Buildable    (retry dispatched; budget kept)
Building → Completed(Failure) (second failure, permanent)
Building → Interrupted     (Cancelled/SchedulerDeath; dependents → TransitiveFailure)
* → Completed(Success)     (substitution cache hit; not from Building)
Queued → TransitiveFailure (a dependency failed, also when the drv is seen after the failure)
TransitiveFailure → Queued (dependency fixed)
Queued → UnsatisfiableRequirements (no builder for its platform or features)
```

## Event Flows

### 1. GitHub PR Webhook → CI Completion

```
┌─────────────┐
│ GitHub      │ Push event / PR opened/synchronized
│ Webhook     │
└──────┬──────┘
       │
       ▼
┌─────────────────────────────────────────────────────────────┐
│ WebService → github/webhook/ (pull_requests.rs)            │
│ - Validate signature                                        │
│ - Check permissions & user approval                         │
│ - Store PR metadata in database                             │
└──────┬──────────────────────────────────────────────────────┘
       │
       │ GitTask::GitHubCheckout(PullRequest)
       ▼
┌─────────────────────────────────────────────────────────────┐
│ GitService (backend/server/src/git/mod.rs)                  │
│ - Clone/fetch repository                                    │
│ - Create worktrees for PR base and head SHAs                │
│ - Send the base's ReadGitHub first, then the head's         │
└──────┬──────────────────────────────────────────────────────┘
       │
       │ RepoTask::ReadGitHub { repo_path, ci_info, base }
       │ (head carries `base: BaseCheckout`; base/branch: None)
       ▼
┌─────────────────────────────────────────────────────────────┐
│ RepoReader (backend/server/src/ci/mod.rs)                   │
│ - Read .ekaci/config.json                                   │
│ - Dispatch jobs, checks, flake.checks                       │
└──────┬──────────────────────────────────────────────────────┘
       │
       ├─────────────────────────────────────┬─────────────────┐
       │                                     │                 │
       │ GitHubTask::CreateCIConfigureGate   │                 │
       │                                     │                 │
       ▼                                     ▼                 ▼
┌──────────────┐                    ┌─────────────┐  ┌────────────────┐
│ GitHubService│                    │ EvalService │  │ ChecksExecutor │
│ Create:      │                    │ (for jobs)  │  │ (for checks)   │
│ "EkaCI:      │                    └──────┬──────┘  └────────┬───────┘
│  Configure"  │                           │                   │
└──────────────┘                           │                   │
       │                                   │                   │
       │ GitHubTask::CompleteCIConfigureGate                   │
       │                                   │                   │
       │                                   ▼                   │
       │         See "Nix Evaluation Flow" below              │
       │         (eval gate completes right after eval)       │
       │                                   │                   │
       │                              Builds execute           │
       │                                   │                   │
       │                                   ▼                   ▼
       │         ┌───────────────────────────────────────────────┐
       │         │ All jobs of the jobset terminal (recorder)    │
       │         │ ChannelTask::JobsetComplete                   │
       │         │ (checks report via CheckComplete/CheckFailed) │
       │         └───────────────┬───────────────────────────────┘
       │                         │
       │                         ▼
       │         ┌───────────────────────────────────────────────┐
       │         │ Check auto-merge eligibility                  │
       │         │ GitHubTask::CheckAutoMerge (if enabled)       │
       │         └───────────────────────────────────────────────┘
       └───────────────────────────────────────────────────────────┘
```

#### Eval reconciliation (missed webhooks, lost messages)

The webhook paths (PRs above, merge groups) are edge-triggered: if the
server is down when the webhook arrives, or the queued tasks are lost
(they wait in in-memory channels, and a task is only journaled once its
service picks it up), the head is never evaluated. `EvalReconciler`
(`backend/server/src/github/reconciler/`) is the level-triggered backstop,
keyed by head commit SHA:

```
every 5 min (first pass 60s after startup), for each installed repo:
  heads = open PRs                              (pulls API)
        + live merge groups                     (refs gh-readonly-queue/<base>/pr-<n>-<sha>)
  skip what the webhook would skip: drafts, unpermitted branches,
    unapproved authors (require_approval / merge_queue_require_approval)
  head SHA has a GitHubJobSets row            → done
  GitHubPrEvalRequests.completed_at is set    → done (no jobs / eval failed)
  requested by this process < 2h ago          → in flight
  reconciler attempts ≥ 3                     → give up
  otherwise → GitTask::GitHubCheckout + record request (attempts + 1)
```

GitHub's REST API cannot list merge groups, but each live group is backed
by a `gh-readonly-queue/...` branch until it merges or is invalidated; the
ref name gives the base branch and PR number, the head commit gives the
parent (base) commit and author.

Both webhooks and the reconciler record the request in
`GitHubPrEvalRequests` when they queue a checkout. RepoReader (head with no
jobs configured) and EvalService (head eval failed) set `completed_at`.
Requests from before the current process started are never treated as in
flight, so anything lost on restart is re-queued on the first pass.

#### Channel promotion reconciliation

Channel promotion depends on events that can each be lost: the push to
the tracking branch, the `ChannelCheckout` it queues, the recorder's
`ChannelTask::JobsetComplete`, and the coalescer's pending SHA (held only
in memory). On each pass `EvalReconciler` also handles every GitHub channel
of the repo:

```
head      = tracking branch's current commit (GitHub git/ref API)
in_flight = channel's Evaluating ChannelPromotion row, if any
evaluate  = in_flight sha + head (unless head already has a terminal decision)
for each: no jobset and no eval in flight → GitTask::ChannelCheckout (same
          GitHubPrEvalRequests bookkeeping and 3-attempt limit as PRs)
if anything to do → ChannelTask::Reconcile { channel, tracking_head: head }
```

ChannelService handles `Reconcile` by re-evaluating the in-flight row
(promote / block / keep waiting, as on `JobsetComplete`) and then treating
`tracking_head` as an `EvaluatePush`. Both are idempotent: a decided head
is ignored, and a head behind an in-flight row becomes the pending SHA
again. An in-flight commit whose eval exhausted its attempts is logged as a
stuck channel; it needs manual intervention.

### 2. Nix Evaluation Flow

```
EvalTask::GithubJobPR(eval_job, ci_info)
       │
       ▼
┌─────────────────────────────────────────────────────────────┐
│ EvalService (backend/server/src/nix/mod.rs)                 │
│ - PR head only (nix/base_eval.rs): if the base jobset is    │
│   neither in the DB nor already sent, evaluate eval_job.base │
│   and send its CreateJobSet before evaluating the head      │
│ - Run: iets eval-jobs --show-input-drvs --meta {file}       │
│ - Parse NDJSON output stream                                │
│ - Extract derivations: { drvPath, outputs, system, ... }    │
└──────┬──────────────────────────────────────────────────────┘
       │
       ├────────────────────────┬─────────────────────────────┐
       │                        │                             │
       │ Create jobset in DB    │                             │
       ▼                        ▼                             ▼
GitHubTask::CreateJobSet    GraphCommand::InsertDrvs    IngressTask::EvalRequest
       │                        │                             │
       ▼                        ▼                             │
Create check runs for     Add nodes & edges to DAG            │
each drv:                 Track build states in memory        │
"{attr} / New|Changed"                                        │
       │                                                       │
       └───────────────────────────────────────────────────────┤
                                                               │
                          ▼────────────────────────────────────┘
                     See "Build Execution Flow" below
```

**Base before head.** A head jobset is diffed against its base jobset
(`sha = base_commit`, same job name) when it is inserted; with no base
jobset every head job is classified `New` and the whole job set is built.
The EvalService and GitHubService both process tasks one at a time in
order, so a base `CreateJobSet` sent before the head's is always inserted
first. The base's `GithubJobPR` normally runs before the head's; the head
re-checks and evaluates the base itself when the base was never sent (e.g.
a head task replayed from the journal). If the base cannot be evaluated the
head task fails rather than running against a missing base. A base whose
eval has errors still gets a jobset, which queues no builds.

**Stale head jobsets.** A commit's job is normally evaluated once
(`RepoReader::needs_eval`). A PR head jobset records the base it was diffed
against (`base_sha`); when a later event for the PR carries another base
(the base branch moved or the PR was retargeted), the stale head jobset is
deleted and the head is evaluated and diffed again.

#### Rebuild strategies (`backend/server/src/nix/strategy/`)

A job's `rebuild_strategy` (`.ekaci/config.json`) decides which of a PR's
rebuilt jobs are traversed and built. With `all` (the default) the head eval
traverses every job inside `run_eval_jobs`, as above. With `direct-referrers`
the head eval skips that traversal and `EvalService::plan_and_traverse` runs
after the eval-failure check:

```
EvalTask::GithubJobPR (head, rebuild_strategy = direct-referrers)
       │
       ▼
run_eval_jobs(traverse = false)
       │
       ▼
plan_and_traverse
  1. base jobset rows from the DB (`get_base_job_outputs`). The base was
     evaluated and its CreateJobSet sent first (see "Base before head"),
     but the GitHub service inserts it asynchronously, so this waits up to
     ~30s for the rows; falls back if still missing or if the base jobset
     was itself a PR head (`GitHubJobSets.base_sha`)
  2. `git diff --name-only base head` in the head worktree
  3. select_direct_referrers (pure):
       rebuilt  = jobs whose outputs hash differs from the base (or new)
       seeds    = rebuilt jobs that are new, edited (meta.position in the
                  diff), version-changed, or graph roots among rebuilt jobs
       selected = seeds ∪ rebuilt jobs with a seed in their direct inputDrvs
  4. batch_traverse(selected)   (every job on fallback)
       │
       ▼
GitHubTask::CreateJobSet { selected_jobs: Some(attrs) | None, .. }
       │   Job rows for unselected jobs get skipped = 1: excluded from
       │   dispatch, check runs, completion/failure gating, recorder
       │   lookups (`get_job_info_for_drv`) and the UI/MCP progress counts
       ▼
GitHubTask::CompleteCIEvalJob { summary: Some(markdown), .. }
           eval gate output: counts, seeds and reasons, or the fallback reason
```

Every evaluated job drv also gets an eval-only `Drv` row (`traversed = 0`) so
`Job` rows can reference it. Eval-only rows are skipped by `get_all_drvs`
(graph load on restart) and treated as unvisited by `already_visited_drv` and
the traversal's `fetch_drvs` (both use `get_traversed_drv`); a later traversal
that reaches them upgrades them to `traversed = 1`.

### 3. Build Execution Flow

```
IngressTask::EvalRequest(drv_id)
       │
       ▼
┌─────────────────────────────────────────────────────────────┐
│ IngressService (backend/server/src/scheduler/ingress.rs)    │
│ Step 0: Skip unless Queued or FailedRetry (already          │
│   dispatched, building or finished drvs are left alone)     │
│ Step 1: Check substitution (cache optimization)             │
│   Run: nix-store --realise --dry-run {drv_path}             │
│   Only this drv to build: record its deps whose outputs are │
│   available as cache hits, then go to step 2                │
└──────┬──────────────────────────────────────────────────────┘
       │
       ├─────────────────────┐
       │                     │
       │ Cache HIT           │ Cache MISS
       ▼                     ▼
RecorderTask              ┌──────────────────────────────────┐
{ drv, Completed }        │ Step 2: Check buildability       │
(skip build)              │   Query GraphService:             │
       │                  │   - All deps Completed(Success)? │
       │                  │   - A dep failed? → RecorderTask │
       │                  │     { TransitiveFailure } (block)│
       │                  │   - No builder for its platform  │
       │                  │     or features? → Unsatisfiable │
       │                  └────────┬─────────────────────────┘
       │                           │
       │                           │ Yes (buildable): CAS
       │                           │ Queued/FailedRetry→Buildable
       │                           ▼
       │                  ┌──────────────────────────────────┐
       │                  │ BuildQueue assigns to builder    │
       │                  │ - Match by system (x86_64, etc)  │
       │                  │ - Separate FOD builders          │
       │                  └────────┬─────────────────────────┘
       │                           │
       │                           │ BuildRequest(drv)
       │                           ▼
       │                  ┌──────────────────────────────────┐
       │                  │ Builder Thread                   │
       │                  │ CAS Buildable → Building, else   │
       │                  │ drop (stale/duplicate request)   │
       │                  │ Run: nix-build {drv_path}        │
       │                  │ Capture logs → logs/{drv}/build  │
       │                  └────────┬─────────────────────────┘
       │                           │
       │                           │ Exit code
       │                           ▼
       │                  ┌──────────────────────────────────┐
       │                  │ RecorderTask                     │
       │                  │ { drv, Completed(Success|Fail) } │
       │                  └────────┬─────────────────────────┘
       │                           │
       └───────────────────────────┘
                                   │
                      See "Build Recording Flow" below
```

### 4. Build Recording & Propagation Flow

```
RecorderTask { derivation, result }
       │
       ▼
┌─────────────────────────────────────────────────────────────┐
│ RecorderService (backend/server/src/scheduler/recorder/)    │
│ Step 1: Compare-and-set the drv's in-memory state           │
│   (transitions::next_state): a failure or interruption only │
│   applies to a Building drv; a stale result is ignored and  │
│   reported nowhere. Then persist it (PersistStates).        │
└──────┬──────────────────────────────────────────────────────┘
       │
       ├─────────────────────────┬────────────────────────────┐
       │                         │                            │
   SUCCESS PATH             FAILURE PATH                       │
       │                         │                            │
       ▼                         ▼                            │
┌──────────────────┐   ┌─────────────────────────┐            │
│ Execute hooks    │   │ Spend the retry budget  │            │
│ - Cachix push    │   │ (CachedNode::           │            │
│                  │   │  failed_attempts)       │            │
│ - Attic push     │   ├─ First failure:         │            │
│ - nix-copy       │   │   → FailedRetry         │            │
└────────┬─────────┘   │   → re-check(self)      │            │
         │             │      (immediate retry)  │            │
         │             │                         │            │
         ▼             ├─ Second failure:        │            │
┌──────────────────┐   │   → Completed(Failure)  │            │
│ Clear failures   │   │   → PropagateFailure    │            │
│ GraphCommand::   │   │      (block dependents) │            │
│ ClearFailure     │   └──────────┬──────────────┘            │
│                  │              │                           │
│ Unblock any drvs │              ▼                           │
│ that were        │   ┌─────────────────────────┐            │
│ TransitiveFail   │   │ GraphCommand::          │            │
└────────┬─────────┘   │ PropagateFailure(drv)   │            │
         │             │                         │            │
         │             │ Mark the dependents     │            │
         │             │ that need it (the walk  │            │
         │             │ stops at drvs that      │            │
         │             │ succeeded) as           │            │
         │             │ TransitiveFailure       │            │
         │             └──────────┬──────────────┘            │
         │                        │                           │
         ├────────────────────────┴───────────────────────────┤
         │                                                    │
         ▼                                                    │
┌─────────────────────────────────────────────────────────────┤
│ Re-queue dependents (if unblocked)                          │
│   For each dependent of this drv:                           │
│     BuildabilityQueue::push(dependent)                      │
└──────┬──────────────────────────────────────────────────────┘
       │
       ▼
┌─────────────────────────────────────────────────────────────┐
│ Update GitHub check runs                                    │
│   GitHubTask::UpdateBuildStatus { drv_id, status }          │
│   - in_progress → completed                                 │
│   - Set conclusion: success | failure | neutral             │
└──────┬──────────────────────────────────────────────────────┘
       │
       ▼
┌─────────────────────────────────────────────────────────────┐
│ Check jobset completion                                     │
│   If all jobs in jobset are terminal:                       │
│     - ChannelTask::JobsetComplete (release channels)        │
│     - No new/changed failures: GitHubTask::CheckAutoMerge   │
│   (The eval gate was already completed by EvalService.)     │
└──────┬──────────────────────────────────────────────────────┘
       │ (success: local build, or cache hit of a job)
       ▼
┌─────────────────────────────────────────────────────────────┐
│ Size check (background, scheduler/recorder/size_checks)     │
│   - nix path-info -r: output (NAR) + closure size           │
│   Local builds only:                                        │
│   - Persist on Drv, DrvRuntimeRefs, per-commit history,     │
│     DrvSizeBaselines (base-branch jobsets)                  │
│   - No baseline for a changed attr: measure the PR's        │
│     base-commit drv (local store / substituters)            │
│   - Compare with the base_branch baseline                   │
│   Jobs only (drv has check runs):                           │
│   - GitHubTask::ReportBuildSuccess { drv_id, report }       │
│       → check run output: output paths, sizes, closure      │
│         path counts, build time, baseline comparisons;      │
│         neutral with the warning if a threshold exceeded    │
└─────────────────────────────────────────────────────────────┘
```

**Jobsets with nothing to build.** The recorder only sees jobsets that a
build concludes. A PR jobset with nothing left to build (a docs-only PR,
every rebuilt job skipped by `rebuild_strategy`, or every job already
built) never gets such a build event, so `GitHubService::create_job_set`
checks it right after dispatch (`signal_if_concluded`) and sends
`GitHubTask::CheckAutoMerge` when it has already concluded without
failures. A jobset concluded by a fast build may be signalled twice; the
handler re-validates every gate, so that is harmless.

The size check is spawned after `UpdateBuildStatus` was sent, so its
build report is queued behind the success update in the same GitHub
batch queue and is not overwritten by it. Cache hits are measured in the
local store or a substituter (`.narinfo` only) and reported without being
compared. Coalesced gates keep their variant table and get no report.
`UpdateBuildStatusWithSizeWarnings` is no longer sent; its handler remains
for tasks already in the journal.

### 5. Custom Checks Flow (Parallel to Builds)

```
CheckTask { check_name, owner, repo, sha, config }
       │
       ▼
┌─────────────────────────────────────────────────────────────┐
│ ChecksExecutor (backend/server/src/services/checks.rs)      │
│ - Clone repo to temp directory                              │
│ - Execute command in the check sandbox (bwrap + landlock)   │
│   - Environment captured from the dev shell                 │
│   - Optional: filtered network access (allow_network)       │
│ - Capture stdout/stderr, exit code, duration                │
└──────┬──────────────────────────────────────────────────────┘
       │
       ├─────────────────────────┬────────────────────────────┐
       │                         │                            │
   Exit 0 (success)          Exit non-zero (failure)          │
       │                         │                            │
       ▼                         ▼                            │
GitHubTask::CheckComplete  GitHubTask::CheckFailed            │
       │                         │                            │
       └─────────────────────────┴────────────────────────────┤
                                                              │
                                                              ▼
                              ┌───────────────────────────────────┐
                              │ Store result in CheckResult table │
                              │ Update GitHub check run status    │
                              └───────────────────────────────────┘
```

## CI Gate Lifecycle

### Gate Types

| Gate Name | Created When | Purpose | Completion Trigger |
|-----------|--------------|---------|-------------------|
| `EkaCI: Configure` | RepoReader starts | Show config parsing | All jobs/checks dispatched |
| `EkaCI: Evaluate Job ({job})` | Eval starts | Show evaluation status | iets eval-jobs completes |
| `{attr} / New\|Changed ({job})` | Per-drv (or coalesced prefix group) after eval; eagerly below 500 gates, otherwise only on failure | Show individual build | Build completes or cache hit |
| `EkaCI: Check ({check_name})` | Custom check discovered | Show check execution | Check command finishes |
| `EkaCI: Approval Required (User: @{user})` | User not approved | Block CI until approval | Manual admin approval |
| `EkaCI: Dependency Changes` | Dependency diff computed | Show dependency changes | Immediately (informational) |
| `EkaCI: Change Summary` | Changes computed | Show package/rebuild changes | Immediately (informational) |
| `release/{channel}` | Channel evaluation | Promotion status | Promoted / Blocked / PushFailed / Skipped |

### Gate State Machine

```
GitHub Check Run States:
┌─────────┐      ┌─────────────┐      ┌───────────┐
│ queued  │ ───> │ in_progress │ ───> │ completed │
└─────────┘      └─────────────┘      └───────────┘
                                            │
                                            ├─ success
                                            ├─ failure
                                            ├─ neutral
                                            ├─ cancelled
                                            ├─ action_required
                                            ├─ timed_out
                                            └─ skipped

EKA-CI Gate Transitions:
1. CreateCIConfigureGate → queued
2. (RepoReader parses .ekaci/config.json)
3. CompleteCIConfigureGate → completed (success/failure)

1. CreateCIEvalJob → queued
2. (EvalService runs iets eval-jobs)
3. → in_progress (during evaluation)
4. CompleteCIEvalJob → completed (success); its optional `summary`
   becomes the gate's output (the rebuild strategy's selection)
   OR FailCIEvalJob → completed (failure)

1. CreateJobSet → creates multiple check runs (queued)
2. UpdateBuildStatus(Building) → in_progress
3. UpdateBuildStatus(Completed) → completed (success/failure/neutral)
```

## Dependency Graph Operations

### GraphService Responsibilities

The `GraphService` maintains an **in-memory directed acyclic graph (DAG)** of derivations and their dependencies. This provides O(1) lookups for build state queries, which would be expensive in SQL.

**Key Operations:**

```
InsertDrvs { drvs, refs }
  - Add new nodes (resident ones keep their live state)
  - Add edges for dependencies, load non-resident dependencies
  - New nodes start in their DB state, Building/Buildable → Queued

PersistStates { drvs }
  - Write the drvs' current shared-view state to the indexes and DB now
  - Scheduler transitions themselves are compare-and-set operations on
    the shared view (GraphServiceHandle::transition), written behind

UpdateState { drv_id, new_state }
  - Force a state, whatever the current one (tests and admin use only)

PropagateFailure { failed_drv }
  - BFS traversal of the dependents that need failed_drv
  - Mark them TransitiveFailure (compare-and-set, immune states kept)
  - Record relationships in DB (TransitiveFailure table)

BlockOnFailedDeps { drv_id }
  - A Queued drv with a failed (or blocked) dependency, seen after the
    failure was propagated: block it and the drvs that need it on the
    dependency's root failures

ClearFailure { formerly_failed }
  - Query DB for blocked drvs
  - Check if all their deps are now successful
  - If yes, transition back to Queued
  - Delete from TransitiveFailure

GetBuildableDrvs { }
  - Return all drvs in Buildable state (after writing pending changes)

ReverseReachableFromSet { seeds }
  - Compute impact of changes
  - Used for change summaries
```

### Failure Propagation Algorithm

```
When drv X fails permanently (FailedRetry → Completed(Failure), or a non-retryable Interrupted):

1. GraphService::PropagateFailure(X)
2. Perform BFS traversal: X → dependents → transitive dependents,
   not walking through drvs that already succeeded (a cache hit whose
   build inputs were never built does not need X, nor do its dependents)
3. For each reached drv Y not in an immune state
   (Completed(_), UnsatisfiableRequirements):
     Y.state ← TransitiveFailure   (compare-and-set)
4. Persist: INSERT INTO TransitiveFailure (failed_drv, drv_referrer)
   and the blocked drvs' states
5. Return set of blocked drvs

A drv first seen after X failed (a later eval's closure contains X) is
found by ingress (or the startup re-check / sweep) and blocked through
RecorderTask { TransitiveFailure } → GraphCommand::BlockOnFailedDeps.

The recorder reports the blocked drvs too (`forge_notify.rs`): those with
GitHub check runs get `UpdateBuildStatus { TransitiveFailure }`, and the
jobsets of blocked jobs are checked for completion and reported to
GitLab/Gitea (`db::github::blocked`).
```

### Success Propagation Algorithm

```
When drv X succeeds (any → Completed(Success)):

1. GraphService::ClearFailure(X)
2. Query: SELECT drv_referrer FROM TransitiveFailure WHERE failed_drv = X
3. For each blocked drv Y:
     If ALL of Y's deps are Completed(Success):
       Y.state ← Queued
       BuildabilityQueue::push(Y)
4. DELETE FROM TransitiveFailure WHERE failed_drv = X
```

## Message Flow Patterns

### Pattern 1: Request → Process → Record → Notify

Most build operations follow this pattern:

```
1. Request: IngressTask::EvalRequest(drv)
2. Process: IngressService checks → BuildQueue executes
3. Record:  RecorderTask persists result
4. Notify:  GitHubTask updates check runs, WebSocket broadcasts
```

### Pattern 2: Multi-Phase Gates

CI gates progress through multiple phases:

```
1. Create:   GitHubTask::CreateCIEvalJob → "queued"
2. Update:   (during processing, optional) → "in_progress"
3. Complete: GitHubTask::CompleteCIEvalJob → "completed (success/failure)"
```

### Pattern 3: Fan-out on Completion

When a build completes, it triggers multiple downstream actions:

```
RecorderTask
  ├─ Update database
  ├─ Update graph state
  ├─ Execute hooks (cache push)
  ├─ Update GitHub check runs
  ├─ Clear or propagate failures
  ├─ Re-queue dependents (BuildabilityQueue::push × N)
  ├─ Broadcast WebSocket event
  └─ Check jobset completion
```

## Improvement Notes

### Current Gaps

1. **GitLab/Gitea Support** - Experimental: MR/PR evaluation and commit statuses go through the shared pipeline, but checks, skills, flake outputs, passthru.tests, per-package statuses, change summaries, the eval reconciler and channel promotion are still GitHub-only.

2. **Implicit Retry Logic** - `FailedRetry` state leads to retry via `CheckBuildable`, but there's no explicit "RetryBuild" message type. Could be clearer.

3. **No Idempotency Tokens** - Duplicate webhook deliveries could trigger duplicate work. Consider adding idempotency keys to prevent reprocessing.

4. **Journal covers only in-flight tasks** - A task is journaled when its service dequeues it, so tasks waiting in a channel are lost on restart. PR, merge-queue and channel-promotion evaluation is recovered by `EvalReconciler`. Journal entries are dropped after 3 replays (`MAX_REPLAY_ATTEMPTS`) so a task that hangs or always fails cannot block its service on every start.

### Potential Enhancements

**Unified Forge Abstraction**
- Replace separate `GitHubTask`, `GitLabTask`, `GiteaTask` with unified `ForgeTask` enum
- Use trait-based dispatch: `ForgeAdapter::create_gate()`, `update_status()`, etc.
- Reduces code duplication, makes adding new forges easier

**Event Sourcing**
- Introduce `LifecycleEvent` enum for all state transitions
- Persist events for auditability and debugging
- Enables replaying builds, understanding failure history

**Saga Pattern for Multi-Step Workflows**
- PR check creation → eval → builds → completion is a multi-step saga
- Add explicit saga coordinator with rollback capability
- Handle partial failures gracefully

**Priority Queues**
- Not all builds are equal priority
- PRs targeting `main` could be prioritized over feature branches
- User-triggered rebuilds could be prioritized over automated ones

**Dead Letter Queue**
- If a service panics processing a message, it's lost
- Add DLQ for failed message processing
- Enables manual inspection and retry

### Code References for Deep Dives

- Webhook handling: `backend/server/src/github/webhook/pull_requests.rs::handle_github_pr()`
- Build execution: `backend/server/src/scheduler/build/builder_thread.rs`
- State propagation: `backend/server/src/scheduler/recorder/request_handler.rs::handle_recorder_request()`
- Graph operations: `backend/graph/src/service/` (crate `graph`)
- CI config parsing: `backend/server/src/ci/mod.rs::process_github_repo_config()`
- Eval orchestration: `backend/server/src/nix/mod.rs::handle_task()`

---

**Document Version:** 2026-05-02
**Last Updated:** Initial creation based on codebase analysis
