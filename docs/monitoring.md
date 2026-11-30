# Monitoring & Metrics

Eka CI exposes Prometheus metrics and structured logs. Together they cover
build queue health, the dependency-graph cache, evaluation, webhooks, and
change summaries.

## Prometheus metrics

Metrics are served at **`/v1/metrics`** on the address configured in
`[web]` (default port 3030). The endpoint accepts, as an
`Authorization: Bearer` token, either:

- the static scrape token from `[metrics]` (recommended for Prometheus), or
- the JWT from a web-UI login of an admin (expires after 7 days).

Configure a scrape token with `token_file` (or `EKACI_METRICS_TOKEN`):

```toml
[metrics]
token_file = "/run/secrets/ekaci-metrics-token"
```

and point Prometheus at the same file:

```yaml
scrape_configs:
  - job_name: eka-ci
    metrics_path: /v1/metrics
    authorization:
      credentials_file: /run/secrets/ekaci-metrics-token
    static_configs:
      - targets: ["ekaci.internal:3030"]
```

```bash
curl -s -H "Authorization: Bearer $(cat /run/secrets/ekaci-metrics-token)" \
  http://localhost:3030/v1/metrics | grep '^eka_ci_'
```

If the listener is only reachable from a trusted network, `public = true`
serves metrics without any token.

All EkaCI series use the `eka_ci_` namespace. Process metrics
(`process_cpu_seconds_total`, `process_resident_memory_bytes`,
`process_open_fds`, …) are exported as well.

### Builds

| Metric | Type | Labels | Description |
|---|---|---|---|
| `eka_ci_eka_builds_active` | gauge | `platform` | Builds currently executing |
| `eka_ci_eka_builds_queued` | gauge | `platform` | Builds waiting in the queue |
| `eka_ci_eka_build_fetch_duration_seconds` | histogram | `platform`, `locality` | Time from `nix-build` spawn to first output line (input fetch phase) |
| `eka_ci_eka_build_build_duration_seconds` | histogram | `platform`, `locality` | Time from first output line to completion (build phase) |

`locality` is `local` or `remote`.

### Dependency graph cache

| Metric | Type | Labels | Description |
|---|---|---|---|
| `eka_ci_graph_nodes_total` | gauge | `state` | Nodes in the graph, by build state |
| `eka_ci_graph_cache_capacity` | gauge | | Configured LRU capacity |
| `eka_ci_graph_cache_utilization` | gauge | | Cache fullness, 0.0-1.0 |
| `eka_ci_graph_cache_hits_total` | counter | `operation` | Successful cache lookups |
| `eka_ci_graph_cache_misses_total` | counter | `operation` | Lookups that missed the cache |
| `eka_ci_graph_cache_reloads_total` | counter | | Nodes reloaded from the database |
| `eka_ci_graph_cache_reload_duration_seconds` | histogram | | Time to reload a node |
| `eka_ci_graph_pinned_nodes_total` | gauge | | Non-terminal nodes protected from eviction |
| `eka_ci_graph_eviction_candidates_total` | gauge | `tier` | Nodes eligible for eviction, by tier |
| `eka_ci_graph_evictions_total` | counter | `tier` | Nodes evicted |
| `eka_ci_graph_memory_bytes_estimate` | gauge | | Estimated graph memory use |
| `eka_ci_graph_ref_count_histogram` | histogram | `has_dependents` | Reference count distribution |

See [LRU Cache Tuning](./lru-cache-tuning.md) for how to act on these.

### Evaluation

| Metric | Type | Labels | Description |
|---|---|---|---|
| `eka_ci_eval_jobs_items_total` | counter | `kind` | Parsed `iets eval-jobs` output items |
| `eka_ci_eval_jobs_truncated_total` | counter | `reason` | Evaluations truncated by resource caps |
| `eka_ci_eval_jobs_output_entries` | histogram | | Entries emitted per evaluation |
| `eka_ci_eval_jobs_output_bytes` | histogram | | Bytes emitted per evaluation |

### Webhooks

