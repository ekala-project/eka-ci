// EkaCI Formal Specification
// Models the build state machine, dependency graph, scheduler pipeline,
// and failure propagation logic of the EkaCI Nix CI system.
//
// Key invariants verified:
//   - No drv builds before all dependencies succeed
//   - Transitive failures propagate correctly
//   - Retry logic: exactly one automatic retry before permanent failure
//     (applies to both Completed(Failure) and retryable interruptions)
//   - Clearing a failure unblocks dependents iff no other blockers remain
//   - Terminal states are never re-entered
//   - Non-retryable interruptions (Cancelled, SchedulerDeath) propagate
//     TransitiveFailure to dependents immediately
//   - FailedRetry is preserved through crash recovery (retry budget not reset)
//   - Eval-only drvs (jobs skipped by selective traversal) are never loaded
//     into the graph or scheduled, including across crash recovery
//   - A drv is built by at most one build at a time, and Building means a
//     build is running (no duplicate nix-builds, no phantom Building)
//   - Every Buildable drv is in the build queue: a drv is dispatched once
//     per Queued/FailedRetry -> Buildable transition, and never lost
//
// Every scheduler transition is a compare-and-set on the drv's current
// state: ingress dispatches only Queued or FailedRetry drvs, the builder
// starts only Buildable ones, and the recorder applies a failure only to a
// Building drv. Re-checks, sweeps and duplicate queue entries are
// therefore harmless.

module ekaci {

  // ─── Types ───────────────────────────────────────────────────────────

  type DrvId = str

  type BuildResult = Success | Failure

  type InterruptKind =
    | OutOfMemory
    | Timeout
    | Cancelled
    | ProcessDeath
    | SchedulerDeath

  type BuildState =
    | Queued
    | Buildable
    | FailedRetry
    | Building
    | Completed(BuildResult)
    | Interrupted(InterruptKind)
    | TransitiveFailure
    | UnsatisfiableRequirements

  type JobDifference = New | Changed | Removed

  // A derivation node in the build graph.
  // blocking_failures: set of DrvIds whose permanent failure blocks this drv.
  // build_attempts: how many build attempts have been made (0, 1, or 2).
  type DrvNode = {
    id: DrvId,
    state: BuildState,
    is_fod: bool,
    system: str,
    blocking_failures: Set[DrvId],
    build_attempts: int,
  }

  // ─── State ───────────────────────────────────────────────────────────

  // `nodes` is the complete dependency graph. The implementation holds
  // only an LRU-bounded cache of it in memory and falls back to the
  // database for evicted drvs (failure propagation, blocker recovery on
  // reload), so cache eviction is not modelled.
  var nodes: DrvId -> DrvNode
  var deps: DrvId -> Set[DrvId]
  var referrers: DrvId -> Set[DrvId]
  var failed_drvs: Set[DrvId]
  var transitive_failure_map: DrvId -> Set[DrvId]
  // `ingress_queue` stands for all pending ingress work: eval requests
  // (the implementation's EvalQueue, fed by the forge services when they
  // dispatch a jobset) and buildability re-checks (BuildabilityQueue, fed
  // by the recorder and the sweep). Both are deduplicated sets that never
  // drop an entry and never block the producer. That is what makes adding
  // to this set an unconditional step here: in the implementation a
  // blocking producer closed the wait cycle ingress -> recorder -> forge
  // service -> ingress, and nothing was built once the channels filled.
  // A build success re-checks only the drvs it unblocks (see
  // `build_complete`); it does not re-queue the rest of the jobset.
  var ingress_queue: Set[DrvId]
  // Drvs dispatched to the builders and not yet started. The
  // implementation's pipeline may hold stale duplicate entries for a drv;
  // the builder drops every entry whose drv is not Buildable
  // (`drop_stale_build`), so a set is a faithful abstraction.
  var build_queue: Set[DrvId]
  // Drvs with a nix-build process in flight. A build exists only between
  // `start_build` and `build_complete`/`build_interrupted`.
  var running: Set[DrvId]
  var recorder_queue: Set[(DrvId, BuildState)]
  // Drvs recorded by evaluation (job rows in the DB) that were never
  // traversed into the dependency graph, e.g. jobs skipped by the
  // "direct-referrers" rebuild strategy. They are persisted with
  // traversed = 0 and must never be loaded into the graph or scheduled,
  // including after a restart.
  var eval_only: Set[DrvId]

  // ─── Pure Helpers ────────────────────────────────────────────────────

  // Whether an interruption kind is transient and should be retried.
  // Timeout, OOM, ProcessDeath → retryable (up to 2 attempts).
  // Cancelled, SchedulerDeath → non-retryable (propagate immediately).
  pure def is_retryable(k: InterruptKind): bool = match k {
    | OutOfMemory => true
    | Timeout => true
    | ProcessDeath => true
    | Cancelled => false
    | SchedulerDeath => false
  }

  // Whether a state is terminal for scheduling purposes.
  // Terminal states are never re-entered by the scheduler.
  pure def is_terminal(s: BuildState): bool = match s {
    | Completed(_) => true
    | TransitiveFailure => true
    | Interrupted(_) => true
    | UnsatisfiableRequirements => true
    | _ => false
  }

  // Whether a state is immune to failure propagation.
  // TransitiveFailure can accumulate multiple blockers so is NOT immune.
  // Only truly completed or unsatisfiable states are immune.
  pure def is_propagation_immune(s: BuildState): bool = match s {
    | Completed(Success) => true
    | Completed(Failure) => true
    | UnsatisfiableRequirements => true
    | _ => false
  }

  // Whether all dependencies of drv `d` are Completed(Success).
  pure def is_buildable(
    d: DrvId,
    dep_map: DrvId -> Set[DrvId],
    node_map: DrvId -> DrvNode
  ): bool = {
    if (not(dep_map.keys().contains(d))) false
    else dep_map.get(d).forall(dep_id =>
      if (not(node_map.keys().contains(dep_id))) false
      else node_map.get(dep_id).state == Completed(Success)
    )
  }

  // Compute all transitive dependents of a drv (BFS via referrers).
  pure def transitive_dependents(
    root: DrvId,
    ref_map: DrvId -> Set[DrvId]
  ): Set[DrvId] = {
    val seed = if (ref_map.keys().contains(root)) ref_map.get(root) else Set()
    0.to(19).fold(seed, (acc, _) =>
      acc.union(acc.fold(Set(), (inner, d) =>
        if (ref_map.keys().contains(d)) inner.union(ref_map.get(d))
        else inner
      ))
    )
  }

  // The drvs a failure of `root` blocks: its transitive dependents that
  // need it. A drv that already succeeded (e.g. a cache hit whose build
  // deps were never built) has its outputs, so neither it nor anything
  // reached only through it needs `root`; propagation stops there.
  // Propagating through it used to mark drvs TransitiveFailure while they
  // were building with every dependency succeeded.
  pure def blocked_dependents(
    root: DrvId,
    ref_map: DrvId -> Set[DrvId],
    node_map: DrvId -> DrvNode
  ): Set[DrvId] = {
    val seed = (if (ref_map.keys().contains(root)) ref_map.get(root) else Set())
      .filter(d => not(node_map.keys().contains(d)) or node_map.get(d).state != Completed(Success))
    0.to(19).fold(seed, (acc, _) =>
      acc.union(acc.fold(Set(), (inner, d) =>
        if (ref_map.keys().contains(d))
          inner.union(ref_map.get(d).filter(r =>
            not(node_map.keys().contains(r)) or node_map.get(r).state != Completed(Success)
          ))
        else inner
      ))
    )
  }

  // The permanent failures blocking drv `d` through its direct deps: a
  // failed dep itself, or the blockers of a transitively failed dep.
  pure def failed_roots(
    d: DrvId,
    dep_map: DrvId -> Set[DrvId],
    node_map: DrvId -> DrvNode,
    failed: Set[DrvId]
  ): Set[DrvId] = {
    val ds = if (dep_map.keys().contains(d)) dep_map.get(d) else Set()
    ds.fold(Set(), (acc, dep) =>
      if (failed.contains(dep)) acc.union(Set(dep))
      else if (node_map.keys().contains(dep) and node_map.get(dep).state == TransitiveFailure)
        acc.union(node_map.get(dep).blocking_failures)
      else acc
    )
  }

