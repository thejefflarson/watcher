//! Query API consumed by the UI. Runtime-checked sqlx queries (no DB needed at build time).

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::Instrument;

type ApiError = (StatusCode, String);

/// Map an internal failure to a 500 — and always log it. This is an observability
/// tool: a silent 5xx (as a past decode error was) is undiagnosable from
/// watcher's own logs, so every internal error is recorded at ERROR here. The
/// active tracing span (each handler is `#[tracing::instrument]`ed) carries the
/// route, so the log line is attributable without threading it through by hand.
fn internal(e: impl std::fmt::Display) -> ApiError {
    let msg = e.to_string();
    tracing::error!(error = %msg, "api request failed with 500");
    (StatusCode::INTERNAL_SERVER_ERROR, msg)
}

/// GET /healthz — readiness probe: 200 when the DB is reachable, otherwise 503.
/// The body also reports whether retention has stalled; that is informational and
/// pages through an alert rule rather than gating traffic (see `Health::healthy`).
/// This gates *readiness*, not liveness: a DB outage should shed traffic, not kill
/// the process.
pub async fn healthz(State(pool): State<PgPool>) -> impl IntoResponse {
    let h = crate::selfmon::health(&pool).await;
    let status = if h.healthy() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = Json(serde_json::json!({
        "status": if h.healthy() { "ok" } else { "unhealthy" },
        "db": h.db_ok,
        "retention_stalled": h.retention_stalled,
        "retention_last_success_age_secs": h.retention_last_success_age_secs,
    }));
    (status, body)
}