| Metric | Type | Labels | Description |
|---|---|---|---|
| `eka_ci_webhook_signature_verified_total` | counter | | Webhooks whose HMAC signature verified |
| `eka_ci_webhook_signature_failures_total` | counter | `reason` | Rejected or unsigned webhooks: `missing_header`, `invalid_header`, `bad_signature`, `unsigned_insecure_mode` |

### Change summaries and rebuild impact

| Metric | Type | Labels | Description |
|---|---|---|---|
| `eka_ci_change_summary_total_duration_seconds` | histogram | `phase` | Duration of change-summary pipeline phases |
| `eka_ci_change_summary_cache_hits_total` | counter | | `RebuildImpactCache` hits |
| `eka_ci_change_summary_cache_misses_total` | counter | | `RebuildImpactCache` misses (cold compute) |
| `eka_ci_change_summary_metadata_unavailable_total` | counter | | Summaries built without head-side package metadata |
| `eka_ci_change_summary_truncated_total` | counter | `level` | Summaries trimmed to fit an output cap |
| `eka_ci_change_summary_config_load_total` | counter | `outcome` | Config loads: `loaded`, `absent`, `unreadable`, `invalid` |
| `eka_ci_rebuild_impact_traversal_duration_seconds` | histogram | `system` | Rebuild-impact graph traversal time |
| `eka_ci_rebuild_impact_seeds_total` | histogram | | Changed-drv seeds per traversal (despite the name, a histogram) |

There are no metrics for release channels or the search index yet.

### Useful queries

```promql
# Queue depth per platform
eka_ci_eka_builds_queued

# Builder saturation per platform
eka_ci_eka_builds_active

# 95th percentile build phase duration, local builders
histogram_quantile(0.95,
  sum by (le, platform) (rate(eka_ci_eka_build_build_duration_seconds_bucket{locality="local"}[15m])))

# Graph cache hit rate over 5 minutes
sum(rate(eka_ci_graph_cache_hits_total[5m]))
  / (sum(rate(eka_ci_graph_cache_hits_total[5m])) + sum(rate(eka_ci_graph_cache_misses_total[5m])))

# Rejected webhooks
sum by (reason) (rate(eka_ci_webhook_signature_failures_total[5m]))
```

## Logging

Logs are emitted with the `tracing` crate. Verbosity is controlled through
`RUST_LOG` (default `info`):

```bash
# Global level
RUST_LOG=info eka_ci_server

# Per-module filters
RUST_LOG=eka_ci_server::scheduler=debug,info eka_ci_server
```

Under systemd (NixOS module), view logs with:

```bash
journalctl -u eka-ci -f
```

Useful log targets. Targets are module paths; the graph and change-summary
code live in their own crates.

- `eka_ci_server::scheduler`: ingress, build queue, builders, recorder.
- `eka_ci_server::scheduler::recorder::hooks` and `eka_ci_server::hooks`:
  post-build hooks and cache pushes.
- `eka_ci_server::web::webhooks`: webhook signature checks.
- `eka_ci_server::github`: GitHub webhook handling, check runs, reconciler.
- `eka_ci_server::nix`: evaluation and traversal.
- `eka_ci_server::channels` and `eka_ci_server::search_index`: release channels and the search index.
- `graph`: dependency graph and LRU cache (periodic "Cache status" lines).
- `change_summary`: change-summary pipeline.
- `sandbox`: evaluation and check sandboxes.

## Recommended alerts

- **`eka_ci_eka_builds_queued` high while `eka_ci_eka_builds_active` is
  flat**: work is not draining; check builders and the circuit breaker
  (`circuit-breaker:` log lines).
- **`eka_ci_webhook_signature_failures_total` increasing**: deliveries are
  rejected; check the webhook secret.
- **`eka_ci_graph_cache_utilization` > 0.9 sustained**: the LRU is
  undersized; see [LRU Cache Tuning](./lru-cache-tuning.md).
- **`eka_ci_eval_jobs_truncated_total` increasing**: evaluations hit
  resource caps.
- **Change-summary check stuck pending > 10 minutes**: see
  [Change Summaries](./change-summaries.md).