  // Remove a key from a map (Quint has no built-in mapRemove).
  pure def map_remove(m: DrvId -> Set[DrvId], k: DrvId): DrvId -> Set[DrvId] =
    m.keys().filter(key => key != k).mapBy(key => m.get(key))

  // ─── Unchanged-state helper ──────────────────────────────────────────

  action unchanged: bool = all {
    nodes' = nodes,
    deps' = deps,
    referrers' = referrers,
    failed_drvs' = failed_drvs,
    transitive_failure_map' = transitive_failure_map,
    ingress_queue' = ingress_queue,
    build_queue' = build_queue,
    running' = running,
    recorder_queue' = recorder_queue,
    eval_only' = eval_only,
  }

  // ─── Initial State ──────────────────────────────────────────────────

  action init: bool = all {
    nodes' = Map(),
    deps' = Map(),
    referrers' = Map(),
    failed_drvs' = Set(),
    transitive_failure_map' = Map(),
    ingress_queue' = Set(),
    build_queue' = Set(),
    running' = Set(),
    recorder_queue' = Set(),
    eval_only' = Set(),
  }

  // ─── Actions ─────────────────────────────────────────────────────────

  // Evaluation discovers a new drv and its dependencies.
  action eval_discover(
    drv: DrvId,
    system: str,
    is_fod: bool,
    dependencies: Set[DrvId]
  ): bool = all {
    not(nodes.keys().contains(drv)),
    dependencies.forall(d => nodes.keys().contains(d)),
    val new_node = {
      id: drv,
      state: Queued,
      is_fod: is_fod,
      system: system,
      blocking_failures: Set(),
      build_attempts: 0,
    }
    all {
      nodes' = nodes.put(drv, new_node),
      deps' = deps.put(drv, dependencies),
      referrers' = dependencies.fold(referrers, (acc, dep) =>
        val existing = if (acc.keys().contains(dep)) acc.get(dep) else Set()
        acc.put(dep, existing.union(Set(drv)))
      ),
      ingress_queue' = ingress_queue.union(Set(drv)),
      failed_drvs' = failed_drvs,
      transitive_failure_map' = transitive_failure_map,
      build_queue' = build_queue,
      recorder_queue' = recorder_queue,
      // Traversal promotes a previously eval-only drv into the graph.
      eval_only' = eval_only.exclude(Set(drv)),
      running' = running,
    }
  }

  action eval_discover_leaf(drv: DrvId, system: str, is_fod: bool): bool =
    eval_discover(drv, system, is_fod, Set())

  // Evaluation records a job drv without traversing it (selective
  // traversal skipped it). Nothing enters the graph or any queue.
  action eval_record(drv: DrvId): bool = all {
    not(nodes.keys().contains(drv)),
    eval_only' = eval_only.union(Set(drv)),
    running' = running,
    nodes' = nodes,
    deps' = deps,
    referrers' = referrers,
    failed_drvs' = failed_drvs,
    transitive_failure_map' = transitive_failure_map,
    ingress_queue' = ingress_queue,
    build_queue' = build_queue,
    recorder_queue' = recorder_queue,
  }

  // Ingress processes a drv: checks buildability and routes accordingly.
  //
  // Only a Queued or FailedRetry drv is dispatched (compare-and-set to
  // Buildable). A Buildable drv is already in the build queue and a
  // Building one is being built, so a re-check of either is a no-op:
  // re-dispatching them is what started duplicate nix-builds of one drv,
  // which then blocked on the store lock until the no-output timeout and
  // were recorded as failures. Terminal drvs are never re-entered.
  //
  // FailedRetry -> Buildable keeps `build_attempts`, so the retry budget
  // survives dispatch. Dispatch is lossless (a blocking send to the
  // accumulating build queue), so a Buildable drv is never stranded.
  //
  // A Queued drv with a failed dependency is blocked on the dependency's
  // permanent failures. Propagation only reaches the dependents a drv has
  // when it fails, so a drv discovered later (a new eval whose closure
  // contains a drv that already failed) would otherwise wait forever. The
  // implementation hands it to the recorder, which blocks it and reports
  // it like any other transitive failure.
  action ingress_process(drv: DrvId): bool = all {
    ingress_queue.contains(drv),
    nodes.keys().contains(drv),
    val node = nodes.get(drv)
    val dispatchable = or(node.state == Queued, node.state == FailedRetry)
    val roots = failed_roots(drv, deps, nodes, failed_drvs)
    if (dispatchable and is_buildable(drv, deps, nodes)) all {
      nodes' = nodes.put(drv, { ...node, state: Buildable }),
      build_queue' = build_queue.union(Set(drv)),
      ingress_queue' = ingress_queue.exclude(Set(drv)),
      deps' = deps,
      referrers' = referrers,
      failed_drvs' = failed_drvs,
      transitive_failure_map' = transitive_failure_map,
      running' = running,
      recorder_queue' = recorder_queue,
      eval_only' = eval_only,
    }
    else if (node.state == Queued and roots.size() > 0) {
      // Block the drv and, as propagation would have, the drvs that need it.
      val blocked = Set(drv).union(blocked_dependents(drv, referrers, nodes))
        .filter(b => nodes.keys().contains(b) and not(is_propagation_immune(nodes.get(b).state)))
      all {
      nodes' = blocked.fold(nodes, (acc, b) =>
        val bnode = acc.get(b)
        acc.put(b, {
          ...bnode,
          state: TransitiveFailure,
          blocking_failures: bnode.blocking_failures.union(roots),
        })
      ),
      transitive_failure_map' = roots.fold(transitive_failure_map, (acc, f) =>
        val existing = if (acc.keys().contains(f)) acc.get(f) else Set()
        acc.put(f, existing.union(blocked))
      ),
      ingress_queue' = ingress_queue.exclude(Set(drv)),
      deps' = deps,
      referrers' = referrers,
      failed_drvs' = failed_drvs,
      build_queue' = build_queue.exclude(blocked),
      running' = running,
      recorder_queue' = recorder_queue,
      eval_only' = eval_only,
      }
    }
    else all {
      // Not dispatchable (already dispatched, building or terminal) or
      // not yet buildable: dequeue and wait for deps to complete.
      ingress_queue' = ingress_queue.exclude(Set(drv)),
      nodes' = nodes,
      deps' = deps,
      referrers' = referrers,
      failed_drvs' = failed_drvs,
      transitive_failure_map' = transitive_failure_map,
      build_queue' = build_queue,
      running' = running,
      recorder_queue' = recorder_queue,
      eval_only' = eval_only,
    }
  }

  // Periodic sweep: find Queued or FailedRetry drvs whose deps are all
  // Completed(Success), and Queued drvs with a failed dep (to be blocked),
  // and re-enqueue them to ingress (the implementation
  // pushes them into the BuildabilityQueue rather than handling them inline,
  // so a large sweep never stalls ingress). Re-checks are never dropped
  // (see inv_buildable_check_pending), so this is only a safety net.
  //
  // Buildable drvs are not swept: they are already in the build queue
  // (inv_buildable_dispatched). Sweeping them re-dispatched every queued
  // drv once a minute.
  action sweep_buildable(drv: DrvId): bool = all {
    nodes.keys().contains(drv),
    val s = nodes.get(drv).state
    or(
      or(s == Queued, s == FailedRetry) and is_buildable(drv, deps, nodes),
      s == Queued and failed_roots(drv, deps, nodes, failed_drvs).size() > 0
    ),
    not(ingress_queue.contains(drv)),
    ingress_queue' = ingress_queue.union(Set(drv)),
    nodes' = nodes,
    deps' = deps,
    referrers' = referrers,
    failed_drvs' = failed_drvs,
    transitive_failure_map' = transitive_failure_map,
    build_queue' = build_queue,
    running' = running,
    recorder_queue' = recorder_queue,
    eval_only' = eval_only,
  }

  // Any drv may be re-checked at any time: the forge re-dispatch loop
  // re-queues a jobset's unfinished jobs every few minutes whatever their
  // state, a dependency can report success more than once, and startup
  // re-checks overlap with pending work. Correctness must not depend on
  // when, or how often, re-checks arrive.
  action spurious_recheck(drv: DrvId): bool = all {
    nodes.keys().contains(drv),
    ingress_queue' = ingress_queue.union(Set(drv)),
    nodes' = nodes,
    deps' = deps,
    referrers' = referrers,
    failed_drvs' = failed_drvs,
    transitive_failure_map' = transitive_failure_map,
    build_queue' = build_queue,
    running' = running,
    recorder_queue' = recorder_queue,
    eval_only' = eval_only,
  }

  // Builder picks up a drv and starts building it: a compare-and-set from
  // Buildable to Building. An entry for a drv in any other state is stale
  // (cache hit, transitive failure, or a duplicate entry for a drv that
  // is already building) and is dropped by `drop_stale_build`.
  action start_build(drv: DrvId): bool = all {
    build_queue.contains(drv),
    nodes.keys().contains(drv),
    nodes.get(drv).state == Buildable,
    nodes' = nodes.put(drv, { ...nodes.get(drv), state: Building }),
    build_queue' = build_queue.exclude(Set(drv)),
    running' = running.union(Set(drv)),
    deps' = deps,
    referrers' = referrers,
    failed_drvs' = failed_drvs,
    transitive_failure_map' = transitive_failure_map,
    ingress_queue' = ingress_queue,
    recorder_queue' = recorder_queue,
    eval_only' = eval_only,
  }

  // Stale build_queue entry: drv state changed since enqueue (e.g. cache hit
  // or transitive failure). Silently drop from queue.
  action drop_stale_build(drv: DrvId): bool = all {
    build_queue.contains(drv),
    nodes.keys().contains(drv),
    nodes.get(drv).state != Buildable,
    build_queue' = build_queue.exclude(Set(drv)),
    nodes' = nodes,
    deps' = deps,
    referrers' = referrers,
    failed_drvs' = failed_drvs,
    transitive_failure_map' = transitive_failure_map,
    ingress_queue' = ingress_queue,
    running' = running,
    recorder_queue' = recorder_queue,
    eval_only' = eval_only,
  }

  // A running build completes: send the result to the recorder.
  action build_complete(drv: DrvId, result: BuildResult): bool = all {
    running.contains(drv),
    all {
      recorder_queue' = recorder_queue.union(Set((drv, Completed(result)))),
      running' = running.exclude(Set(drv)),
      eval_only' = eval_only,
      nodes' = nodes,
      deps' = deps,
      referrers' = referrers,
      failed_drvs' = failed_drvs,
      transitive_failure_map' = transitive_failure_map,
      ingress_queue' = ingress_queue,
      build_queue' = build_queue,
    }
  }

  // A running build is interrupted (timeout, OOM, etc).
  action build_interrupted(drv: DrvId, kind: InterruptKind): bool = all {
    running.contains(drv),
    all {
      recorder_queue' = recorder_queue.union(Set((drv, Interrupted(kind)))),
      running' = running.exclude(Set(drv)),
      eval_only' = eval_only,
      nodes' = nodes,
      deps' = deps,
      referrers' = referrers,
      failed_drvs' = failed_drvs,
      transitive_failure_map' = transitive_failure_map,
      ingress_queue' = ingress_queue,
      build_queue' = build_queue,
    }
  }

  // A failure or interruption for a drv that is no longer Building is
  // stale and dropped, e.g. the build of a drv that a cache hit already
  // completed. The recorder decides from the state the builder set (the
  // in-memory compare-and-set), never from a lagging DB copy, so a fresh
  // result always finds its drv Building.
  action drop_stale_result(drv: DrvId, result: BuildState): bool = all {
    recorder_queue.contains((drv, result)),
    result != Completed(Success),
    nodes.keys().contains(drv),
    nodes.get(drv).state != Building,
    recorder_queue' = recorder_queue.exclude(Set((drv, result))),
    nodes' = nodes,
    deps' = deps,
    referrers' = referrers,
    failed_drvs' = failed_drvs,
    transitive_failure_map' = transitive_failure_map,
    ingress_queue' = ingress_queue,
    build_queue' = build_queue,
    running' = running,
    eval_only' = eval_only,
  }

  // Recorder processes a success result.
  action record_success(drv: DrvId): bool = all {
    recorder_queue.contains((drv, Completed(Success))),
    nodes.keys().contains(drv),
    val node = nodes.get(drv)
    val updated_node = { ...node, state: Completed(Success) }
    val was_failed = failed_drvs.contains(drv)
    val blocked_set =
      if (was_failed and transitive_failure_map.keys().contains(drv))
        transitive_failure_map.get(drv)
      else Set()
    val unblocked = blocked_set.filter(blocked_id =>
      nodes.keys().contains(blocked_id) and
      nodes.get(blocked_id).blocking_failures == Set(drv)
    )
    val cleared_nodes =
      if (was_failed)
        blocked_set.fold(
          nodes.put(drv, updated_node),
          (acc, blocked_id) =>
            if (acc.keys().contains(blocked_id)) {
              val bnode = acc.get(blocked_id)
              val new_blockers = bnode.blocking_failures.exclude(Set(drv))
              val new_state = if (new_blockers.size() == 0) Queued else bnode.state
              acc.put(blocked_id, { ...bnode, blocking_failures: new_blockers, state: new_state })
            }
            else acc
        )
      else nodes.put(drv, updated_node)
    val direct_refs =
      if (referrers.keys().contains(drv)) referrers.get(drv) else Set()
    // Only re-queue non-terminal referrers
    val non_terminal_refs = direct_refs.filter(r =>
      cleared_nodes.keys().contains(r) and not(is_terminal(cleared_nodes.get(r).state))
    )
    val recheck_set = non_terminal_refs.union(unblocked)
    all {
      nodes' = cleared_nodes,
      failed_drvs' = if (was_failed) failed_drvs.exclude(Set(drv)) else failed_drvs,
      transitive_failure_map' =
        if (was_failed and transitive_failure_map.keys().contains(drv))
          map_remove(transitive_failure_map, drv)
        else transitive_failure_map,
      ingress_queue' = ingress_queue.union(recheck_set),
      recorder_queue' = recorder_queue.exclude(Set((drv, Completed(Success)))),
      eval_only' = eval_only,
      running' = running,
      deps' = deps,
      referrers' = referrers,
      // Remove from build queue if present (cache hit before builder pickup)
      build_queue' = build_queue.exclude(Set(drv)),
    }
  }

  // Recorder processes a failure result - first attempt.
  // Building -> FailedRetry, re-queue for retry.
  action record_failure_first(drv: DrvId): bool = all {
    recorder_queue.contains((drv, Completed(Failure))),
    nodes.keys().contains(drv),
    nodes.get(drv).state == Building,
    nodes.get(drv).build_attempts < 1,
    nodes' = nodes.put(drv, {
      ...nodes.get(drv),
      state: FailedRetry,
      build_attempts: nodes.get(drv).build_attempts + 1,
    }),
    ingress_queue' = ingress_queue.union(Set(drv)),
    recorder_queue' = recorder_queue.exclude(Set((drv, Completed(Failure)))),
    eval_only' = eval_only,
    running' = running,
    deps' = deps,
    referrers' = referrers,
    failed_drvs' = failed_drvs,
    transitive_failure_map' = transitive_failure_map,
    build_queue' = build_queue,
  }

  // Recorder processes a failure result - second attempt (permanent).
  // FailedRetry -> Completed(Failure) + propagate transitive failures.
  action record_failure_permanent(drv: DrvId): bool = all {
    recorder_queue.contains((drv, Completed(Failure))),
    nodes.keys().contains(drv),
    nodes.get(drv).state == Building,
    nodes.get(drv).build_attempts >= 1,
    val cur = nodes.get(drv)
    val blocked = blocked_dependents(drv, referrers, nodes)
    val blocked_nodes = blocked.fold(
      nodes.put(drv, { ...cur, state: Completed(Failure), build_attempts: cur.build_attempts + 1 }),
      (acc, blocked_id) =>
        if (acc.keys().contains(blocked_id)) {
          val bnode = acc.get(blocked_id)
          if (not(is_propagation_immune(bnode.state)))
            acc.put(blocked_id, {
              ...bnode,
              state: TransitiveFailure,
              blocking_failures: bnode.blocking_failures.union(Set(drv)),
            })
          else acc
        }
        else acc
    )
    all {
      nodes' = blocked_nodes,
      failed_drvs' = failed_drvs.union(Set(drv)),
      transitive_failure_map' = transitive_failure_map.put(drv, blocked),
      recorder_queue' = recorder_queue.exclude(Set((drv, Completed(Failure)))),
      eval_only' = eval_only,
      running' = running,
      deps' = deps,
      referrers' = referrers,
      ingress_queue' = ingress_queue,
      // Remove failed drv + blocked drvs from build queue
      build_queue' = build_queue.exclude(blocked).exclude(Set(drv)),
    }
  }

  // ── Interrupted build handling ───────────────────────────────────────
  //
  // Retryable interruptions (Timeout, OOM, ProcessDeath) use the same
  // two-attempt retry budget as Completed(Failure):
  //   - First attempt  → FailedRetry, re-queue via ingress
  //   - Second attempt → Completed(Failure) + propagate TransitiveFailure
  //
  // Non-retryable interruptions (Cancelled, SchedulerDeath) record the
  // Interrupted state on the drv and immediately propagate
  // TransitiveFailure to all transitive dependents.

  // Retryable interruption, first attempt → FailedRetry + re-queue.
  action record_interrupted_retryable_first(drv: DrvId, kind: InterruptKind): bool = all {
    recorder_queue.contains((drv, Interrupted(kind))),
    nodes.keys().contains(drv),
    is_retryable(kind),
    nodes.get(drv).state == Building,
    nodes.get(drv).build_attempts < 1,
    nodes' = nodes.put(drv, {
      ...nodes.get(drv),
      state: FailedRetry,
      build_attempts: nodes.get(drv).build_attempts + 1,
    }),
    ingress_queue' = ingress_queue.union(Set(drv)),
    recorder_queue' = recorder_queue.exclude(Set((drv, Interrupted(kind)))),
    eval_only' = eval_only,
    running' = running,
    deps' = deps,
    referrers' = referrers,
    failed_drvs' = failed_drvs,
    transitive_failure_map' = transitive_failure_map,
    build_queue' = build_queue,
  }

  // Retryable interruption, second attempt → Completed(Failure) + propagate.
  action record_interrupted_retryable_permanent(drv: DrvId, kind: InterruptKind): bool = all {
    recorder_queue.contains((drv, Interrupted(kind))),
    nodes.keys().contains(drv),
    is_retryable(kind),
    nodes.get(drv).state == Building,
    nodes.get(drv).build_attempts >= 1,
    val cur = nodes.get(drv)
    val blocked = blocked_dependents(drv, referrers, nodes)
    val blocked_nodes = blocked.fold(
      nodes.put(drv, { ...cur, state: Completed(Failure), build_attempts: cur.build_attempts + 1 }),
      (acc, blocked_id) =>
        if (acc.keys().contains(blocked_id)) {
          val bnode = acc.get(blocked_id)
          if (not(is_propagation_immune(bnode.state)))
            acc.put(blocked_id, {
              ...bnode,
              state: TransitiveFailure,
              blocking_failures: bnode.blocking_failures.union(Set(drv)),
            })
          else acc
        }
        else acc
    )
    all {
      nodes' = blocked_nodes,
      failed_drvs' = failed_drvs.union(Set(drv)),
      transitive_failure_map' = transitive_failure_map.put(drv, blocked),
      recorder_queue' = recorder_queue.exclude(Set((drv, Interrupted(kind)))),
      eval_only' = eval_only,
      running' = running,
      deps' = deps,
      referrers' = referrers,
      ingress_queue' = ingress_queue,
      build_queue' = build_queue.exclude(blocked).exclude(Set(drv)),
    }
  }

  // Non-retryable interruption → Interrupted(kind) + propagate TransitiveFailure.
  action record_interrupted_non_retryable(drv: DrvId, kind: InterruptKind): bool = all {
    recorder_queue.contains((drv, Interrupted(kind))),
    nodes.keys().contains(drv),
    not(is_retryable(kind)),
    nodes.get(drv).state == Building,
    val cur = nodes.get(drv)
    val blocked = blocked_dependents(drv, referrers, nodes)
    val blocked_nodes = blocked.fold(
      nodes.put(drv, { ...cur, state: Interrupted(kind) }),
      (acc, blocked_id) =>
        if (acc.keys().contains(blocked_id)) {
          val bnode = acc.get(blocked_id)
          if (not(is_propagation_immune(bnode.state)))
            acc.put(blocked_id, {
              ...bnode,
              state: TransitiveFailure,
              blocking_failures: bnode.blocking_failures.union(Set(drv)),
            })
          else acc
        }
        else acc
    )
    all {
      nodes' = blocked_nodes,
      failed_drvs' = failed_drvs.union(Set(drv)),
      transitive_failure_map' = transitive_failure_map.put(drv, blocked),
      recorder_queue' = recorder_queue.exclude(Set((drv, Interrupted(kind)))),
      eval_only' = eval_only,
      running' = running,
      deps' = deps,
      referrers' = referrers,
      ingress_queue' = ingress_queue,
      build_queue' = build_queue.exclude(blocked).exclude(Set(drv)),
    }
  }

  // Substitution cache hit: short-circuit to success via recorder.
  // It applies to one drv whose outputs are actually available. A cache-hit
  // root's dependencies get it only if each of their outputs is valid or
  // fetched for the root: the root's dry run says nothing about its
  // build-time deps, so an unbuilt dep must not be recorded as a success
  // (that would make its referrers buildable while the dep is not built).
  // A dependency may already be Buildable (in the build queue): its entry
  // goes stale and is dropped. A Building drv is left to its build.
  action substitution_hit(drv: DrvId): bool = all {
    nodes.keys().contains(drv),
    not(is_terminal(nodes.get(drv).state)),
    nodes.get(drv).state != Building,
    recorder_queue' = recorder_queue.union(Set((drv, Completed(Success)))),
    eval_only' = eval_only,
    running' = running,
    ingress_queue' = ingress_queue.exclude(Set(drv)),
    nodes' = nodes,
    deps' = deps,
    referrers' = referrers,
    failed_drvs' = failed_drvs,
    transitive_failure_map' = transitive_failure_map,
    build_queue' = build_queue,
  }

  // Rebuild a failed drv: reset to Queued and clear failure tracking.
  action rebuild_failed(drv: DrvId): bool = all {
    nodes.keys().contains(drv),
    nodes.get(drv).state == Completed(Failure),
    failed_drvs.contains(drv),
    val node = nodes.get(drv)
    val unblocked =
      if (transitive_failure_map.keys().contains(drv))
        transitive_failure_map.get(drv)
      else Set()
    val reset_nodes = unblocked.fold(
      nodes.put(drv, { ...node, state: Queued, build_attempts: 0, blocking_failures: Set() }),
      (acc, blocked_id) =>
        if (acc.keys().contains(blocked_id)) {
          val bnode = acc.get(blocked_id)
          val new_blockers = bnode.blocking_failures.exclude(Set(drv))
          val new_state = if (new_blockers.size() == 0) Queued else bnode.state
          acc.put(blocked_id, { ...bnode, blocking_failures: new_blockers, state: new_state })
        }
        else acc
    )
    all {
      nodes' = reset_nodes,
      failed_drvs' = failed_drvs.exclude(Set(drv)),
      transitive_failure_map' =
        if (transitive_failure_map.keys().contains(drv))
          map_remove(transitive_failure_map, drv)
        else transitive_failure_map,
      ingress_queue' = ingress_queue.union(Set(drv)).union(unblocked),
      recorder_queue' = recorder_queue,
      eval_only' = eval_only,
      running' = running,
      deps' = deps,
      referrers' = referrers,
      build_queue' = build_queue,
    }
  }

  // Crash recovery: normalize transient states. FailedRetry is preserved
  // so the retry budget is not reset across restarts. Building and
  // Buildable are transient and reset to Queued, in memory and in the DB.
  // The retry budget is held in memory (derived from FailedRetry on load),
  // so a drv that crashed during its retry attempt gets one more attempt.
  // Only traversed drvs are reloaded into the graph, so eval-only drvs
  // stay out of `nodes`.
  //
  // In-flight builds die with the process. The recorder journal replays
  // only successes: a failure or interruption belongs to a build of a drv
  // that is now Queued and will be built again, and applying it to that
  // next build would fail a drv that has not failed. `replayed` is the
  // subset of pending successes that had been journaled; the rest were
  // still in the recorder's channel and are lost (startup re-checks
  // cover them).
  action crash_recovery_with(replayed: Set[(DrvId, BuildState)]): bool = {
    val building_drvs = nodes.keys().filter(d =>
      val s = nodes.get(d).state
      or(s == Building, s == Buildable)
    )
    val failed_retry_drvs = nodes.keys().filter(d =>
      nodes.get(d).state == FailedRetry
    )
    val all_transient = building_drvs.union(failed_retry_drvs)
    // Buildability re-checks are held in memory and lost on a crash; on
    // startup every Queued drv whose deps have all succeeded, or that has
    // a failed dep, is re-checked. (Normalizing Building/Buildable to
    // Queued does not change any drv's buildability: neither state counts
    // as a succeeded dep.)
    val startup_recheck = nodes.keys().filter(d =>
      nodes.get(d).state == Queued and or(
        is_buildable(d, deps, nodes),
        failed_roots(d, deps, nodes, failed_drvs).size() > 0
      )
    )
    all {
      all_transient.size() > 0,
      replayed.subseteq(recorder_queue.filter(entry => entry._2 == Completed(Success))),
      nodes' = building_drvs.fold(nodes, (acc, d) =>
        val n = acc.get(d)
        acc.put(d, { ...n, state: Queued, build_attempts: 0 })
      ),
      ingress_queue' = ingress_queue.union(all_transient).union(startup_recheck),
      build_queue' = Set(),
      running' = Set(),
      recorder_queue' = replayed,
      eval_only' = eval_only,
      deps' = deps,
      referrers' = referrers,
      failed_drvs' = failed_drvs,
      transitive_failure_map' = transitive_failure_map,
    }
  }

  // Crash where every pending recorder task is lost.
  action crash_recovery: bool = crash_recovery_with(Set())

  // ─── Step ────────────────────────────────────────────────────────────

  action step: bool = any {
    nondet drv = oneOf(Set("d1", "d2", "d3", "d4", "d5", "d6"))
    nondet sys = oneOf(Set("x86_64-linux", "aarch64-linux"))
    nondet fod = oneOf(Set(true, false))
    eval_discover_leaf(drv, sys, fod),

    nondet drv = oneOf(Set("d1", "d2", "d3", "d4", "d5", "d6"))
    nondet dep = oneOf(Set("d1", "d2", "d3", "d4", "d5", "d6"))
    nondet sys = oneOf(Set("x86_64-linux", "aarch64-linux"))
    nondet fod = oneOf(Set(true, false))
    eval_discover(drv, sys, fod, Set(dep)),

    nondet drv = oneOf(Set("d1", "d2", "d3", "d4", "d5", "d6"))
    eval_record(drv),

    nondet drv = oneOf(ingress_queue)
    ingress_process(drv),

    nondet drv = oneOf(build_queue)
    start_build(drv),

    // Drop stale build_queue entries (cache hit, transitive failure, etc.)
    nondet drv = oneOf(build_queue)
    drop_stale_build(drv),

    nondet drv = oneOf(running)
    build_complete(drv, Success),

    nondet drv = oneOf(running)
    build_complete(drv, Failure),

    // Retryable interruptions
    nondet drv = oneOf(running)
    build_interrupted(drv, Timeout),

    nondet drv = oneOf(running)
    build_interrupted(drv, OutOfMemory),

    nondet drv = oneOf(running)
    build_interrupted(drv, ProcessDeath),

    // Non-retryable interruptions
    nondet drv = oneOf(running)
    build_interrupted(drv, Cancelled),

    nondet drv = oneOf(running)
    build_interrupted(drv, SchedulerDeath),

    nondet drv = oneOf(recorder_queue.map(pair => pair._1))
    record_success(drv),

    nondet drv = oneOf(recorder_queue.map(pair => pair._1))
    record_failure_first(drv),

    nondet drv = oneOf(recorder_queue.map(pair => pair._1))
    record_failure_permanent(drv),

    // Retryable interrupted — first attempt
    nondet drv = oneOf(recorder_queue.map(pair => pair._1))
    nondet kind = oneOf(Set(Timeout, OutOfMemory, ProcessDeath))
    record_interrupted_retryable_first(drv, kind),

    // Retryable interrupted — second attempt (permanent)
    nondet drv = oneOf(recorder_queue.map(pair => pair._1))
    nondet kind = oneOf(Set(Timeout, OutOfMemory, ProcessDeath))
    record_interrupted_retryable_permanent(drv, kind),

    // Non-retryable interrupted
    nondet drv = oneOf(recorder_queue.map(pair => pair._1))
    nondet kind = oneOf(Set(Cancelled, SchedulerDeath))
    record_interrupted_non_retryable(drv, kind),

    // Stale failures and interruptions (drv no longer Building)
    nondet entry = oneOf(recorder_queue)
    drop_stale_result(entry._1, entry._2),

    nondet drv = oneOf(nodes.keys().filter(d => not(is_terminal(nodes.get(d).state))))
    substitution_hit(drv),

    nondet drv = oneOf(failed_drvs)
    rebuild_failed(drv),

    nondet drv = oneOf(nodes.keys())
    spurious_recheck(drv),

    // Periodic buildability sweep (Queued and FailedRetry safety net)
    nondet drv = oneOf(nodes.keys())
    sweep_buildable(drv),

    nondet replayed = oneOf(
      recorder_queue.filter(entry => entry._2 == Completed(Success)).powerset()
    )
    crash_recovery_with(replayed),
  }

  // ─── Invariants ──────────────────────────────────────────────────────

  // INV1: No drv in Building state has an incomplete dependency.
  val inv_building_implies_deps_done: bool =
    nodes.keys().forall(d =>
      if (nodes.get(d).state == Building) {
        deps.keys().contains(d) and
        deps.get(d).forall(dep =>
          nodes.keys().contains(dep) and
          nodes.get(dep).state == Completed(Success)
        )
      }
      else true
    )

  // INV2: TransitiveFailure drvs have at least one blocking failure recorded.
  val inv_transitive_failure_has_blocker: bool =
    nodes.keys().forall(d =>
      if (nodes.get(d).state == TransitiveFailure)
        nodes.get(d).blocking_failures.size() > 0
      else true
    )

  // INV3: A permanently failed drv is in the failed_drvs set.
  val inv_failed_in_set: bool =
    nodes.keys().forall(d =>
      if (nodes.get(d).state == Completed(Failure) and nodes.get(d).build_attempts >= 2)
        failed_drvs.contains(d)
      else true
    )

  // INV3b: Every drv that blocks others is a tracked failure. The
  // implementation keeps no separate failed set: it unblocks dependents
  // whenever a drv with a transitive_failure_map entry succeeds, which
  // matches record_success only while this holds.
  val inv_blockers_are_failed: bool =
    transitive_failure_map.keys().forall(d => failed_drvs.contains(d))

  // INV4: Build attempts never exceed 2.
  val inv_max_two_attempts: bool =
    nodes.keys().forall(d => nodes.get(d).build_attempts <= 2)

  // INV5: No drv in the build queue is in a terminal state.
  val inv_build_queue_not_terminal: bool =
    build_queue.forall(d =>
      nodes.keys().contains(d) and not(is_terminal(nodes.get(d).state))
    )

  // INV6: Dependency graph is acyclic.
  val inv_dag: bool =
    nodes.keys().forall(d =>
      not(transitive_dependents(d, deps).contains(d))
    )

  // INV7: referrers is the inverse of deps.
  val inv_referrers_consistent: bool =
    deps.keys().forall(d =>
      deps.get(d).forall(dep =>
        referrers.keys().contains(dep) and referrers.get(dep).contains(d)
      )
    )

  // INV8: Non-retryable interrupted drvs are in the failed_drvs set.
  val inv_non_retryable_interrupted_tracked: bool =
    nodes.keys().forall(d =>
      match nodes.get(d).state {
        | Interrupted(kind) =>
          if (not(is_retryable(kind))) failed_drvs.contains(d)
          else true
        | _ => true
      }
    )

  // INV9: FailedRetry drvs have build_attempts >= 1
  // (the retry budget was consumed at least once).
  val inv_failed_retry_has_attempts: bool =
    nodes.keys().forall(d =>
      if (nodes.get(d).state == FailedRetry)
        nodes.get(d).build_attempts >= 1
      else true
    )

  // INV10: No lost buildability re-check. A Queued or FailedRetry drv
  // whose deps have all succeeded is still pending in ingress (or in the
  // recorder after a substitution hit): every re-check enqueued by the
  // recorder is kept, deduplicated, until ingress processes it, and
  // startup re-checks FailedRetry drvs as well as ready Queued ones. The
  // periodic sweep is not needed for this; it is only a safety net.
  val inv_buildable_check_pending: bool =
    nodes.keys().forall(d =>
      val s = nodes.get(d).state
      if ((s == Queued or s == FailedRetry) and is_buildable(d, deps, nodes))
        or {
          ingress_queue.contains(d),
          build_queue.contains(d),
          recorder_queue.exists(entry => entry._1 == d),
        }
      else true
    )

  // INV15: No silently blocked drv. A Queued drv with a failed (or
  // transitively failed) dependency is still pending in ingress, which
  // blocks it, or in the recorder (a cache hit: its outputs exist anyway);
  // it never waits forever for a dependency that cannot build.
  val inv_blocked_drv_pending: bool =
    nodes.keys().forall(d =>
      if (nodes.get(d).state == Queued and failed_roots(d, deps, nodes, failed_drvs).size() > 0)
        ingress_queue.contains(d) or recorder_queue.exists(entry => entry._1 == d)
      else true
    )

  // INV12: No phantom Building. A Building drv has a build running or the
  // result of its build pending in the recorder, so it leaves Building and
  // its dependents can progress. (A drv left Building with neither blocked
  // its dependents forever.)
  val inv_building_is_running: bool =
    nodes.keys().forall(d =>
      if (nodes.get(d).state == Building)
        running.contains(d) or recorder_queue.exists(entry => entry._1 == d)
      else true
    )

  // INV13: No duplicate builds. While a build of a drv runs, the drv stays
  // Building (or a cache hit completes it); it never returns to a
  // dispatchable state, so no second build can start.
  val inv_single_build: bool =
    running.forall(d =>
      nodes.keys().contains(d) and
      or(nodes.get(d).state == Building, nodes.get(d).state == Completed(Success))
    )

  // INV14: No stranded Buildable drv: every Buildable drv is in the build
  // queue, so it will be started (or dropped if its state changes).
  val inv_buildable_dispatched: bool =
    nodes.keys().forall(d =>
      if (nodes.get(d).state == Buildable) build_queue.contains(d) else true
    )

  // INV11: Eval-only (non-traversed) drvs are never part of the graph or
  // any scheduler queue, so skipped jobs are never built.
  val inv_eval_only_not_scheduled: bool =
    eval_only.forall(d =>
      not(nodes.keys().contains(d)) and
      not(ingress_queue.contains(d)) and
      not(build_queue.contains(d)) and
      not(running.contains(d)) and
      not(recorder_queue.exists(pair => pair._1 == d))
    )
}

