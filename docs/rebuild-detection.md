# Rebuild Detection

When a pull request changes a Nix expression, Eka CI computes which derivations need to
rebuild. This is a key input to both the [change summary](./change-summaries.md) and the
build queue.

## How it works

For each opened or updated pull request, the server:

1. Evaluates the **base** ref to produce a base jobset of derivations.
2. Evaluates the **head** ref to produce a head jobset.
3. Diffs the two jobsets, classifying each derivation as one of:
   - **Added** — present at head, missing at base.
   - **Removed** — present at base, missing at head.
   - **Rebuild** — same attribute but a different derivation.
4. For the change summary, computes each changed package's *blast radius*: by default
   its direct rebuild count, or the full set of transitive dependents when the
   repository sets `rebuild_impact.compute_full_blast_radius`.

The resulting set of derivations is what gets enqueued for the platform-specific build
queues, unless the job's [rebuild strategy](#rebuild-strategies) narrows it.

## Rebuild strategies

A job's `rebuild_strategy` in `.ekaci/config.json` (see
[Repository Configuration](./repository-configuration.md#rebuild-strategy)) selects
which rebuilt derivations are built:

- `all` (default): every added or rebuilt job.
- `direct-referrers`: the jobs the pull request changes and the rebuilt jobs that
  depend on them directly. Selection runs right after the head evaluation and before
  any derivation is added to the dependency graph:
  1. **Rebuilt** jobs are new attributes and jobs whose output paths differ from the
     base jobset.
  2. **Seeds** are rebuilt jobs that are new, whose `meta.position` file is in
     `git diff --name-only base head`, whose version changed, or that have no rebuilt
     job among their direct `inputDrvs`.
  3. **Selected** jobs are the seeds plus every rebuilt job with a seed in its direct
     `inputDrvs` (and any attribute sharing a derivation with one of them).

  Only selected jobs are traversed into the dependency graph and get check runs; the
  others are recorded as skipped. The change summary still reports the full set of
  rebuilt packages and their blast radius.

## Metrics

Rebuild-impact analysis emits Prometheus metrics at `/v1/metrics`, including
`eka_ci_rebuild_impact_traversal_duration_seconds` (per system) and
`eka_ci_rebuild_impact_seeds_total`. See [Change Summaries](./change-summaries.md#metrics)
and [Monitoring & Metrics](./monitoring.md).

## Related

- [Change Summaries](./change-summaries.md) — the user-visible output of rebuild detection.
- [LRU Cache Tuning](./lru-cache-tuning.md) — the cache that holds the dependency graph.