// Query param structs carry `pub` fields so the MCP tool layer (src/mcp.rs) can
// build them and call the shared `query_*` functions below — the same code the
// HTTP handlers run, so both surfaces share every clamp and default window.
#[derive(Deserialize)]
pub struct TraceQuery {
    pub limit: Option<i64>,
    pub service: Option<String>,
    /// Substring match on the trace's root span name (operation).
    pub name: Option<String>,
    /// Attribute equality filter, `key=value`, matched against any span in the trace.
    pub attr: Option<String>,
    /// Only traces that contain at least one error span.
    #[serde(default)]
    pub errors_only: bool,
    /// Only traces at least this long (ms) — for finding slow traces.
    pub min_duration_ms: Option<f64>,
    /// Time window (RFC3339); both optional. Absent ends are unbounded.
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct TraceSummary {
    trace_id: String,
    service: Option<String>,
    root_name: Option<String>,
    start_time: DateTime<Utc>,
    end_time: DateTime<Utc>,
    duration_ms: f64,
    span_count: i64,
    error_count: i64,
}

/// GET /api/traces — recent traces, one row per trace_id.
#[tracing::instrument(skip_all)]
pub async fn list_traces(
    State(pool): State<PgPool>,
    Query(q): Query<TraceQuery>,
) -> Result<Json<Vec<TraceSummary>>, ApiError> {
    Ok(Json(query_traces(&pool, q).await.map_err(internal)?))
}

/// Hard ceiling (hours) on how far back a `spans`/`logs`-table query may
/// reach, even when the caller passes an explicit `from`. Without
/// this, the `COALESCE($n, now() - interval '24 hours')` default-window floor
/// below only applies when `from` is unset — an arbitrarily-far-past explicit
/// `from` would defeat it and full-scan the retention-deep table. Defaults to
/// the same 7-day ceiling most metric endpoints use (`resolve_window`'s
/// `max_hours` for facet/histogram); override with `WATCHER_MAX_QUERY_HOURS`.
/// Clamped to `[1, 8760]` (1 hour .. 1 year) so a misconfigured env
/// value can't disable the ceiling (0/negative) or resolve it to the distant
/// past and re-open the full-scan it exists to prevent (an absurdly large
/// value).
fn max_lookback_hours() -> i32 {
    parse_max_lookback_hours(std::env::var("WATCHER_MAX_QUERY_HOURS").ok().as_deref())
}

/// Pure helper behind `max_lookback_hours()`, extracted so the clamp can be
/// unit-tested without mutating process-global env state.
fn parse_max_lookback_hours(raw: Option<&str>) -> i32 {
    raw.and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(24 * 7)
        .clamp(1, 8760)
}

/// Parse an `attr=key=value` filter into JSONB containment candidates:
/// `(string_form, typed_form)`. The query string can't say whether `value` is
/// a string, but OTel attributes are typed and stored as such in `attributes`
/// (an int `code.line.number` is the JSON number `35`, not `"35"`), so a
/// string-only `{"key":"35"}` never matches it. When `value` parses as a JSON
/// number or bool the typed form carries that (`{"key":35}`); otherwise it
/// repeats the string form, so callers can always bind both and OR them — each
/// arm stays GIN-servable. Returns `(None, None)` for a missing/keyless filter.
fn attr_filter(attr: Option<&str>) -> (Option<serde_json::Value>, Option<serde_json::Value>) {
    let Some((k, v)) = attr
        .and_then(|s| s.split_once('='))
        .filter(|(k, _)| !k.is_empty())
    else {
        return (None, None);
    };
    let string_form = serde_json::json!({ k: v });
    let typed_form = match serde_json::from_str::<serde_json::Value>(v) {
        Ok(t @ (serde_json::Value::Number(_) | serde_json::Value::Bool(_))) => {
            serde_json::json!({ k: t })
        }
        _ => string_form.clone(),
    };
    (Some(string_form), Some(typed_form))
}

/// Recent-traces query shared by the HTTP handler and the MCP `search_traces`
/// tool. Applies the same limit clamp + default 24h window.
pub async fn query_traces(pool: &PgPool, q: TraceQuery) -> Result<Vec<TraceSummary>, sqlx::Error> {
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    // `key=value` → JSONB containment, matched against any span in the trace.
    let (attr_json, attr_typed) = attr_filter(q.attr.as_deref());
    // Time bounds the spans scanned (index-friendly). The service and attribute
    // filters select whole traces that *contain* a matching span via subqueries
    // (served by spans_service_start_idx / spans_attrs_gin) rather than dropping
    // the other spans — a plain `WHERE service = $1` would compute root, duration,
    // span and error counts over that service's fragment only. The remaining
    // trace-level filters (name / errors / duration) are HAVING, so the
    // per-trace aggregates stay computed over the whole trace.
    sqlx::query_as::<_, TraceSummary>(
        "SELECT trace_id,
                -- the trace is labelled by its root span (parentless), falling
                -- back to the earliest span when the root hasn't arrived yet
                -- (partial trace). Not max(service): that's alphabetical.
                (array_agg(service ORDER BY (parent_span_id IS NULL) DESC, start_time))[1] AS service,
                (array_agg(name ORDER BY (parent_span_id IS NULL) DESC, start_time))[1]    AS root_name,
                min(start_time)                                                AS start_time,
                max(end_time)                                                  AS end_time,
                -- ::float8 because Postgres 14+ extract() returns numeric, which sqlx won't decode into f64
                (extract(epoch FROM (max(end_time) - min(start_time))) * 1000.0)::float8 AS duration_ms,
                count(*)                                                       AS span_count,
                count(*) FILTER (WHERE status_code = 2)                        AS error_count
         FROM spans
         WHERE ($1::text IS NULL
                OR trace_id IN (
                     SELECT trace_id FROM spans
                     WHERE service = $1
                       AND start_time >= GREATEST(
                             COALESCE($2::timestamptz, now() - interval '24 hours'),
                             now() - make_interval(hours => $9::int)
                           )
                       AND ($3::timestamptz IS NULL OR start_time <= $3)))
           -- default to a recent window when unbounded so this can't turn into a
           -- full-table GROUP BY (which times out); the UI always passes a range.
           -- GREATEST clamps an explicit `from` to the max-lookback ceiling too,
           -- so it can't out-scan the default window. Computed here
           -- (rather than in Rust) so it's atomic with the same `now()`.
           AND start_time >= GREATEST(
                 COALESCE($2::timestamptz, now() - interval '24 hours'),
                 now() - make_interval(hours => $9::int)
               )
           AND ($3::timestamptz IS NULL OR start_time <= $3)
           AND ($6::jsonb IS NULL
                OR trace_id IN (SELECT trace_id FROM spans
                                WHERE attributes @> $6 OR attributes @> $10))
         GROUP BY trace_id
         HAVING ($5::text IS NULL
                 OR (array_agg(name ORDER BY (parent_span_id IS NULL) DESC, start_time))[1]
                    ILIKE '%' || $5 || '%')
            AND (NOT $7::bool OR count(*) FILTER (WHERE status_code = 2) > 0)
            AND ($8::float8 IS NULL
                 OR extract(epoch FROM (max(end_time) - min(start_time))) * 1000.0 >= $8)
         ORDER BY start_time DESC
         LIMIT $4",
    )
    .bind(q.service)
    .bind(q.from)
    .bind(q.to)
    .bind(limit)
    .bind(q.name)
    .bind(attr_json)
    .bind(q.errors_only)
    .bind(q.min_duration_ms)
    .bind(max_lookback_hours())
    .bind(attr_typed)
    .fetch_all(pool)
    .instrument(tracing::info_span!("db.query"))
    .await
}

#[derive(Serialize, sqlx::FromRow)]
pub struct SpanRow {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    service: Option<String>,
    name: String,
    kind: Option<i32>,
    start_time: DateTime<Utc>,
    end_time: DateTime<Utc>,
    duration_ms: f64,
    status_code: Option<i32>,
    status_message: Option<String>,
    attributes: serde_json::Value,
}

/// GET /api/traces/{trace_id} — all spans of a trace, ordered for waterfall rendering.
pub async fn get_trace(
    State(pool): State<PgPool>,
    Path(trace_id): Path<String>,
) -> Result<Json<Vec<SpanRow>>, ApiError> {
    Ok(Json(
        query_trace_spans(&pool, trace_id).await.map_err(internal)?,
    ))
}

/// All spans of one trace, shared by the HTTP handler and the MCP `get_trace` tool.
pub async fn query_trace_spans(
    pool: &PgPool,
    trace_id: String,
) -> Result<Vec<SpanRow>, sqlx::Error> {
    sqlx::query_as::<_, SpanRow>(
        "SELECT trace_id, span_id, parent_span_id, service, name, kind,
                start_time, end_time, duration_ms, status_code, status_message, attributes
         FROM spans
         WHERE trace_id = $1
         ORDER BY start_time ASC",
    )
    .bind(trace_id)
    .fetch_all(pool)
    .instrument(tracing::info_span!("db.query"))
    .await
}

#[derive(Deserialize)]
pub struct LogQuery {
    pub limit: Option<i64>,
    pub service: Option<String>,
    pub trace_id: Option<String>,
    /// Narrow to a single span's logs (used by the trace waterfall drill-down).
    pub span_id: Option<String>,
    pub q: Option<String>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    /// Attribute equality filter, `key=value` (e.g. `k8s.pod.name=api-7f`).
    pub attr: Option<String>,
    /// Minimum OTel `severity_number` (inclusive): 5 DEBUG, 9 INFO, 13 WARN,
    /// 17 ERROR, 21 FATAL. Logs without a severity are excluded when set.
    pub min_severity: Option<i32>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct LogRow {
    id: i64,
    time: DateTime<Utc>,
    trace_id: Option<String>,
    span_id: Option<String>,
    service: Option<String>,
    severity_number: Option<i32>,
    severity_text: Option<String>,
    body: Option<String>,
    attributes: serde_json::Value,
}

/// GET /api/logs — recent logs with optional service / trace_id / full-text /
/// minimum-severity filters.
#[tracing::instrument(skip_all)]
pub async fn list_logs(
    State(pool): State<PgPool>,
    Query(q): Query<LogQuery>,
) -> Result<Json<Vec<LogRow>>, ApiError> {
    Ok(Json(query_logs(&pool, q).await.map_err(internal)?))
}

/// Recent-logs query shared by the HTTP handler and the MCP `query_logs` tool.
pub async fn query_logs(pool: &PgPool, q: LogQuery) -> Result<Vec<LogRow>, sqlx::Error> {
    let limit = q.limit.unwrap_or(200).clamp(1, 2000);
    // `key=value` → JSONB containment `attributes @> {"key":"value"}`, which the
    // logs_attrs_gin index serves.
    let (attr_json, attr_typed) = attr_filter(q.attr.as_deref());
    sqlx::query_as::<_, LogRow>(
        "SELECT id, time, trace_id, span_id, service, severity_number, severity_text, body, attributes
         FROM logs
         WHERE ($1::text IS NULL OR service = $1)
           AND ($2::text IS NULL OR trace_id = $2)
           AND ($3::text IS NULL OR span_id = $3)
           AND ($4::text IS NULL OR body ILIKE '%' || $4 || '%')
           -- default to a recent window when unbounded, and clamp an explicit
           -- `from` to the max-lookback ceiling too, so a body ILIKE search for
           -- a rare/absent term can't full-scan the retention-deep `logs` table
           -- to satisfy ORDER BY time DESC LIMIT (mirrors query_traces' clamp above).
           AND time >= GREATEST(
                 COALESCE($5::timestamptz, now() - interval '24 hours'),
                 now() - make_interval(hours => $9::int)
               )
           AND ($6::timestamptz IS NULL OR time <= $6)
           AND ($7::jsonb IS NULL OR attributes @> $7 OR attributes @> $11)
           AND ($10::int IS NULL OR severity_number >= $10)
         ORDER BY time DESC
         LIMIT $8",
    )
    .bind(q.service)
    .bind(q.trace_id)
    .bind(q.span_id)
    .bind(q.q)
    .bind(q.from)
    .bind(q.to)
    .bind(attr_json)
    .bind(limit)
    .bind(max_lookback_hours())
    .bind(q.min_severity)
    .bind(attr_typed)
    .fetch_all(pool)
    .instrument(tracing::info_span!("db.query"))
    .await
}

#[derive(Deserialize)]
pub struct MetricQuery {
    pub limit: Option<i64>,
    pub service: Option<String>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct MetricSummary {
    name: String,
    service: Option<String>,
    kind: Option<String>,
    unit: Option<String>,
    last_time: DateTime<Utc>,
    last_value: Option<f64>,
    /// Up to 30 most-recent raw values (newest first) for an inline sparkline.
    spark: Option<Vec<f64>>,
    /// Histogram observation counts aligned 1:1 with `spark` (so the UI can turn
    /// a histogram's sum into an average-latency glyph: Δsum/Δcount). Null/zeros
    /// for non-histograms.
    count_spark: Option<Vec<f64>>,
    /// Histograms only: the most recent per-bucket counts, so the list can draw a
    /// mini distribution (the histogram's actual shape) rather than a line.
    dist: Option<Vec<i64>>,
    /// Distinct series seen in the recent sample. 1 for a plain metric; >1 flags
    /// a multi-series metric whose per-label breakdown lives in the chart.
    series_count: Option<i64>,
}

/// GET /api/metrics — one row per metric series with its latest value.
#[tracing::instrument(skip_all)]
pub async fn list_metrics(
    State(pool): State<PgPool>,
    Query(q): Query<MetricQuery>,
) -> Result<Json<Vec<MetricSummary>>, ApiError> {
    Ok(Json(query_metrics(&pool, q).await.map_err(internal)?))
}

/// Per-metric latest-value summary shared by the HTTP handler and the MCP
/// `query_metrics` tool.
pub async fn query_metrics(
    pool: &PgPool,
    q: MetricQuery,
) -> Result<Vec<MetricSummary>, sqlx::Error> {
    let limit = q.limit.unwrap_or(200).clamp(1, 2000);
    // Reading every point in the window to GROUP BY name was ~minutes at scale.
    // Instead: enumerate distinct names with a loose index scan (recursive CTE),
    // then per name read only the 30 most-recent points (via metrics_name_time_idx)
    // for the latest value + sparkline. Names with no points in the window drop out.
    sqlx::query_as::<_, MetricSummary>(
        "WITH RECURSIVE names AS (
             SELECT min(name) AS name FROM metrics
             UNION ALL
             SELECT (SELECT min(name) FROM metrics WHERE name > n.name)
             FROM names n WHERE n.name IS NOT NULL
         )
         SELECT n.name, r.service, r.kind, r.unit, r.last_time, r.last_value,
                r.spark, r.count_spark, r.series_count,
                CASE WHEN r.kind = 'histogram' THEN
                    (SELECT m.bucket_counts FROM metrics m
                     WHERE m.name = n.name AND m.bucket_counts IS NOT NULL
                     ORDER BY m.time DESC LIMIT 1)
                END AS dist
         FROM names n
         CROSS JOIN LATERAL (
             -- Read only the 30 most-recent points for the name (index-fast via
             -- metrics_name_time_idx) for the latest value + sparkline, plus a
             -- cheap count of distinct series in that sample so the list can flag
             -- multi-series metrics (×N) and point at the chart's per-label
             -- breakdown. A truly coherent per-series-summed spark needs
             -- per-series rollups (see metric_series_rollups) — too costly to compute
             -- per-request here, where this endpoint is polled.
             SELECT (array_agg(service ORDER BY time DESC))[1] AS service,
                    (array_agg(kind    ORDER BY time DESC))[1] AS kind,
                    (array_agg(unit    ORDER BY time DESC))[1] AS unit,
                    (array_agg(value   ORDER BY time DESC))[1] AS last_value,
                    max(time)                                  AS last_time,
                    array_agg(value ORDER BY time DESC) FILTER (WHERE value IS NOT NULL) AS spark,
                    array_agg(count::float8 ORDER BY time DESC) FILTER (WHERE value IS NOT NULL AND count IS NOT NULL) AS count_spark,
                    count(DISTINCT coalesce(attributes::text, '')) AS series_count
             FROM (
                 SELECT service, kind, unit, value, count, time, attributes
                 FROM metrics
                 WHERE name = n.name
                   AND ($1::text IS NULL OR service = $1)
                   AND ($2::timestamptz IS NULL OR time >= $2)
                   AND ($3::timestamptz IS NULL OR time <= $3)
                 ORDER BY time DESC
                 LIMIT 30
             ) recent
         ) r
         WHERE n.name IS NOT NULL AND r.last_time IS NOT NULL
         ORDER BY n.name
         LIMIT $4",
    )
    .bind(q.service)
    .bind(q.from)
    .bind(q.to)
    .bind(limit)
    .fetch_all(pool)
    .instrument(tracing::info_span!("db.query"))
    .await
}

/// Time-bucket width (seconds) used for rollups and raw-series bucketing.
/// Matches rollup.rs' `WATCHER_ROLLUP_BUCKET_SECS` so series points line up.
fn rollup_bucket_secs() -> f64 {
    std::env::var("WATCHER_ROLLUP_BUCKET_SECS")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|s| *s > 0.0)
        .unwrap_or(300.0)
}

/// Point count a chart plausibly renders usefully; wide-window rollup reads
/// coarsen their output bucket to stay near this bound rather than
/// returning one point per raw rollup bucket regardless of window width — a
/// 90-day series at the base 5-min bucket is ~26k points.
const TARGET_POINTS: f64 = 1000.0;

/// Adaptive output-bucket width (seconds) for a rollup-backed series/facet/
/// histogram read: the width, in whole multiples of the base rollup bucket
/// (`base`, from [`rollup_bucket_secs`]), that keeps `span_secs / width` under
/// [`TARGET_POINTS`]. A narrow window collapses to exactly `base` — unchanged,
/// full rollup resolution — and only widens once the window would otherwise
/// return more points than a chart can use. Because it's always a whole
/// multiple of `base`, every output bucket covers a fixed number of complete
/// rollup rows, so re-aggregating with `sum(sum) / nullif(sum(count), 0)` (a
/// count-weighted average) or `array_sum(bucket_counts)` stays exact — the same
/// fold ingest already uses to combine raw points into a rollup row, just
/// applied one level up.
fn output_bucket_secs(span_secs: f64, base: f64) -> f64 {
    if base <= 0.0 || span_secs <= 0.0 {
        return base;
    }
    let factor = (span_secs / base / TARGET_POINTS).ceil().max(1.0);
    base * factor
}

/// `resolve_window` plus the adaptive output-bucket width for the resolved
/// span — shared by every series/facet/histogram rollup read below.
fn resolve_window_and_width(
    hours: Option<i32>,
    default_hours: i32,
    max_hours: i32,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> (DateTime<Utc>, DateTime<Utc>, f64) {
    let (lo, hi) = resolve_window(hours, default_hours, max_hours, from, to);
    let width = output_bucket_secs((hi - lo).num_seconds() as f64, rollup_bucket_secs());
    (lo, hi, width)
}

/// Resolve a metric endpoint's window to concrete bounds, shared by every
/// series/facet/histogram/exemplar query below. An absolute `from`/`to`
/// takes precedence; either end may be omitted, in which case it falls back to
/// the `hours`-relative bound anchored on the *other* end (so `to` alone still
/// yields an `hours`-wide window ending at `to`, not at the real "now"). With
/// neither given, it's `hours` back from now — the original behavior.
///
/// The relative-hours path was already capped to `max_hours` (via `.clamp`
/// above); the absolute `from`/`to` path was not, so an over-wide explicit
/// window could out-scan it. Clamp the resolved span to the same
/// `max_hours` ceiling regardless of which path produced it, so an absolute
/// window can never load more than a relative one could.
fn resolve_window(
    hours: Option<i32>,
    default_hours: i32,
    max_hours: i32,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let hi = to.unwrap_or_else(Utc::now);
    let lo = from.unwrap_or_else(|| {
        hi - Duration::hours(hours.unwrap_or(default_hours).clamp(1, max_hours) as i64)
    });
    let max_span = Duration::hours(max_hours as i64);
    if hi - lo > max_span {
        (hi - max_span, hi)
    } else {
        (lo, hi)
    }
}

#[derive(Deserialize)]
pub struct SeriesQuery {
    pub name: String,
    pub service: Option<String>,
    pub hours: Option<i32>,
    /// Absolute window (RFC3339), taking precedence over `hours` when given —
    /// lets "metrics around this trace" render the trace's exact moment instead
    /// of an hours-back-from-now window. Either end may be omitted;
    /// an omitted end falls back to the `hours`-relative bound.
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct SeriesPoint {
    t: DateTime<Utc>,
    v: Option<f64>,
}

/// GET /api/metrics/series — a time series for one metric, stitched from the
/// per-series rollups, collapsed across series into one bucket-average value per
/// bucket. Rollups are maintained on ingest, so the current bucket is already
/// present (no raw stitch needed) and the series stays intact after raw is pruned.
pub async fn metric_series(
    State(pool): State<PgPool>,
    Query(q): Query<SeriesQuery>,
) -> Result<Json<Vec<SeriesPoint>>, ApiError> {
    Ok(Json(query_metric_series(&pool, q).await.map_err(internal)?))
}

/// Hard ceiling (hours) on `query_metric_series`'s window, sourced from
/// `WATCHER_RETENTION_DAYS` — the same knob `retention::prune_once`
/// prunes `metric_series_rollups` against — rather than a hard-wired constant,
/// so raising retention widens the queryable window without a code change.
/// Falls back to the sibling facet/histogram/hist_facet queries' fixed
/// `24 * 7` ceiling both when unset/unparsable and when retention is disabled
/// (`<= 0`), since a disabled sweep prunes nothing and shouldn't be read as an
/// unbounded scan window.
fn metric_series_max_hours() -> i32 {
    parse_retention_max_hours(std::env::var("WATCHER_RETENTION_DAYS").ok().as_deref())
}

/// Pure helper behind `metric_series_max_hours()`, extracted so it can be
/// unit-tested without mutating process-global env state.
fn parse_retention_max_hours(raw: Option<&str>) -> i32 {
    match raw.and_then(|s| s.parse::<i32>().ok()) {
        Some(days) if days > 0 => days * 24,
        _ => 24 * 7,
    }
}

/// One metric's collapsed time series, shared by the HTTP handler and the MCP
/// `metric_series` tool. Applies the same hours clamp, and honors an absolute
/// `from`/`to` window when given (see `SeriesQuery`). The ceiling used to be a
/// flat 90 days on the theory that the covering index makes the read
/// cheap and the adaptive output bucket below keeps the *result* bounded
/// regardless of window width — but `metric_series_rollups` is itself pruned at
/// `WATCHER_RETENTION_DAYS` (default 7), so anything past that structurally
/// holds no rows: widening the scan range there was pure waste. Capped to
/// `metric_series_max_hours()` instead, which tracks retention.
pub async fn query_metric_series(
    pool: &PgPool,
    q: SeriesQuery,
) -> Result<Vec<SeriesPoint>, sqlx::Error> {
    let (lo, hi, width) =
        resolve_window_and_width(q.hours, 24, metric_series_max_hours(), q.from, q.to);
    sqlx::query_as::<_, SeriesPoint>(
        "SELECT metric_bucket(bucket, $5) AS t, sum(sum) / nullif(sum(count), 0) AS v
         FROM metric_series_rollups
         WHERE name = $1 AND ($2::text IS NULL OR service = $2)
           AND bucket >= $3 AND bucket <= $4
         GROUP BY t
         ORDER BY t ASC",
    )
    .bind(q.name)
    .bind(q.service)
    .bind(lo)
    .bind(hi)
    .bind(width)
    .fetch_all(pool)
    .instrument(tracing::info_span!("db.query"))
    .await
}

#[derive(Deserialize)]
pub struct DimsQuery {
    name: String,
}

/// GET /api/metrics/dims — attribute keys a metric can be grouped by
/// (e.g. k8s.pod.name, k8s.node.name, k8s.container.name).
pub async fn metric_dims(
    State(pool): State<PgPool>,
    Query(q): Query<DimsQuery>,
) -> Result<Json<Vec<String>>, ApiError> {
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT key
         FROM metrics, jsonb_object_keys(attributes) AS key
         WHERE name = $1 AND time >= now() - interval '2 days'
         ORDER BY key",
    )
    .bind(q.name)
    .fetch_all(&pool)
    .instrument(tracing::info_span!("db.query"))
    .await
    .map_err(internal)?;
    Ok(Json(keys))
}

#[derive(Deserialize)]
pub struct GroupedQuery {
    name: String,
    group_by: String,
    hours: Option<i32>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct LabeledPoint {
    label: Option<String>,
    t: DateTime<Utc>,
    v: Option<f64>,
}

/// GET /api/metrics/series_grouped — one bucketed series per distinct value of
/// `group_by` (e.g. one line per pod). Raw points only, since rollups aggregate
/// the dimensions away — so this covers the raw-retention window.
pub async fn metric_series_grouped(
    State(pool): State<PgPool>,
    Query(q): Query<GroupedQuery>,
) -> Result<Json<Vec<LabeledPoint>>, ApiError> {
    let hours = q.hours.unwrap_or(6).clamp(1, 24 * 7);
    let width = rollup_bucket_secs();
    let rows = sqlx::query_as::<_, LabeledPoint>(
        "SELECT attributes->>$2 AS label,
                metric_bucket(time, $4) AS t,
                avg(value) AS v
         FROM metrics
         WHERE name = $1 AND attributes ? $2
           AND time >= now() - make_interval(hours => $3)
         GROUP BY label, t
         ORDER BY label NULLS LAST, t ASC",
    )
    .bind(&q.name)
    .bind(&q.group_by)
    .bind(hours)
    .bind(width)
    .fetch_all(&pool)
    .instrument(tracing::info_span!("db.query"))
    .await
    .map_err(internal)?;
    Ok(Json(rows))
}

// --- Exemplars (metric -> trace correlation) --------------------------------

#[derive(Deserialize)]
pub struct ExemplarQuery {
    name: String,
    service: Option<String>,
    hours: Option<i32>,
    /// Absolute window, taking precedence over `hours`; see `SeriesQuery::from`.
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct ExemplarPoint {
    t: DateTime<Utc>,
    v: Option<f64>,
    trace_id: String,
    span_id: Option<String>,
}

/// Cap on returned exemplars — a safety ceiling only (a busy metric with an
/// exemplar on every point shouldn't hand the chart thousands of dots).
const EXEMPLAR_MAX_POINTS: i64 = 200;

/// GET /api/metrics/exemplars — raw points for `name` that carry a sampled trace
/// exemplar, so a chart can plot a marker at that point linking straight to the
/// trace behind it. Reads the raw `metrics` table directly (unlike series/facet/
/// histogram, which read `metric_series_rollups`): exemplars are per-point and
/// rollups aggregate them away, so this only ever sees the raw-retention window
/// (`WATCHER_METRICS_RAW_DAYS`, a few hours by default) — correlational ("a trace
/// recorded in this window"), never causal, and it's a recent-debugging
/// affordance rather than history (see ADR 0011).
#[tracing::instrument(skip_all)]
pub async fn metric_exemplars(
    State(pool): State<PgPool>,
    Query(q): Query<ExemplarQuery>,
) -> Result<Json<Vec<ExemplarPoint>>, ApiError> {
    let (lo, hi) = resolve_window(q.hours, 6, 24 * 7, q.from, q.to);
    let rows: Vec<ExemplarPoint> = sqlx::query_as(
        "SELECT time AS t, value AS v, exemplar_trace_id AS trace_id, exemplar_span_id AS span_id
         FROM metrics
         WHERE name = $1 AND exemplar_trace_id IS NOT NULL
           AND ($2::text IS NULL OR service = $2)
           AND time >= $3 AND time <= $4
         ORDER BY time ASC
         LIMIT $5",
    )
    .bind(&q.name)
    .bind(&q.service)
    .bind(lo)
    .bind(hi)
    .bind(EXEMPLAR_MAX_POINTS)
    .fetch_all(&pool)
    .instrument(tracing::info_span!("db.query"))
    .await
    .map_err(internal)?;
    Ok(Json(rows))
}

// --- Faceted series (one line per full attribute set) ----------------------

#[derive(Deserialize)]
pub struct FacetQuery {
    name: String,
    hours: Option<i32>,
    /// Absolute window, taking precedence over `hours`; see `SeriesQuery::from`.
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
pub struct FacetSeries {
    /// The series' full attribute set; the UI labels each line by the keys that
    /// vary across the set (e.g. pod=a, cpu=0).
    attrs: serde_json::Value,
    points: Vec<SeriesPoint>,
}

#[derive(Serialize)]
pub struct FacetResponse {
    kind: Option<String>,
    /// true when values are per-second rates (a monotonic sum / counter).
    rated: bool,
    unit: Option<String>,
    series: Vec<FacetSeries>,
    /// Series omitted beyond the display cap (0 if none).
    truncated: i64,
}

// Generous safety ceiling only — normal metrics return every series. Past this a
// browser would choke on the sparkline count, so we report the remainder.
const FACET_MAX_SERIES: usize = 500;

#[derive(sqlx::FromRow)]
struct FacetRow {
    attrs: serde_json::Value,
    t: DateTime<Utc>,
    avg: Option<f64>,
    last: Option<f64>,
}

/// GET /api/metrics/facet — one bucketed series per distinct attribute set, so a
/// per-pod/per-cpu metric shows each real series instead of one blended line.
/// Gauges plot the bucket average; monotonic sums (counters) are differenced
/// into a per-second rate. Top series by activity; the rest are reported as a
/// count, never silently dropped.
#[tracing::instrument(skip_all)]
pub async fn metric_facet(
    State(pool): State<PgPool>,
    Query(q): Query<FacetQuery>,
) -> Result<Json<FacetResponse>, ApiError> {
    let (lo, hi, width) = resolve_window_and_width(q.hours, 6, 24 * 7, q.from, q.to);

    // kind / monotonicity / unit are constant per metric name; read the most
    // recent from raw or rollup (raw may be pruned past metrics_raw_days).
    //
    // `kind` is decoded as Option: metric_series_rollups.kind is a nullable column
    // (unlike metrics.kind), so a rollup row can carry a NULL kind. Decoding it as a
    // bare String made this handler 500 with "unexpected null" for any metric whose
    // latest meta row is such a rollup — a null kind just means "unknown".
    let meta: Option<(Option<String>, Option<bool>, Option<String>)> = sqlx::query_as(
        "SELECT kind, is_monotonic, unit FROM (
             (SELECT kind, is_monotonic, unit, time AS t FROM metrics
              WHERE name = $1 ORDER BY time DESC LIMIT 1)
             UNION ALL
             (SELECT kind, is_monotonic, unit, bucket AS t FROM metric_series_rollups
              WHERE name = $1 ORDER BY bucket DESC LIMIT 1)
         ) z ORDER BY t DESC LIMIT 1",
    )
    .bind(&q.name)
    .fetch_optional(&pool)
    .instrument(tracing::info_span!("db.query"))
    .await
    .map_err(internal)?;
    let (kind, is_monotonic, unit) = match meta {
        Some((k, m, u)) => (k, m.unwrap_or(false), u),
        None => {
            return Ok(Json(FacetResponse {
                kind: None,
                rated: false,
                unit: None,
                series: vec![],
                truncated: 0,
            }))
        }
    };
    let rated = kind.as_deref() == Some("sum") && is_monotonic;

    // Per-series points straight from the downsampled rollup — index-fast, no
    // raw scan. Rollups are maintained on ingest, so the current (still-filling)
    // bucket is present, just partial. avg = bucket mean (gauges), re-aggregated
    // as a count-weighted average across the adaptive output bucket (same
    // fold as `query_metric_series`); last = cumulative level (counters, for rate
    // differencing) — monotonic non-decreasing outside a reset, so the max seen
    // within the output bucket is its most recent value.
    let rows: Vec<FacetRow> = sqlx::query_as(
        "SELECT attrs, metric_bucket(bucket, $4) AS t,
                sum(sum) / nullif(sum(count), 0) AS avg,
                max(max) AS last
         FROM metric_series_rollups
         WHERE name = $1 AND bucket >= $2 AND bucket <= $3
         GROUP BY attrs, t
         ORDER BY t ASC",
    )
    .bind(&q.name)
    .bind(lo)
    .bind(hi)
    .bind(width)
    .fetch_all(&pool)
    .instrument(tracing::info_span!("db.query"))
    .await
    .map_err(internal)?;

    // Group rows into series keyed by their attribute set.
    let mut map: std::collections::BTreeMap<String, (serde_json::Value, Vec<FacetRow>)> =
        std::collections::BTreeMap::new();
    for r in rows {
        let key = r.attrs.to_string();
        map.entry(key)
            .or_insert_with(|| (r.attrs.clone(), Vec::new()))
            .1
            .push(r);
    }

    let mut series: Vec<FacetSeries> = map
        .into_values()
        .map(|(attrs, pts)| {
            let points = if rated {
                // Difference the cumulative level into a per-second rate; a reset
                // (level drops) yields 0 rather than a spurious negative spike.
                let mut out = Vec::with_capacity(pts.len());
                let mut prev: Option<(DateTime<Utc>, f64)> = None;
                for r in pts {
                    let v = match (prev, r.last) {
                        (Some((pt, pv)), Some(cur)) => {
                            let dt = (r.t - pt).num_seconds() as f64;
                            if dt > 0.0 && cur >= pv {
                                Some((cur - pv) / dt)
                            } else {
                                Some(0.0)
                            }
                        }
                        _ => None,
                    };
                    if let Some(c) = r.last {
                        prev = Some((r.t, c));
                    }
                    out.push(SeriesPoint { t: r.t, v });
                }
                out
            } else {
                pts.into_iter()
                    .map(|r| SeriesPoint { t: r.t, v: r.avg })
                    .collect()
            };
            FacetSeries { attrs, points }
        })
        .collect();

    // Most-active series first; cap and report the remainder.
    series.sort_by_key(|b| std::cmp::Reverse(b.points.len()));
    let truncated = series.len().saturating_sub(FACET_MAX_SERIES) as i64;
    series.truncate(FACET_MAX_SERIES);

    Ok(Json(FacetResponse {
        kind,
        rated,
        unit,
        series,
        truncated,
    }))
}

// --- Histogram percentiles + heatmap ---------------------------------------

#[derive(Deserialize)]
pub struct HistQuery {
    name: String,
    hours: Option<i32>,
    /// Absolute window, taking precedence over `hours`; see `SeriesQuery::from`.
    /// Shared by both `metric_histogram` and `metric_hist_facet` below.
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
pub struct HistBucket {
    t: DateTime<Utc>,
    /// Per-value-bucket observation counts (heatmap row), aligned to `bounds`.
    counts: Vec<i64>,
    p50: Option<f64>,
    p95: Option<f64>,
    p99: Option<f64>,
}

#[derive(Serialize)]
pub struct HistResponse {
    /// Explicit upper bounds shared by the buckets (length = counts - 1).
    bounds: Vec<f64>,
    unit: Option<String>,
    buckets: Vec<HistBucket>,
}

#[derive(sqlx::FromRow)]
struct HistRow {
    t: DateTime<Utc>,
    bounds: Option<Vec<f64>>,
    counts: Option<Vec<i64>>,
    unit: Option<String>,
}

/// GET /api/metrics/histogram — per-time-bucket distribution for a histogram
/// metric: the summed bucket counts (a heatmap row) plus p50/p95/p99 computed by
/// linear interpolation across the buckets. Counts are summed within each time
/// bucket (delta temporality — each data point carries its interval's counts).
#[tracing::instrument(skip_all)]
pub async fn metric_histogram(
    State(pool): State<PgPool>,
    Query(q): Query<HistQuery>,
) -> Result<Json<HistResponse>, ApiError> {
    let (lo, hi, width) = resolve_window_and_width(q.hours, 6, 24 * 7, q.from, q.to);

    // Per-series rollup counts, first re-aggregated per series into the adaptive
    // output bucket (`array_sum`/`min(bounds)`, the same fold ingest
    // uses to combine raw points into a rollup row — see `insert_histograms`),
    // then the Rust pass below sums across series per time bucket.
    let rows: Vec<HistRow> = sqlx::query_as(
        "SELECT metric_bucket(bucket, $4) AS t, min(bucket_bounds) AS bounds,
                array_sum(bucket_counts) AS counts, min(unit) AS unit
         FROM metric_series_rollups
         WHERE name = $1 AND kind = 'histogram' AND bucket_counts IS NOT NULL
           AND bucket >= $2 AND bucket <= $3
         GROUP BY series_key, t
         ORDER BY t ASC",
    )
    .bind(&q.name)
    .bind(lo)
    .bind(hi)
    .bind(width)
    .fetch_all(&pool)
    .instrument(tracing::info_span!("db.query"))
    .await
    .map_err(internal)?;

    // Element-wise sum the counts within each time bucket. Use the first row's
    // bounds as the reference and skip points with a mismatched schema.
    let mut bounds: Vec<f64> = Vec::new();
    let mut unit: Option<String> = None;
    let mut agg: std::collections::BTreeMap<i64, (DateTime<Utc>, Vec<i64>)> =
        std::collections::BTreeMap::new();
    for r in rows {
        let (b, c) = match (r.bounds, r.counts) {
            (Some(b), Some(c)) if c.len() == b.len() + 1 => (b, c),
            _ => continue,
        };
        if bounds.is_empty() {
            bounds = b;
            unit = r.unit;
        }
        if c.len() != bounds.len() + 1 {
            continue;
        }
        let entry = agg
            .entry(r.t.timestamp())
            .or_insert_with(|| (r.t, vec![0i64; c.len()]));
        for (s, v) in entry.1.iter_mut().zip(c.iter()) {
            *s += *v;
        }
    }

    let buckets = agg
        .into_values()
        .map(|(t, counts)| HistBucket {
            p50: hist_quantile(&bounds, &counts, 0.50),
            p95: hist_quantile(&bounds, &counts, 0.95),
            p99: hist_quantile(&bounds, &counts, 0.99),
            t,
            counts,
        })
        .collect();

    Ok(Json(HistResponse {
        bounds,
        unit,
        buckets,
    }))
}

/// Linear-interpolated quantile from explicit-bound histogram buckets, à la
/// Prometheus `histogram_quantile`. `bounds` are the upper bounds; `counts` has
/// one extra entry for the +Inf overflow bucket.
fn hist_quantile(bounds: &[f64], counts: &[i64], q: f64) -> Option<f64> {
    let total: i64 = counts.iter().sum();
    if total == 0 || bounds.is_empty() {
        return None;
    }
    let rank = q * total as f64;
    let mut cum = 0i64;
    for (i, &c) in counts.iter().enumerate() {
        let prev_cum = cum;
        cum += c;
        if cum as f64 >= rank {
            let lower = if i == 0 { 0.0 } else { bounds[i - 1] };
            // +Inf overflow bucket: clamp to the largest finite bound.
            let upper = match bounds.get(i) {
                Some(&u) => u,
                None => return bounds.last().copied(),
            };
            if c == 0 {
                return Some(upper);
            }
            let frac = (rank - prev_cum as f64) / c as f64;
            return Some(lower + (upper - lower) * frac);
        }
    }
    bounds.last().copied()
}

// --- Per-series histogram percentiles (for the expandable list) ------------

#[derive(Serialize)]
pub struct HistFacetPoint {
    t: DateTime<Utc>,
    p50: Option<f64>,
    p95: Option<f64>,
    p99: Option<f64>,
}

#[derive(Serialize)]
pub struct HistFacetSeries {
    attrs: serde_json::Value,
    points: Vec<HistFacetPoint>,
    /// This series' most recent per-bucket counts, so the row can draw the
    /// distribution shape (bars) rather than just a percentile line.
    dist: Vec<i64>,
}

#[derive(Serialize)]
pub struct HistFacetResponse {
    unit: Option<String>,
    /// Bucket upper bounds shared by the series' `dist` arrays.
    bounds: Vec<f64>,
    series: Vec<HistFacetSeries>,
    truncated: i64,
}

#[derive(sqlx::FromRow)]
struct HistFacetRow {
    attrs: serde_json::Value,
    t: DateTime<Utc>,
    bounds: Option<Vec<f64>>,
    counts: Option<Vec<i64>>,
    unit: Option<String>,
}

/// GET /api/metrics/hist_facet — per-series p50/p95/p99 over time for a histogram
/// metric, so the expandable list can show each series' latest percentiles and a
/// p95 trend. Rollup-backed (+ recent raw), interpolated with `hist_quantile`.
#[tracing::instrument(skip_all)]
pub async fn metric_hist_facet(
    State(pool): State<PgPool>,
    Query(q): Query<HistQuery>,
) -> Result<Json<HistFacetResponse>, ApiError> {
    let (lo, hi, width) = resolve_window_and_width(q.hours, 6, 24 * 7, q.from, q.to);

    // Re-aggregated per series into the adaptive output bucket, same
    // fold as `metric_histogram` above.
    let rows: Vec<HistFacetRow> = sqlx::query_as(
        "SELECT attrs, metric_bucket(bucket, $4) AS t, min(bucket_bounds) AS bounds,
                array_sum(bucket_counts) AS counts, min(unit) AS unit
         FROM metric_series_rollups
         WHERE name = $1 AND kind = 'histogram' AND bucket_counts IS NOT NULL
           AND bucket >= $2 AND bucket <= $3
         GROUP BY attrs, t
         ORDER BY t ASC",
    )
    .bind(&q.name)
    .bind(lo)
    .bind(hi)
    .bind(width)
    .fetch_all(&pool)
    .instrument(tracing::info_span!("db.query"))
    .await
    .map_err(internal)?;

    let mut unit: Option<String> = None;
    let mut bounds: Vec<f64> = Vec::new();
    // Rows are ordered t ASC, so the last counts seen per series is the latest
    // distribution.
    #[allow(clippy::type_complexity)]
    let mut map: std::collections::BTreeMap<
        String,
        (serde_json::Value, Vec<HistFacetPoint>, Vec<i64>),
    > = std::collections::BTreeMap::new();
    for r in rows {
        if unit.is_none() {
            unit = r.unit;
        }
        let (b, c) = match (r.bounds, r.counts) {
            (Some(b), Some(c)) if c.len() == b.len() + 1 => (b, c),
            _ => continue,
        };
        if bounds.is_empty() {
            bounds = b.clone();
        }
        let point = HistFacetPoint {
            t: r.t,
            p50: hist_quantile(&b, &c, 0.50),
            p95: hist_quantile(&b, &c, 0.95),
            p99: hist_quantile(&b, &c, 0.99),
        };
        let entry = map
            .entry(r.attrs.to_string())
            .or_insert_with(|| (r.attrs, Vec::new(), Vec::new()));
        entry.1.push(point);
        entry.2 = c;
    }

    let mut series: Vec<HistFacetSeries> = map
        .into_values()
        .map(|(attrs, points, dist)| HistFacetSeries {
            attrs,
            points,
            dist,
        })
        .collect();
    series.sort_by_key(|b| std::cmp::Reverse(b.points.len()));
    let truncated = series.len().saturating_sub(FACET_MAX_SERIES) as i64;
    series.truncate(FACET_MAX_SERIES);

    Ok(Json(HistFacetResponse {
        unit,
        bounds,
        series,
        truncated,
    }))
}

#[derive(Deserialize)]
pub struct RedQuery {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct ServiceRed {
    service: String,
    spans: i64,
    errors: i64,
    error_rate: f64,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    p99_ms: Option<f64>,
}

/// GET /api/services — RED (Rate, Errors, Duration) per service over a window:
/// span count, error count + rate, and latency p50/p95/p99.
#[tracing::instrument(skip_all)]
pub async fn service_red(
    State(pool): State<PgPool>,
    Query(q): Query<RedQuery>,
) -> Result<Json<Vec<ServiceRed>>, ApiError> {
    Ok(Json(query_service_red(&pool, q).await.map_err(internal)?))
}

/// Per-service RED query shared by the HTTP handler and the MCP `list_services`
/// tool. Keeps the same default 24h window.
pub async fn query_service_red(pool: &PgPool, q: RedQuery) -> Result<Vec<ServiceRed>, sqlx::Error> {
    sqlx::query_as::<_, ServiceRed>(
        "SELECT service,
                count(*)                                AS spans,
                count(*) FILTER (WHERE status_code = 2) AS errors,
                (count(*) FILTER (WHERE status_code = 2))::float8
                    / nullif(count(*), 0)::float8       AS error_rate,
                percentile_cont(0.5)  WITHIN GROUP (ORDER BY duration_ms) AS p50_ms,
                percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms) AS p95_ms,
                percentile_cont(0.99) WITHIN GROUP (ORDER BY duration_ms) AS p99_ms
         FROM spans
         WHERE service IS NOT NULL
           -- default to a recent window when unbounded so the per-service
           -- percentile aggregate can't full-scan the spans table and time out.
           -- GREATEST clamps an explicit `from` to the max-lookback ceiling too,
           -- so it can't out-scan the default window.
           AND start_time >= GREATEST(
                 COALESCE($1::timestamptz, now() - interval '24 hours'),
                 now() - make_interval(hours => $3::int)
               )
           AND ($2::timestamptz IS NULL OR start_time <= $2)
         GROUP BY service
         ORDER BY spans DESC",
    )
    .bind(q.from)
    .bind(q.to)
    .bind(max_lookback_hours())
    .fetch_all(pool)
    .instrument(tracing::info_span!("db.query"))
    .await
}

#[derive(Serialize, sqlx::FromRow)]
struct ServiceEdge {
    source: String,
    target: String,
    calls: i64,
}

#[derive(Serialize)]
pub struct ServiceMap {
    nodes: Vec<String>,
    edges: Vec<ServiceEdge>,
}

/// GET /api/servicemap — service dependency graph derived from span parent/child links.
#[tracing::instrument(skip_all)]
pub async fn service_map(State(pool): State<PgPool>) -> Result<Json<ServiceMap>, ApiError> {
    Ok(Json(query_service_map(&pool).await.map_err(internal)?))
}

/// Service dependency graph shared by the HTTP handler and the MCP `service_map`
/// tool.
pub async fn query_service_map(pool: &PgPool) -> Result<ServiceMap, sqlx::Error> {
    // Current topology only: bound to the recent window so this is a tiny
    // index scan, not a self-join over the whole (retention-deep) spans table.
    let nodes: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT service FROM spans
         WHERE service IS NOT NULL AND start_time > now() - interval '1 hour'
         ORDER BY 1",
    )
    .fetch_all(pool)
    .instrument(tracing::info_span!("db.query"))
    .await?;

    let edges = sqlx::query_as::<_, ServiceEdge>(
        "SELECT parent.service AS source, child.service AS target, count(*) AS calls
         FROM spans child
         JOIN spans parent
           ON child.parent_span_id = parent.span_id
          AND child.trace_id = parent.trace_id
         WHERE child.start_time > now() - interval '1 hour'
           AND parent.service IS NOT NULL
           AND child.service IS NOT NULL
           AND parent.service IS DISTINCT FROM child.service
         GROUP BY parent.service, child.service
         ORDER BY calls DESC",
    )
    .fetch_all(pool)
    .instrument(tracing::info_span!("db.query"))
    .await?;

    Ok(ServiceMap { nodes, edges })
}

// ---------------------------------------------------------------------------
// Alerts
// ---------------------------------------------------------------------------

#[derive(Serialize, sqlx::FromRow)]
pub struct AlertRuleView {
    id: i64,
    name: String,
    metric: String,
    service: Option<String>,
    comparator: String,
    threshold: f64,
    agg: String,
    window_secs: i32,
    enabled: bool,
    created_at: DateTime<Utc>,
    /// True when the rule has an unresolved (open) event.
    firing: bool,
    /// The watched metric's kind (gauge | sum | histogram) and unit, joined so the
    /// UI can deep-link to the right chart type — a histogram alert must open the
    /// histogram view, not a line chart. Null if the metric has no points yet.
    kind: Option<String>,
    unit: Option<String>,
}

// The `m.kind, m.unit` columns come from the LATERAL join below: the most-recent
// kind/unit for the rule's metric (both constant per metric name), read from raw or
// rollup since raw may be pruned past retention. The UI uses them to deep-link to
// the correct chart type. Correlated on the `r`-aliased alert_rules row.

/// GET /api/alerts — all rules with their current firing state.
pub async fn list_alerts(State(pool): State<PgPool>) -> Result<Json<Vec<AlertRuleView>>, ApiError> {
    Ok(Json(query_alerts(&pool).await.map_err(internal)?))
}

/// Alert rules with firing state, shared by the HTTP handler and the MCP
/// `list_alerts` tool.
pub async fn query_alerts(pool: &PgPool) -> Result<Vec<AlertRuleView>, sqlx::Error> {
    sqlx::query_as::<_, AlertRuleView>(
        "SELECT r.id, r.name, r.metric, r.service, r.comparator, r.threshold, r.agg,
                r.window_secs, r.enabled, r.created_at,
                (e.id IS NOT NULL) AS firing, m.kind, m.unit
         FROM alert_rules r
         -- Only an *activated* open event counts as firing: a pending event (a
         -- breach still dwelling toward its `for` window) has active_at NULL and
         -- must not surface as firing until it matures. See alerts.rs / ADR 0015.
         LEFT JOIN alert_events e
                ON e.rule_id = r.id AND e.resolved_at IS NULL AND e.active_at IS NOT NULL
         LEFT JOIN LATERAL (
             SELECT kind, unit FROM (
                 (SELECT kind, unit, time AS t FROM metrics
                  WHERE name = r.metric ORDER BY time DESC LIMIT 1)
                 UNION ALL
                 (SELECT kind, unit, bucket AS t FROM metric_series_rollups
                  WHERE name = r.metric ORDER BY bucket DESC LIMIT 1)
             ) z ORDER BY t DESC LIMIT 1
         ) m ON true
         ORDER BY r.created_at DESC",
    )
    .fetch_all(pool)
    .instrument(tracing::info_span!("db.query"))
    .await
}

// Rules are declarative (reconciled from config on startup — see alerts.rs), so
// there is no create/delete API; `/api/alerts` is read-only.

#[derive(Deserialize)]
pub struct EventQuery {
    pub limit: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct AlertEventView {
    id: i64,
    rule_id: i64,
    rule_name: String,
    metric: String,
    value: Option<f64>,
    fired_at: DateTime<Utc>,
    resolved_at: Option<DateTime<Utc>>,
    /// Watched metric's kind/unit — same join as the rules view, so a deep-link
    /// from an event history strip lands on the correct chart type.
    kind: Option<String>,
    unit: Option<String>,
}

/// GET /api/alerts/events — recent firing/resolved transitions, newest first.
pub async fn list_alert_events(
    State(pool): State<PgPool>,
    Query(q): Query<EventQuery>,
) -> Result<Json<Vec<AlertEventView>>, ApiError> {
    Ok(Json(query_alert_events(&pool, q).await.map_err(internal)?))
}

/// Recent alert transitions, shared by the HTTP handler and the MCP
/// `alert_events` tool. Applies the same limit clamp.
pub async fn query_alert_events(
    pool: &PgPool,
    q: EventQuery,
) -> Result<Vec<AlertEventView>, sqlx::Error> {
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    sqlx::query_as::<_, AlertEventView>(
        // Same metric-metadata LATERAL join as list_alerts (see note there).
        "SELECT e.id, e.rule_id, r.name AS rule_name, r.metric, e.value, e.fired_at,
                e.resolved_at, m.kind, m.unit
         FROM alert_events e
         JOIN alert_rules r ON r.id = e.rule_id
         LEFT JOIN LATERAL (
             SELECT kind, unit FROM (
                 (SELECT kind, unit, time AS t FROM metrics
                  WHERE name = r.metric ORDER BY time DESC LIMIT 1)
                 UNION ALL
                 (SELECT kind, unit, bucket AS t FROM metric_series_rollups
                  WHERE name = r.metric ORDER BY bucket DESC LIMIT 1)
             ) z ORDER BY t DESC LIMIT 1
         ) m ON true
         -- A pending (not-yet-activated) event is not a transition; only surface
         -- events that actually fired so the feed stays an honest firing/resolved log.
         WHERE e.active_at IS NOT NULL
         ORDER BY e.fired_at DESC
         LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .instrument(tracing::info_span!("db.query"))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    /// A `MakeWriter` that appends everything the subscriber emits into a shared
    /// buffer, so a test can assert on what was logged.
    #[derive(Clone, Default)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> MakeWriter<'a> for BufWriter {
        type Writer = BufWriter;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    // Every 5xx must be diagnosable from watcher's own logs. `internal()`
    // maps to a 500 AND logs the error at ERROR — this proves it does both.
    #[test]
    fn internal_logs_the_error_and_returns_500() {
        let buf = BufWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_max_level(tracing::Level::ERROR)
            .finish();

        let (status, body) = tracing::subscriber::with_default(subscriber, || {
            internal("decode blew up: unexpected null")
        });

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, "decode blew up: unexpected null");
        let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("ERROR") && logged.contains("decode blew up: unexpected null"),
            "the 500 was not logged; captured: {logged:?}"
        );
    }

    // An explicit `from`/`to` used to bypass the relative-hours `max_hours`
    // clamp entirely — this proves the absolute path is now capped to the same
    // ceiling.
    #[test]
    fn resolve_window_clamps_over_wide_absolute_span_to_max_hours() {
        let hi = Utc::now();
        let from = hi - Duration::days(30);
        let (lo, resolved_hi) = resolve_window(None, 24, 24 * 7, Some(from), Some(hi));
        assert_eq!(resolved_hi, hi);
        assert_eq!(
            lo,
            hi - Duration::hours(24 * 7),
            "a 30-day span should be clamped down to the 7-day max_hours ceiling"
        );
    }

    #[test]
    fn resolve_window_leaves_absolute_span_within_max_hours_unchanged() {
        let hi = Utc::now();
        let from = hi - Duration::hours(3);
        let (lo, resolved_hi) = resolve_window(None, 24, 24 * 7, Some(from), Some(hi));
        assert_eq!(resolved_hi, hi);
        assert_eq!(
            lo, from,
            "a span already within max_hours must pass through untouched"
        );
    }

    // No regression: the pre-existing relative `hours` path already clamped via
    // `.clamp(1, max_hours)` before this fix, and must resolve to exactly the
    // same window now that the absolute path is also clamped.
    #[test]
    fn resolve_window_relative_hours_path_is_unaffected() {
        let hi = Utc::now();
        let (lo, resolved_hi) = resolve_window(Some(48), 24, 24 * 7, None, Some(hi));
        assert_eq!(resolved_hi, hi);
        assert_eq!(lo, hi - Duration::hours(48));
    }

    // A pathologically large WATCHER_MAX_QUERY_HOURS must not resolve
    // the ceiling to the distant past and re-open the full-scan the clamp above closed.
    #[test]
    fn parse_max_lookback_hours_clamps_huge_value_to_one_year() {
        assert_eq!(parse_max_lookback_hours(Some("999999999")), 8760);
    }

    // Zero/negative must not disable the ceiling entirely.
    #[test]
    fn parse_max_lookback_hours_clamps_zero_and_negative_to_one_hour() {
        assert_eq!(parse_max_lookback_hours(Some("0")), 1);
        assert_eq!(parse_max_lookback_hours(Some("-5")), 1);
    }

    #[test]
    fn parse_max_lookback_hours_defaults_to_one_week_when_unset_or_invalid() {
        assert_eq!(parse_max_lookback_hours(None), 24 * 7);
        assert_eq!(parse_max_lookback_hours(Some("not a number")), 24 * 7);
    }

    #[test]
    fn parse_max_lookback_hours_leaves_in_range_value_unchanged() {
        assert_eq!(parse_max_lookback_hours(Some("48")), 48);
    }

    #[test]
    fn attr_filter_adds_typed_form_for_numbers_and_bools() {
        use serde_json::json;
        assert_eq!(
            attr_filter(Some("code.line.number=35")),
            (
                Some(json!({"code.line.number": "35"})),
                Some(json!({"code.line.number": 35}))
            )
        );
        assert_eq!(
            attr_filter(Some("ratio=0.5")),
            (Some(json!({"ratio": "0.5"})), Some(json!({"ratio": 0.5})))
        );
        assert_eq!(
            attr_filter(Some("retry=true")),
            (Some(json!({"retry": "true"})), Some(json!({"retry": true})))
        );
        // Plain strings (and JSON-looking non-scalars) only match as strings.
        for raw in ["k8s.pod.name=api-7f", "x=null", "x=[1]", "x=\"q\""] {
            let (s, t) = attr_filter(Some(raw));
            assert_eq!(s, t, "{raw}");
        }
        // Value may itself contain '=' (split on the first one only).
        assert_eq!(attr_filter(Some("q=a=b")).0, Some(json!({"q": "a=b"})));
        assert_eq!(attr_filter(Some("=35")), (None, None));
        assert_eq!(attr_filter(Some("no-equals")), (None, None));
        assert_eq!(attr_filter(None), (None, None));
    }

    // At the default 7-day retention, the series ceiling must match
    // the sibling facet/histogram/hist_facet queries' fixed `24 * 7` — the old
    // 90-day ceiling scanned 83 days of range that retention had already
    // pruned to nothing.
    #[test]
    fn parse_retention_max_hours_matches_sibling_ceiling_at_default_retention() {
        assert_eq!(parse_retention_max_hours(None), 24 * 7);
    }

    #[test]
    fn parse_retention_max_hours_tracks_a_non_default_retention() {
        assert_eq!(parse_retention_max_hours(Some("3")), 24 * 3);
        assert_eq!(parse_retention_max_hours(Some("30")), 24 * 30);
    }

    // A disabled sweep (`<= 0`) prunes nothing, but must not be read as license
    // to scan an unbounded range — fall back to the sibling ceiling instead.
    #[test]
    fn parse_retention_max_hours_falls_back_to_sibling_ceiling_when_retention_disabled() {
        assert_eq!(parse_retention_max_hours(Some("0")), 24 * 7);
        assert_eq!(parse_retention_max_hours(Some("-1")), 24 * 7);
    }

    #[test]
    fn parse_retention_max_hours_falls_back_to_sibling_ceiling_when_invalid() {
        assert_eq!(parse_retention_max_hours(Some("not a number")), 24 * 7);
    }

    // Acceptance criterion: a >retention window request is clamped to the
    // retention bound, exactly like the absolute-window clamp test above
    // — but driven by the retention-derived ceiling instead of a literal.
    #[test]
    fn resolve_window_clamps_series_window_to_retention_ceiling() {
        let hi = Utc::now();
        let from = hi - Duration::days(90);
        let (lo, resolved_hi) = resolve_window(
            None,
            24,
            parse_retention_max_hours(None),
            Some(from),
            Some(hi),
        );
        assert_eq!(resolved_hi, hi);
        assert_eq!(
            lo,
            hi - Duration::hours(24 * 7),
            "a 90-day span should be clamped down to the 7-day retention ceiling"
        );
    }

    // A narrow window (well under TARGET_POINTS * base) must collapse
    // to exactly `base` — unwidened, full rollup resolution — so a short-range
    // chart's points are unaffected.
    #[test]
    fn output_bucket_secs_narrow_window_collapses_to_base() {
        assert_eq!(output_bucket_secs(3_600.0, 300.0), 300.0, "1h span");
        assert_eq!(
            output_bucket_secs(300.0 * TARGET_POINTS, 300.0),
            300.0,
            "exactly at the TARGET_POINTS boundary must still be the base width"
        );
    }

    // A 90-day window at the base 300s bucket is ~25,920 raw points; the width
    // must scale up so the output stays under TARGET_POINTS, in a whole
    // multiple of the base bucket (so re-aggregation folds complete rollup rows).
    #[test]
    fn output_bucket_secs_wide_window_scales_up_in_whole_base_multiples() {
        let span = 90.0 * 24.0 * 3600.0;
        let w = output_bucket_secs(span, 300.0);
        assert_eq!(w, 7_800.0, "300 * ceil(25920 / 1000) = 300 * 26");
        assert_eq!(
            w % 300.0,
            0.0,
            "must be a whole multiple of the base bucket"
        );
        assert!(
            span / w <= TARGET_POINTS,
            "resulting point count {} must stay under TARGET_POINTS",
            span / w
        );
    }

    // Just one point over the TARGET_POINTS boundary must still widen (ceil,
    // not floor/round) — otherwise a window one point over the target would
    // silently return more than TARGET_POINTS points.
    #[test]
    fn output_bucket_secs_rounds_up_past_the_boundary() {
        let span = 300.0 * (TARGET_POINTS + 1.0);
        assert_eq!(output_bucket_secs(span, 300.0), 600.0);
    }

    // Degenerate inputs must not divide by zero or return a non-finite width.
    #[test]
    fn output_bucket_secs_handles_degenerate_inputs() {
        assert_eq!(output_bucket_secs(0.0, 300.0), 300.0);
        assert_eq!(output_bucket_secs(-100.0, 300.0), 300.0);
        assert_eq!(output_bucket_secs(3_600.0, 0.0), 0.0);
    }
}