// ─── Tests ──────────────────────────────────────────────────────────────

module ekaci_test {
  import ekaci.*

  // Test: Basic leaf drv lifecycle
  run leaf_drv_lifecycle_test = {
    init
    .then(eval_discover_leaf("a", "x86_64-linux", false))
    .then(ingress_process("a"))
    .then(start_build("a"))
    .then(build_complete("a", Success))
    .then(record_success("a"))
    .then(all {
      assert(nodes.get("a").state == Completed(Success)),
      unchanged,
    })
  }

  // Test: Dependency ordering
  run dependency_ordering_test = {
    init
    .then(eval_discover_leaf("dep1", "x86_64-linux", false))
    .then(eval_discover("app", "x86_64-linux", false, Set("dep1")))
    .then(ingress_process("app"))
    .then(all {
      assert(not(build_queue.contains("app"))),
      unchanged,
    })
    .then(ingress_process("dep1"))
    .then(start_build("dep1"))
    .then(build_complete("dep1", Success))
    .then(record_success("dep1"))
    .then(ingress_process("app"))
    .then(all {
      assert(build_queue.contains("app")),
      assert(nodes.get("app").state == Buildable),
      unchanged,
    })
  }

  // Test: Failure retry
  run failure_retry_test = {
    init
    .then(eval_discover_leaf("b", "x86_64-linux", false))
    .then(ingress_process("b"))
    .then(start_build("b"))
    .then(build_complete("b", Failure))
    .then(record_failure_first("b"))
    .then(all {
      assert(nodes.get("b").state == FailedRetry),
      assert(nodes.get("b").build_attempts == 1),
      assert(ingress_queue.contains("b")),
      unchanged,
    })
    .then(ingress_process("b"))
    .then(all {
      // Dispatch moves it to Buildable but keeps the retry budget used.
      assert(nodes.get("b").state == Buildable),
      assert(nodes.get("b").build_attempts == 1),
      assert(build_queue.contains("b")),
      unchanged,
    })
    .then(start_build("b"))
    .then(build_complete("b", Failure))
    .then(record_failure_permanent("b"))
    .then(all {
      assert(nodes.get("b").state == Completed(Failure)),
      assert(nodes.get("b").build_attempts == 2),
      assert(failed_drvs.contains("b")),
      unchanged,
    })
  }

