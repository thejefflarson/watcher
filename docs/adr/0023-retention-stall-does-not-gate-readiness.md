# 0023. A retention stall pages; it does not gate readiness

- Status: Accepted
- Date: 2026-12-06
- Related: [0014](0014-self-monitoring-in-process-metrics.md) (partially supersedes), [0007](0007-retention-by-deletion.md), [0012](0012-alerting.md)

## Context

ADR 0014 made `/healthz` return 503 when retention had not completed a sweep within
`WATCHER_HEALTHZ_MAX_RETENTION_AGE_SECS`, and the chart points the readinessProbe at it.
The intent was that a stalled retention should "shed traffic and page".

In practice shedding traffic is what prevents the page. On 2026-12-06 two hourly sweeps
failed in a row, each because a batched `DELETE` on `metrics` exceeded the query pool's
60s `statement_timeout` while co-located CI builds saturated the database node's disk.
watcher went NotReady for about 30 minutes, and while it was out of the Service:

- every OTLP export to it was refused, so that window of telemetry was lost;
- its own alert evaluator stopped mattering, including the `watcher retention stalled`
  rule that exists to page on exactly this;
- heartbeat-based watchdogs (fixer-watchdog) saw their targets go silent and paged for
  the wrong thing.

The underlying condition, a backlog of over-retention rows, costs disk, slowly. None of
it needed traffic shed.

The sweep itself also failed for a reason that had nothing to do with a real backlog:
a minute-long I/O stall was enough to cancel a batch, and the next attempt was an hour
away.

## Decision

- **`/healthz` readiness depends only on the database being reachable.** The body keeps
  reporting `retention_stalled` and `retention_last_success_age_secs`.
- **A stall pages through an alert rule** on `watcher.retention.last_success_age_seconds`
  (the cluster chart's `watcher retention stalled` rule). Because watcher stays Ready,
  the rule is evaluated and its webhook delivered.
- **Retention runs on its own one-connection pool with a 10-minute `statement_timeout`**
  (`db::connect_retention`), so a batch slowed by disk pressure finishes instead of
  rolling back, and a slow sweep never holds a query-pool connection. The rows it deletes
  are past retention, so a slow batch blocks no reader or writer.
- **A failed sweep retries after 5 minutes** instead of waiting for the next hourly tick.

## Consequences

- A retention problem no longer causes data loss or false watchdog pages; it surfaces as
  one alert.
- `WATCHER_HEALTHZ_MAX_RETENTION_AGE_SECS` now only sets when `/healthz` reports
  `retention_stalled: true`; it no longer affects readiness.
- A sweep can now hold its connection for up to 10 minutes per statement. It is one
  connection out of the database's budget, opened lazily.