  // Test: Transitive failure propagation
  run transitive_failure_test = {
    init
    .then(eval_discover_leaf("lib", "x86_64-linux", false))
    .then(eval_discover("app1", "x86_64-linux", false, Set("lib")))
    .then(eval_discover("app2", "x86_64-linux", false, Set("lib")))
    .then(ingress_process("lib"))
    .then(start_build("lib"))
    .then(build_complete("lib", Failure))
    .then(record_failure_first("lib"))
    .then(ingress_process("lib"))
    .then(start_build("lib"))
    .then(build_complete("lib", Failure))
    .then(record_failure_permanent("lib"))
    .then(all {
      assert(nodes.get("app1").state == TransitiveFailure),
      assert(nodes.get("app2").state == TransitiveFailure),
      assert(nodes.get("app1").blocking_failures.contains("lib")),
      assert(nodes.get("app2").blocking_failures.contains("lib")),
      unchanged,
    })
  }

  // Test: Rebuild clears transitive failures
  run rebuild_clears_failures_test = {
    init
    .then(eval_discover_leaf("base", "x86_64-linux", false))
    .then(eval_discover("top", "x86_64-linux", false, Set("base")))
    .then(ingress_process("base"))
    .then(start_build("base"))
    .then(build_complete("base", Failure))
    .then(record_failure_first("base"))
    .then(ingress_process("base"))
    .then(start_build("base"))
    .then(build_complete("base", Failure))
    .then(record_failure_permanent("base"))
    .then(all {
      assert(nodes.get("top").state == TransitiveFailure),
      unchanged,
    })
    .then(rebuild_failed("base"))
    .then(all {
      assert(nodes.get("base").state == Queued),
      assert(nodes.get("top").state == Queued),
      assert(not(failed_drvs.contains("base"))),
      assert(nodes.get("top").blocking_failures.size() == 0),
      unchanged,
    })
  }

  // Test: Crash recovery preserves FailedRetry state and build_attempts
  run crash_recovery_test = {
    init
    .then(eval_discover_leaf("c1", "x86_64-linux", false))
    .then(eval_discover_leaf("c2", "x86_64-linux", false))
    .then(ingress_process("c1"))
    .then(ingress_process("c2"))
    .then(start_build("c1"))
    .then(start_build("c2"))
    // c1 fails once -> FailedRetry
    .then(build_complete("c1", Failure))
    .then(record_failure_first("c1"))
    .then(all {
      assert(nodes.get("c1").state == FailedRetry),
      assert(nodes.get("c1").build_attempts == 1),
      unchanged,
    })
    // Crash! FailedRetry is preserved, Building/Buildable reset to Queued.
    .then(crash_recovery)
    .then(all {
      // c1 stays FailedRetry (retry budget preserved)
      assert(nodes.get("c1").state == FailedRetry),
      assert(nodes.get("c1").build_attempts == 1),
      // c2 was Building -> Queued; its build died with the process
      assert(nodes.get("c2").state == Queued),
      assert(running == Set()),
      assert(ingress_queue.contains("c1")),
      assert(ingress_queue.contains("c2")),
      assert(build_queue.size() == 0),
      unchanged,
    })
    // The FailedRetry drv is dispatched again with its budget intact.
    .then(ingress_process("c1"))
    .then(all {
      assert(nodes.get("c1").state == Buildable),
      assert(nodes.get("c1").build_attempts == 1),
      assert(build_queue.contains("c1")),
      unchanged,
    })
  }

  // Test: Jobs skipped by selective traversal stay out of the graph,
  // survive a restart without being scheduled, and can later be promoted
  // by a traversal (e.g. a later eval selects them).
  run eval_only_not_scheduled_test = {
    init
    .then(eval_record("skipped"))
    .then(eval_record("selected"))
    // Selective traversal promotes "selected" into the graph.
    .then(eval_discover_leaf("selected", "x86_64-linux", false))
    .then(all {
      assert(eval_only == Set("skipped")),
      assert(nodes.keys() == Set("selected")),
      assert(not(ingress_queue.contains("skipped"))),
      unchanged,
    })
    .then(ingress_process("selected"))
    .then(start_build("selected"))
    // Crash! Only traversed drvs are reloaded.
    .then(crash_recovery)
    .then(all {
      assert(nodes.get("selected").state == Queued),
      assert(not(nodes.keys().contains("skipped"))),
      assert(not(ingress_queue.contains("skipped"))),
      assert(eval_only == Set("skipped")),
      assert(inv_eval_only_not_scheduled),
      unchanged,
    })
    // A later eval selects the previously skipped job.
    .then(eval_discover_leaf("skipped", "x86_64-linux", false))
    .then(all {
      assert(eval_only == Set()),
      assert(nodes.get("skipped").state == Queued),
      assert(ingress_queue.contains("skipped")),
      unchanged,
    })
  }

  // Test: Multiple blocking failures
  run multiple_blockers_test = {
    init
    .then(eval_discover_leaf("f1", "x86_64-linux", false))
    .then(eval_discover_leaf("f2", "x86_64-linux", false))
    .then(eval_discover("child", "x86_64-linux", false, Set("f1", "f2")))
    .then(ingress_process("f1"))
    .then(start_build("f1"))
    .then(build_complete("f1", Failure))
    .then(record_failure_first("f1"))
    .then(ingress_process("f1"))
    .then(start_build("f1"))
    .then(build_complete("f1", Failure))
    .then(record_failure_permanent("f1"))
    .then(ingress_process("f2"))
    .then(start_build("f2"))
    .then(build_complete("f2", Failure))
    .then(record_failure_first("f2"))
    .then(ingress_process("f2"))
    .then(start_build("f2"))
    .then(build_complete("f2", Failure))
    .then(record_failure_permanent("f2"))
    .then(all {
      assert(nodes.get("child").state == TransitiveFailure),
      assert(nodes.get("child").blocking_failures == Set("f1", "f2")),
      unchanged,
    })
    .then(rebuild_failed("f1"))
    .then(ingress_process("f1"))
    .then(start_build("f1"))
    .then(build_complete("f1", Success))
    .then(record_success("f1"))
    .then(all {
      assert(nodes.get("child").state == TransitiveFailure),
      assert(nodes.get("child").blocking_failures == Set("f2")),
      unchanged,
    })
    .then(rebuild_failed("f2"))
    .then(ingress_process("f2"))
    .then(start_build("f2"))
    .then(build_complete("f2", Success))
    .then(record_success("f2"))
    .then(all {
      assert(nodes.get("child").state == Queued),
      assert(nodes.get("child").blocking_failures.size() == 0),
      unchanged,
    })
  }

  // Test: Retryable interruption (Timeout) → FailedRetry → retry → success
  run retryable_interrupt_recovery_test = {
    init
    .then(eval_discover_leaf("t1", "x86_64-linux", false))
    .then(ingress_process("t1"))
    .then(start_build("t1"))
    .then(build_interrupted("t1", Timeout))
    .then(record_interrupted_retryable_first("t1", Timeout))
    .then(all {
      assert(nodes.get("t1").state == FailedRetry),
      assert(nodes.get("t1").build_attempts == 1),
      assert(ingress_queue.contains("t1")),
      unchanged,
    })
    .then(ingress_process("t1"))
    .then(start_build("t1"))
    .then(build_complete("t1", Success))
    .then(record_success("t1"))
    .then(all {
      assert(nodes.get("t1").state == Completed(Success)),
      unchanged,
    })
  }

  // Test: Retryable interruption exhausts retries → permanent failure
  run retryable_interrupt_exhausted_test = {
    init
    .then(eval_discover_leaf("t2", "x86_64-linux", false))
    .then(eval_discover("dep_of_t2", "x86_64-linux", false, Set("t2")))
    .then(ingress_process("t2"))
    .then(start_build("t2"))
    .then(build_interrupted("t2", OutOfMemory))
    .then(record_interrupted_retryable_first("t2", OutOfMemory))
    .then(all {
      assert(nodes.get("t2").state == FailedRetry),
      assert(nodes.get("t2").build_attempts == 1),
      unchanged,
    })
    .then(ingress_process("t2"))
    .then(start_build("t2"))
    .then(build_interrupted("t2", OutOfMemory))
    .then(record_interrupted_retryable_permanent("t2", OutOfMemory))
    .then(all {
      assert(nodes.get("t2").state == Completed(Failure)),
      assert(nodes.get("t2").build_attempts == 2),
      assert(failed_drvs.contains("t2")),
      assert(nodes.get("dep_of_t2").state == TransitiveFailure),
      unchanged,
    })
  }

  // Test: Non-retryable interruption → Interrupted + TransitiveFailure propagation
  run non_retryable_interrupt_test = {
    init
    .then(eval_discover_leaf("nr1", "x86_64-linux", false))
    .then(eval_discover("nr_child", "x86_64-linux", false, Set("nr1")))
    .then(ingress_process("nr1"))
    .then(start_build("nr1"))
    .then(build_interrupted("nr1", Cancelled))
    .then(record_interrupted_non_retryable("nr1", Cancelled))
    .then(all {
      assert(nodes.get("nr1").state == Interrupted(Cancelled)),
      assert(failed_drvs.contains("nr1")),
      assert(nodes.get("nr_child").state == TransitiveFailure),
      assert(nodes.get("nr_child").blocking_failures.contains("nr1")),
      unchanged,
    })
  }

  // Test: Periodic sweep re-queues stuck Queued drv
  run sweep_buildable_test = {
    init
    .then(eval_discover_leaf("dep_s", "x86_64-linux", false))
    .then(eval_discover("stuck", "x86_64-linux", false, Set("dep_s")))
    .then(ingress_process("stuck"))
    .then(all {
      // stuck is not buildable yet (dep_s not built)
      assert(not(build_queue.contains("stuck"))),
      unchanged,
    })
    .then(ingress_process("dep_s"))
    .then(start_build("dep_s"))
    .then(build_complete("dep_s", Success))
    .then(record_success("dep_s"))
    // Simulate: stuck was dequeued from ingress earlier and the
    // CheckBuildable try_send was dropped. It's still Queued but
    // all deps are done. The sweep catches it.
    .then(all {
      // stuck might already be in ingress from record_success referrer check,
      // but if not, sweep would catch it. Remove from ingress to simulate drop.
      ingress_queue' = ingress_queue.exclude(Set("stuck")),
      nodes' = nodes,
      deps' = deps,
      referrers' = referrers,
      failed_drvs' = failed_drvs,
      transitive_failure_map' = transitive_failure_map,
      build_queue' = build_queue,
      recorder_queue' = recorder_queue,
      eval_only' = eval_only,
      running' = running,
    })
    .then(sweep_buildable("stuck"))
    .then(all {
      assert(ingress_queue.contains("stuck")),
      unchanged,
    })
    .then(ingress_process("stuck"))
    .then(all {
      assert(build_queue.contains("stuck")),
      assert(nodes.get("stuck").state == Buildable),
      unchanged,
    })
  }

  // Test: re-checks of a dispatched or building drv never dispatch it
  // again (they used to start duplicate nix-builds of one drv)
  run recheck_does_not_redispatch_test = {
    init
    .then(eval_discover_leaf("dep_r", "x86_64-linux", false))
    .then(eval_discover("ready", "x86_64-linux", false, Set("dep_r")))
    .then(ingress_process("dep_r"))
    .then(start_build("dep_r"))
    .then(build_complete("dep_r", Success))
    .then(record_success("dep_r"))
    .then(ingress_process("ready"))
    .then(all {
      assert(nodes.get("ready").state == Buildable),
      assert(build_queue.contains("ready")),
      // The sweep skips it: it is already dispatched.
      assert(nodes.get("ready").state != Queued),
      unchanged,
    })
    // A re-check (e.g. a duplicate success of the dependency) arrives
    // while "ready" is still waiting in the build queue: nothing changes.
    .then(all {
      ingress_queue' = ingress_queue.union(Set("ready")),
      nodes' = nodes,
      deps' = deps,
      referrers' = referrers,
      failed_drvs' = failed_drvs,
      transitive_failure_map' = transitive_failure_map,
      build_queue' = build_queue,
      running' = running,
      recorder_queue' = recorder_queue,
      eval_only' = eval_only,
    })
    .then(ingress_process("ready"))
    .then(all {
      assert(nodes.get("ready").state == Buildable),
      assert(running == Set()),
      unchanged,
    })
    .then(start_build("ready"))
    // A re-check while it is building does not dispatch it again.
    .then(all {
      ingress_queue' = ingress_queue.union(Set("ready")),
      nodes' = nodes,
      deps' = deps,
      referrers' = referrers,
      failed_drvs' = failed_drvs,
      transitive_failure_map' = transitive_failure_map,
      build_queue' = build_queue,
      running' = running,
      recorder_queue' = recorder_queue,
      eval_only' = eval_only,
    })
    .then(ingress_process("ready"))
    .then(all {
      assert(nodes.get("ready").state == Building),
      assert(not(build_queue.contains("ready"))),
      assert(running == Set("ready")),
      unchanged,
    })
    .then(build_complete("ready", Success))
    .then(record_success("ready"))
    .then(all {
      assert(nodes.get("ready").state == Completed(Success)),
      assert(running == Set()),
      unchanged,
    })
  }

  // Test: a cache hit completes a drv whose build is already running; the
  // build's failure is then stale and dropped instead of failing the drv.
  run stale_failure_dropped_test = {
    init
    .then(eval_discover_leaf("s1", "x86_64-linux", false))
    .then(ingress_process("s1"))
    .then(substitution_hit("s1"))
    .then(start_build("s1"))
    .then(record_success("s1"))
    .then(build_complete("s1", Failure))
    .then(drop_stale_result("s1", Completed(Failure)))
    .then(all {
      assert(nodes.get("s1").state == Completed(Success)),
      assert(recorder_queue == Set()),
      assert(running == Set()),
      unchanged,
    })
  }

  // Test: a failure journaled before a crash is not replayed onto the
  // drv's next build, which would fail a drv that has not failed.
  run crash_drops_stale_failure_test = {
    init
    .then(eval_discover_leaf("j1", "x86_64-linux", false))
    .then(ingress_process("j1"))
    .then(start_build("j1"))
    .then(build_complete("j1", Failure))
    .then(crash_recovery)
    .then(all {
      assert(nodes.get("j1").state == Queued),
      assert(nodes.get("j1").build_attempts == 0),
      assert(recorder_queue == Set()),
      assert(ingress_queue.contains("j1")),
      unchanged,
    })
    .then(ingress_process("j1"))
    .then(start_build("j1"))
    .then(build_complete("j1", Success))
    .then(record_success("j1"))
    .then(all {
      assert(nodes.get("j1").state == Completed(Success)),
      unchanged,
    })
  }

  // Test: a failure does not propagate through a drv that already
  // succeeded (a cache hit whose build-time deps were never built)
  run propagation_stops_at_success_test = {
    init
    .then(eval_discover_leaf("toolchain", "x86_64-linux", false))
    .then(eval_discover("wrapper", "x86_64-linux", false, Set("toolchain")))
    .then(eval_discover("app", "x86_64-linux", false, Set("wrapper")))
    .then(eval_discover("other", "x86_64-linux", false, Set("toolchain")))
    // The wrapper is substitutable; the toolchain is not.
    .then(substitution_hit("wrapper"))
    .then(record_success("wrapper"))
    .then(ingress_process("app"))
    .then(start_build("app"))
    .then(ingress_process("toolchain"))
    .then(start_build("toolchain"))
    .then(build_complete("toolchain", Failure))
    .then(record_failure_first("toolchain"))
    .then(ingress_process("toolchain"))
    .then(start_build("toolchain"))
    .then(build_complete("toolchain", Failure))
    .then(record_failure_permanent("toolchain"))
    .then(all {
      assert(nodes.get("wrapper").state == Completed(Success)),
      // app only needs the wrapper's outputs: it keeps building.
      assert(nodes.get("app").state == Building),
      assert(running == Set("app")),
      // other needs the toolchain itself.
      assert(nodes.get("other").state == TransitiveFailure),
      unchanged,
    })
    .then(build_complete("app", Success))
    .then(record_success("app"))
    .then(all {
      assert(nodes.get("app").state == Completed(Success)),
      unchanged,
    })
  }

  // Test: a drv discovered after its dependency failed is blocked instead
  // of waiting forever, and unblocked when the failure is cleared
  run late_dependent_is_blocked_test = {
    init
    .then(eval_discover_leaf("lib", "x86_64-linux", false))
    .then(ingress_process("lib"))
    .then(start_build("lib"))
    .then(build_complete("lib", Failure))
    .then(record_failure_first("lib"))
    .then(ingress_process("lib"))
    .then(start_build("lib"))
    .then(build_complete("lib", Failure))
    .then(record_failure_permanent("lib"))
    .then(eval_discover("mid", "x86_64-linux", false, Set("lib")))
    .then(ingress_process("mid"))
    .then(all {
      assert(nodes.get("mid").state == TransitiveFailure),
      assert(nodes.get("mid").blocking_failures == Set("lib")),
      unchanged,
    })
    // Its own late dependent is blocked on the root failure too.
    .then(eval_discover("app", "x86_64-linux", false, Set("mid")))
    .then(ingress_process("app"))
    .then(all {
      assert(nodes.get("app").state == TransitiveFailure),
      assert(nodes.get("app").blocking_failures == Set("lib")),
      unchanged,
    })
    .then(rebuild_failed("lib"))
    .then(all {
      assert(nodes.get("mid").state == Queued),
      assert(nodes.get("app").state == Queued),
      unchanged,
    })
  }

  // Test: a crash while a buildable drv is only pending in the recorder
  // (substitution hit) loses that pending re-check; startup re-checks every
  // Queued drv whose deps have succeeded, so it is re-queued to ingress.
  run crash_rechecks_buildable_test = {
    init
    .then(eval_discover_leaf("rc_dep", "x86_64-linux", false))
    .then(eval_discover_leaf("rc_other", "x86_64-linux", false))
    // rc_other becomes Buildable, a transient state crash recovery resets
    .then(ingress_process("rc_other"))
    .then(substitution_hit("rc_dep"))
    .then(all {
      assert(not(ingress_queue.contains("rc_dep"))),
      assert(nodes.get("rc_dep").state == Queued),
      unchanged,
    })
    .then(crash_recovery)
    .then(all {
      assert(recorder_queue == Set()),
      assert(ingress_queue.contains("rc_dep")),
      assert(ingress_queue.contains("rc_other")),
      assert(nodes.get("rc_other").state == Queued),
      unchanged,
    })
  }
}
