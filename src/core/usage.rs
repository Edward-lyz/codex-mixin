//! Per-turn usage ledger: one row per upstream model reply.
//!
//! The provider/model aggregates answer "how much"; this ledger answers "which
//! reply": cache hits per turn, reasoning length, and whether the upstream
//! answered with the model that was requested. It keeps counters and model
//! names only, never prompt or completion text.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;

/// Rows kept on disk, about a month of busy use. Older turns stay in the
/// daily aggregates. Queries read the rows on demand, so the cap costs disk only.
pub(crate) const MAX_TRACKED_TURNS: usize = 100_000;

/// Largest page one turn query may return.
pub(crate) const MAX_TURN_PAGE: usize = 5_000;
/// Local, offline and paired-device queries share the ten-year history bound.
pub(crate) const MAX_USAGE_DAYS: u64 = 3_650;
pub(crate) const DEFAULT_TURN_LIMIT: usize = 200;
pub(crate) const USAGE_LEDGER_FILENAME: &str = "usage.sqlite3";

/// The sampling reader deliberately excludes prompts, session names, URLs and
/// error bodies. Row IDs, unlike wall-clock timestamps, order committed turns.
pub(crate) struct PricedTurn {
    pub id: i64,
    pub at_ms: i64,
    pub provider: String,
    pub model: String,
    pub owner: Option<String>,
    pub usd: Option<f64>,
}

/// None captures an issuance baseline without scanning historical traffic.
pub(crate) fn priced_turns(
    path: &Path,
    after: Option<i64>,
) -> anyhow::Result<(i64, Vec<PricedTurn>)> {
    flush_usage_writer();
    if !path.try_exists()? {
        return Ok((0, Vec::new()));
    }
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
    configure_usage_connection(&db)?;
    let tx = db.transaction()?;
    let ready: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('token_usage_turns') WHERE name='grant_id')",
        [],
        |r| r.get(0),
    )?;
    if !ready {
        return Ok((0, Vec::new()));
    }
    let end: i64 = tx.query_row(
        "SELECT COALESCE(MAX(id),0) FROM token_usage_turns",
        [],
        |r| r.get(0),
    )?;
    let Some(after) = after.filter(|start| *start < end) else {
        return Ok((end, Vec::new()));
    };
    let mut statement = tx.prepare(
        "SELECT id,at_ms,provider_id,upstream_model_id,grant_id,estimated_cost_usd
         FROM token_usage_turns WHERE id>?1 AND id<=?2 AND status='completed' ORDER BY id",
    )?;
    let rows = statement
        .query_map(params![after, end], |row| {
            Ok(PricedTurn {
                id: row.get(0)?,
                at_ms: row.get(1)?,
                provider: row.get(2)?,
                model: row.get(3)?,
                owner: row.get(4)?,
                usd: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok((end, rows))
}

pub(crate) const PERSIST_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BATCH_COMMANDS: usize = 256;
const TURN_PRUNE_INTERVAL: u64 = 256;
/// The writer keeps one persistent connection and readers are short-lived, so
/// a 64 KiB page cache and file-backed temp store keep SQLite's footprint flat
/// on small gateway hosts.
const SMALL_SQLITE_CACHE: &str = "PRAGMA cache_size = -64; PRAGMA temp_store = FILE;";
/// How often the idle writer returns transient pages to the allocator.
const SHRINK_INTERVAL: Duration = Duration::from_secs(60);

/// Applies the ledger's bounded page-cache settings to a connection.
pub(crate) fn configure_usage_connection(connection: &Connection) -> anyhow::Result<()> {
    connection.execute_batch(SMALL_SQLITE_CACHE)?;
    Ok(())
}

/// Serialises writers and keeps WAL open between replies. Opening and closing
/// the last connection per write forces repeated checkpoints and filesystem work.
pub(crate) static USAGE_DB_WRITE: Mutex<Option<(PathBuf, Connection)>> = Mutex::new(None);

const TURNS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS token_usage_turns (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at_ms INTEGER NOT NULL,
    session TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    catalog_slug TEXT NOT NULL,
    upstream_model_id TEXT NOT NULL,
    returned_model TEXT,
    protocol TEXT NOT NULL,
    prefix_state TEXT NOT NULL,
    input_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_creation_tokens INTEGER,
    output_tokens INTEGER,
    reasoning_tokens INTEGER,
    reasoning_chars INTEGER NOT NULL,
    ttft_ms REAL,
    output_tps REAL,
    status TEXT NOT NULL DEFAULT 'completed',
    error TEXT
);
CREATE INDEX IF NOT EXISTS token_usage_turns_at ON token_usage_turns (at_ms);
CREATE INDEX IF NOT EXISTS token_usage_turns_session_at ON token_usage_turns (session, at_ms DESC);";

const AGGREGATE_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS token_usage (
    provider_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    request_count INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    cache_creation_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    observed_cache_read_tokens INTEGER NOT NULL,
    observed_uncached_input_tokens INTEGER NOT NULL,
    timing_sample_count INTEGER NOT NULL DEFAULT 0,
    total_ttft_micros INTEGER NOT NULL DEFAULT 0,
    total_generation_micros INTEGER NOT NULL DEFAULT 0,
    timed_output_tokens INTEGER NOT NULL DEFAULT 0,
    total_output_tps REAL NOT NULL DEFAULT 0,
    tps_sample_count INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0,
    estimated_cost_usd REAL,
    unpriced_request_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (provider_id, model_id)
);
CREATE TABLE IF NOT EXISTS token_usage_daily (
    day INTEGER NOT NULL,
    provider_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    request_count INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    cache_creation_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    observed_cache_read_tokens INTEGER NOT NULL,
    observed_uncached_input_tokens INTEGER NOT NULL,
    timing_sample_count INTEGER NOT NULL DEFAULT 0,
    total_ttft_micros INTEGER NOT NULL DEFAULT 0,
    total_generation_micros INTEGER NOT NULL DEFAULT 0,
    timed_output_tokens INTEGER NOT NULL DEFAULT 0,
    total_output_tps REAL NOT NULL DEFAULT 0,
    tps_sample_count INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0,
    estimated_cost_usd REAL,
    unpriced_request_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, provider_id, model_id)
);";

const TIMING_COLUMNS: [(&str, &str); 9] = [
    ("timing_sample_count", "INTEGER NOT NULL DEFAULT 0"),
    ("total_ttft_micros", "INTEGER NOT NULL DEFAULT 0"),
    ("total_generation_micros", "INTEGER NOT NULL DEFAULT 0"),
    ("timed_output_tokens", "INTEGER NOT NULL DEFAULT 0"),
    ("total_output_tps", "REAL NOT NULL DEFAULT 0"),
    ("tps_sample_count", "INTEGER NOT NULL DEFAULT 0"),
    ("error_count", "INTEGER NOT NULL DEFAULT 0"),
    ("estimated_cost_usd", "REAL"),
    ("unpriced_request_count", "INTEGER NOT NULL DEFAULT 0"),
];

#[derive(Clone, Debug)]
pub(crate) struct UsageAggregateWrite {
    pub(crate) day: u64,
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    pub(crate) input_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_creation_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) observed_cache_read_tokens: u64,
    pub(crate) observed_uncached_input_tokens: u64,
    pub(crate) timing_sample_count: u64,
    pub(crate) total_ttft_micros: u64,
    pub(crate) total_generation_micros: u64,
    pub(crate) timed_output_tokens: u64,
    pub(crate) output_tps: f64,
    pub(crate) tps_sample_count: u64,
    pub(crate) cost: Option<f64>,
    pub(crate) unpriced_request_count: u64,
}

/// Ledger columns added after the first release; older ledgers gain them on the
/// next write and read them as completed replies until then.
const TURN_STATUS_COLUMNS: [(&str, &str); 5] = [
    ("status", "TEXT NOT NULL DEFAULT 'completed'"),
    ("error", "TEXT"),
    ("estimated_cost_usd", "REAL"),
    ("client", "TEXT"),
    ("grant_id", "TEXT"),
];

/// Longest upstream failure summary kept per reply.
const MAX_TURN_ERROR_CHARS: usize = 200;

/// Outcome of one upstream reply.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TurnStatus {
    #[default]
    Completed,
    Failed,
}

impl TurnStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    fn from_column(value: &str) -> Self {
        if value == Self::Failed.as_str() {
            Self::Failed
        } else {
            Self::Completed
        }
    }
}

/// One upstream reply. Optional counters stay `None` when the provider did not
/// report them, so unknown values are never shown as zero.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct TurnUsage {
    /// Internal owner for restricted usage reports. Never a credential or
    /// a field in the turn API. Existing rows have no owner.
    #[serde(skip)]
    pub(crate) grant_id: Option<String>,
    pub(crate) at_ms: u64,
    /// Short hash of the client session, so turns of one conversation group
    /// together without exposing the session identifier.
    pub(crate) session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) session_display: Option<String>,
    /// Usage label inferred from the request's client/protocol headers.
    /// This label does not establish the client's identity for authorization.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) client: Option<String>,
    pub(crate) provider_id: String,
    pub(crate) catalog_slug: String,
    pub(crate) upstream_model_id: String,
    pub(crate) returned_model: Option<String>,
    pub(crate) model_matches: Option<bool>,
    pub(crate) protocol: String,
    pub(crate) prefix_state: String,
    pub(crate) input_tokens: Option<u64>,
    pub(crate) cache_read_tokens: Option<u64>,
    pub(crate) cache_creation_tokens: Option<u64>,
    pub(crate) output_tokens: Option<u64>,
    pub(crate) reasoning_tokens: Option<u64>,
    /// Characters of streamed reasoning text; Anthropic-style upstreams stream
    /// thinking without a separate token counter.
    pub(crate) reasoning_chars: u64,
    pub(crate) cache_hit_percent: Option<f64>,
    pub(crate) ttft_ms: Option<f64>,
    pub(crate) output_tps: Option<f64>,
    pub(crate) status: TurnStatus,
    /// List-price USD of this reply, None when its model has no price or it
    /// reported no counters.
    pub(crate) estimated_cost_usd: Option<f64>,
    /// Short upstream failure summary, such as `HTTP 429`, for failed replies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

impl TurnUsage {
    pub(crate) fn finalize(mut self) -> Self {
        if let Some(error) = &mut self.error
            && let Some((cut, _)) = error.char_indices().nth(MAX_TURN_ERROR_CHARS)
        {
            error.truncate(cut);
        }
        self.model_matches = self
            .returned_model
            .as_deref()
            .map(|returned| model_matches(&self.upstream_model_id, returned));
        self.cache_hit_percent = match (self.cache_read_tokens, self.input_tokens) {
            (Some(read), Some(uncached)) => {
                let prompt = read
                    .saturating_add(uncached)
                    .saturating_add(self.cache_creation_tokens.unwrap_or(0));
                (prompt > 0).then_some(read as f64 / prompt as f64 * 100.0)
            }
            _ => None,
        };
        self
    }
}

pub(crate) fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) const DAY_MS: u64 = 86_400_000;

/// Start of the earliest UTC day in a `days`-long range ending today; the
/// daily aggregates bucket by the same UTC days.
pub(crate) fn first_day_start_ms(days: u64) -> u64 {
    let today = unix_millis() / DAY_MS;
    today.saturating_sub(days.saturating_sub(1)) * DAY_MS
}

/// Largest number of model rows one [`daily_usage_summary`] returns.
pub(crate) const MAX_SUMMARY_MODELS: usize = 100;
/// Longest model label kept in a summary row; pathological ids are truncated on a char boundary.
const MAX_SUMMARY_MODEL_BYTES: usize = 200;

/// UTC aggregates survive pruning of the recent turn ledger. The page bridge
/// reads numeric metrics and display identifiers without querying any session data.
pub(crate) fn scan_daily_usage(
    state_dir: &Path,
    first_day: i64,
    last_day: i64,
    mut visit: impl FnMut(i64, String, String, DailyUsageMetrics),
) -> anyhow::Result<()> {
    let path = state_dir.join(USAGE_LEDGER_FILENAME);
    if !path.try_exists()? {
        return Ok(());
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
    configure_usage_connection(&connection)?;
    let columns = table_columns(&connection, "token_usage_daily")?;
    if columns.is_empty() {
        return Ok(());
    }
    let column = |name: &str, fallback: &str| {
        if columns.iter().any(|column| column == name) {
            name.to_owned()
        } else {
            fallback.to_owned()
        }
    };
    let provider = column("provider_id", "''");
    let model = column("model_id", "'unknown'");
    let errors = column("error_count", "0");
    let write = column("cache_creation_tokens", "0");
    let read = column("cache_read_tokens", "0");
    let cost = column("estimated_cost_usd", "0");
    let unpriced = column("unpriced_request_count", "0");
    let mut statement = connection.prepare(&format!(
        "SELECT day, {provider}, {model}, request_count, {errors}, input_tokens,
                output_tokens, {read}, {write}, COALESCE({cost}, 0), {unpriced}
         FROM token_usage_daily WHERE day BETWEEN ?1 AND ?2 ORDER BY day"
    ))?;
    let mut rows = statement.query(params![first_day, last_day])?;
    while let Some(row) = rows.next()? {
        let cost: f64 = row.get(9)?;
        anyhow::ensure!(cost.is_finite() && cost >= 0.0, "invalid daily usage cost");
        visit(
            row.get(0)?,
            truncate_model(row.get(1)?),
            truncate_model(row.get(2)?),
            DailyUsageMetrics {
                calls: row.get(3)?,
                errors: row.get(4)?,
                input: row.get(5)?,
                output: row.get(6)?,
                cache_read: row.get(7)?,
                cache_write: row.get(8)?,
                cost,
                unpriced: row.get(10)?,
                ..DailyUsageMetrics::default()
            },
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DailyUsageMetrics {
    pub(crate) calls: u64,
    pub(crate) errors: u64,
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
    pub(crate) cache_write: u64,
    pub(crate) reasoning: u64,
    pub(crate) cost: f64,
    pub(crate) unpriced: u64,
    pub(crate) cache_unknown: u64,
}

pub(crate) struct DailyUsageTurn {
    pub(crate) at_ms: i64,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) client: Option<String>,
    pub(crate) metrics: DailyUsageMetrics,
}

/// Stream the retained counters needed for attribution and re-bucketing.
/// Session identifiers and error messages stay in SQLite.
pub(crate) fn scan_daily_usage_turns(
    state_dir: &Path,
    since_ms: i64,
    until_ms: i64,
    mut visit: impl FnMut(DailyUsageTurn),
) -> anyhow::Result<()> {
    let path = state_dir.join(USAGE_LEDGER_FILENAME);
    if !path.try_exists()? {
        return Ok(());
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
    configure_usage_connection(&connection)?;
    let columns = turn_columns(&connection)?;
    if columns.is_empty() {
        return Ok(());
    }
    let column = |name: &str, fallback| {
        if columns.iter().any(|column| column == name) {
            name.to_owned()
        } else {
            String::from(fallback)
        }
    };
    let status = column("status", "'completed'");
    let cost = column("estimated_cost_usd", "NULL");
    let client = column("client", "NULL");
    let mut statement = connection.prepare(&format!(
        "SELECT at_ms, provider_id, upstream_model_id, substr({client}, 1, 32), {status},
                COALESCE(input_tokens, 0), COALESCE(output_tokens, 0), cache_read_tokens,
                COALESCE(cache_creation_tokens, 0), COALESCE(reasoning_tokens, 0), {cost}
         FROM token_usage_turns WHERE at_ms >= ?1 AND at_ms < ?2
         ORDER BY at_ms DESC, id DESC LIMIT ?3"
    ))?;
    let mut rows = statement.query(params![since_ms, until_ms, MAX_TRACKED_TURNS])?;
    while let Some(row) = rows.next()? {
        let input = row.get::<_, u64>(5)?;
        let output = row.get::<_, u64>(6)?;
        let cache_read = row.get::<_, Option<u64>>(7)?;
        let cache_write = row.get::<_, u64>(8)?;
        let metered = input > 0 || output > 0 || cache_read.unwrap_or(0) > 0 || cache_write > 0;
        let failed = TurnStatus::from_column(row.get_ref(4)?.as_str()?) == TurnStatus::Failed;
        if !metered && !failed {
            continue;
        }
        let cost = row.get::<_, Option<f64>>(10)?;
        anyhow::ensure!(
            cost.is_none_or(|cost| cost.is_finite() && cost >= 0.0),
            "invalid retained usage cost"
        );
        visit(DailyUsageTurn {
            at_ms: row.get(0)?,
            provider: truncate_model(row.get(1)?),
            model: truncate_model(row.get(2)?),
            client: row.get(3)?,
            metrics: DailyUsageMetrics {
                calls: u64::from(metered),
                errors: u64::from(failed),
                input,
                output,
                cache_read: cache_read.unwrap_or(0),
                cache_write,
                reasoning: row.get(9)?,
                unpriced: u64::from(metered && cost.is_none()),
                cost: cost.unwrap_or(0.0),
                cache_unknown: if cache_read.is_none() { input } else { 0 },
            },
        });
    }
    Ok(())
}

/// One model's metered counters over the requested UTC days.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct UsageSummaryRow {
    pub(crate) model: String,
    pub(crate) calls: u64,
    pub(crate) errors: u64,
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
    /// Priced replies' list-price USD; `None` when none of them has a price.
    pub(crate) cost: Option<f64>,
    /// Replies left out of `cost` because their model has no price.
    pub(crate) unpriced_requests: u64,
}

/// Daily aggregate totals for a `days`-long UTC range ending today.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct UsageSummary {
    pub(crate) since_ms: u64,
    pub(crate) calls: u64,
    pub(crate) errors: u64,
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
    pub(crate) cost: Option<f64>,
    pub(crate) unpriced_requests: u64,
    pub(crate) total_models: usize,
    pub(crate) truncated: bool,
    pub(crate) models: Vec<UsageSummaryRow>,
}

fn truncate_model(mut model: String) -> String {
    if model.len() <= MAX_SUMMARY_MODEL_BYTES {
        return model;
    }
    let mut end = MAX_SUMMARY_MODEL_BYTES;
    while !model.is_char_boundary(end) {
        end -= 1;
    }
    model.truncate(end);
    model
}

/// Reads the daily aggregates for a `days`-long UTC range ending today without writing.
///
/// `calls` counts replies that reported usage and `errors` counts failed upstream replies
/// separately, matching the ledger's write path. Rows are grouped by model across providers;
/// ledgers predating optional columns (or rows without a model) still work, with missing
/// models grouped under `unknown`. A missing ledger or daily table is an empty summary; an
/// unreadable or corrupt ledger, or one lacking the core columns (`day`, `request_count`,
/// `input_tokens`, `output_tokens`), is an error. Model rows are ordered by calls, then
/// input tokens, then name, and capped at [`MAX_SUMMARY_MODELS`] while totals stay complete.
pub(crate) fn daily_usage_summary(state_dir: &Path, days: u64) -> anyhow::Result<UsageSummary> {
    let since_ms = first_day_start_ms(days);
    let today = unix_millis() / DAY_MS;
    let mut summary = UsageSummary {
        since_ms,
        ..UsageSummary::default()
    };
    let path = state_dir.join(USAGE_LEDGER_FILENAME);
    if !path
        .try_exists()
        .with_context(|| format!("inspect usage ledger {}", path.display()))?
    {
        return Ok(summary);
    }
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open usage ledger {}", path.display()))?;
    connection.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
    configure_usage_connection(&connection)?;
    let has_table: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'token_usage_daily')",
            [],
            |row| row.get(0),
        )
        .with_context(|| format!("inspect usage ledger {}", path.display()))?;
    if !has_table {
        return Ok(summary);
    }
    let columns = table_columns(&connection, "token_usage_daily")?;
    let has = |name: &str| columns.iter().any(|column| column == name);
    for required in ["day", "request_count", "input_tokens", "output_tokens"] {
        anyhow::ensure!(
            has(required),
            "usage ledger table token_usage_daily is missing column {required}"
        );
    }
    let model_expr = if has("model_id") {
        "COALESCE(NULLIF(TRIM(model_id), ''), 'unknown')"
    } else {
        "'unknown'"
    };
    let sum_column = |name: &str| {
        if has(name) {
            format!("COALESCE({name}, 0)")
        } else {
            "0".to_owned()
        }
    };
    let calls_expr = sum_column("request_count");
    let errors_expr = sum_column("error_count");
    let input_expr = sum_column("input_tokens");
    let output_expr = sum_column("output_tokens");
    let cache_read_expr = sum_column("cache_read_tokens");
    let cost_expr = if has("estimated_cost_usd") {
        "estimated_cost_usd".to_owned()
    } else {
        "NULL".to_owned()
    };
    let unpriced_expr = sum_column("unpriced_request_count");
    let mut statement = connection
        .prepare(&format!(
            "SELECT {model_expr} AS model,
                    SUM({calls_expr}) AS calls,
                    SUM({errors_expr}) AS errors,
                    SUM({input_expr}) AS input,
                    SUM({output_expr}) AS output,
                    SUM({cache_read_expr}) AS cache_read,
                    SUM({cost_expr}) AS cost,
                    SUM({unpriced_expr}) AS unpriced
             FROM token_usage_daily
             WHERE day >= ?1 AND day <= ?2
             GROUP BY model
             ORDER BY calls DESC, input DESC, model ASC"
        ))
        .with_context(|| format!("query usage ledger {}", path.display()))?;
    let mut rows = statement.query(params![
        (since_ms / DAY_MS).min(i64::MAX as u64) as i64,
        today.min(i64::MAX as u64) as i64
    ])?;
    let mut models: Vec<UsageSummaryRow> = Vec::new();
    let mut total_cost: Option<f64> = None;
    let mut total_models = 0usize;
    while let Some(row) = rows.next()? {
        let model: String = row.get(0)?;
        let calls = row.get::<_, i64>(1)?.max(0) as u64;
        let errors = row.get::<_, i64>(2)?.max(0) as u64;
        let input = row.get::<_, i64>(3)?.max(0) as u64;
        let output = row.get::<_, i64>(4)?.max(0) as u64;
        let cache_read = row.get::<_, i64>(5)?.max(0) as u64;
        let cost = row.get::<_, Option<f64>>(6)?;
        if let Some(value) = cost
            && (!value.is_finite() || value < 0.0)
        {
            anyhow::bail!("usage ledger contains an invalid estimated cost");
        }
        let unpriced_requests = row.get::<_, i64>(7)?.max(0) as u64;
        total_models = total_models.saturating_add(1);
        summary.calls = summary.calls.saturating_add(calls);
        summary.errors = summary.errors.saturating_add(errors);
        summary.input = summary.input.saturating_add(input);
        summary.output = summary.output.saturating_add(output);
        summary.cache_read = summary.cache_read.saturating_add(cache_read);
        summary.unpriced_requests = summary.unpriced_requests.saturating_add(unpriced_requests);
        if let Some(value) = cost {
            total_cost = Some(total_cost.unwrap_or(0.0) + value);
        }
        if models.len() < MAX_SUMMARY_MODELS {
            models.push(UsageSummaryRow {
                model: truncate_model(model),
                calls,
                errors,
                input,
                output,
                cache_read,
                cost,
                unpriced_requests,
            });
        }
    }
    summary.cost = total_cost;
    summary.total_models = total_models;
    summary.truncated = total_models > MAX_SUMMARY_MODELS;
    summary.models = models;
    Ok(summary)
}

/// Session id for requests that carry no conversation identity. They are
/// grouped under one label so the usage page still lists them.
pub(crate) const ANONYMOUS_SESSION: &str = "anonymous-api";

/// Label the usage page shows for [`ANONYMOUS_SESSION`] rows.
pub(crate) const ANONYMOUS_SESSION_LABEL: &str = "API";

pub(crate) fn session_tag(session_id: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    session_id.hash(&mut hasher);
    format!("{:08x}", hasher.finish() as u32)
}

/// Latest ledger row for one client session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SessionTurn {
    pub(crate) provider_id: String,
    pub(crate) catalog_slug: String,
}

/// Reads the newest turn recorded for `session_id` from the ledger under
/// `state_dir`.
///
/// The store owns the database name, schema, and session-tag derivation so
/// callers never open SQLite or depend on the table layout. A missing ledger or
/// row is `Ok(None)`; an unreadable or malformed ledger is an error the caller
/// may downgrade to a skipped fallback.
pub(crate) fn latest_session_turn(
    state_dir: &Path,
    session_id: &str,
) -> anyhow::Result<Option<SessionTurn>> {
    flush_usage_writer();
    let path = state_dir.join(USAGE_LEDGER_FILENAME);
    if !path.is_file() {
        return Ok(None);
    }
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open usage ledger {}", path.display()))?;
    configure_usage_connection(&connection)?;
    let has_table: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'token_usage_turns')",
            [],
            |row| row.get(0),
        )
        .with_context(|| format!("inspect usage ledger {}", path.display()))?;
    if !has_table {
        return Ok(None);
    }
    let tag = session_tag(session_id);
    let row = connection.query_row(
        "SELECT provider_id, catalog_slug FROM token_usage_turns \
         WHERE session = ?1 ORDER BY at_ms DESC LIMIT 1",
        [&tag],
        |row| {
            Ok(SessionTurn {
                provider_id: row.get(0)?,
                catalog_slug: row.get(1)?,
            })
        },
    );
    match row {
        Ok(turn) => Ok(Some(turn)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("query usage ledger {}", path.display())),
    }
}

/// Providers answer with namespaced or dated snapshots of the requested model
/// ("openai/gpt-5", "gpt-5-2025-08-07", "claude-sonnet-4-6-20260101"), and
/// relays list models under a short alias of the vendor id ("Opus 5.5" for
/// "claude-opus-5-5"). Only those variants match: a sibling such as
/// "gpt-5.4-mini" for "gpt-5.4" does not, because it is a different model.
pub(crate) fn model_matches(requested: &str, returned: &str) -> bool {
    let normalize = |name: &str| {
        let name = name.rsplit('/').next().unwrap_or(name);
        let name = name
            .trim()
            .to_ascii_lowercase()
            .replace(['_', '.', ' '], "-");
        strip_date_suffix(&name).to_owned()
    };
    let (requested, returned) = (normalize(requested), normalize(returned));
    if returned.is_empty() {
        return false;
    }
    requested == returned
        || is_vendor_alias(&requested, &returned)
        || is_vendor_alias(&returned, &requested)
}

/// `alias` is `full` without one leading vendor word ("opus-5-5" for
/// "claude-opus-5-5"). The alias must still name a version, so a bare family
/// word such as "mini" never matches.
fn is_vendor_alias(alias: &str, full: &str) -> bool {
    let Some(vendor) = full
        .strip_suffix(alias)
        .and_then(|rest| rest.strip_suffix('-'))
    else {
        return false;
    };
    !vendor.is_empty()
        && vendor.bytes().all(|byte| byte.is_ascii_alphabetic())
        && alias.contains('-')
        && alias.bytes().any(|byte| byte.is_ascii_digit())
        && alias.bytes().any(|byte| byte.is_ascii_alphabetic())
}

/// Removes a trailing snapshot date: `-YYYYMMDD`, `-YYYY-MM-DD`, or `-MMDD`.
fn strip_date_suffix(name: &str) -> &str {
    let digits = |part: &str, len: usize| {
        part.len() == len && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    let parts: Vec<&str> = name.rsplitn(4, '-').collect();
    // rsplitn yields the tail first: ["DD", "MM", "YYYY", rest].
    if parts.len() == 4 && digits(parts[0], 2) && digits(parts[1], 2) && digits(parts[2], 4) {
        return parts[3];
    }
    match name.rsplit_once('-') {
        Some((rest, tail)) if digits(tail, 8) || digits(tail, 4) => rest,
        _ => name,
    }
}

/// Filters for a ledger query; `limit` is applied after filtering.
#[derive(Debug, Default)]
pub(crate) struct TurnQuery {
    pub(crate) since_ms: Option<u64>,
    /// Exclusive upper bound on the reply time.
    pub(crate) until_ms: Option<u64>,
    pub(crate) provider_id: Option<String>,
    pub(crate) client: Option<String>,
    pub(crate) limit: usize,
}

/// Time window for bucketed traffic series queries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UsageSeriesWindow {
    TenMinutes,
    OneHour,
    Day,
    Week,
    Month,
    NinetyDays,
}

impl UsageSeriesWindow {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "10m" => Some(Self::TenMinutes),
            "1h" => Some(Self::OneHour),
            "24h" => Some(Self::Day),
            "7d" => Some(Self::Week),
            "30d" => Some(Self::Month),
            "90d" => Some(Self::NinetyDays),
            _ => None,
        }
    }

    pub(crate) const fn bucket_ms(self) -> u64 {
        match self {
            Self::TenMinutes => 20_000,
            Self::OneHour => 120_000,
            Self::Day => 3_600_000,
            Self::Week | Self::Month | Self::NinetyDays => DAY_MS,
        }
    }

    pub(crate) const fn bucket_count(self) -> usize {
        match self {
            Self::TenMinutes | Self::OneHour | Self::Month => 30,
            Self::Day => 24,
            Self::Week => 7,
            Self::NinetyDays => 90,
        }
    }

    pub(crate) const fn days(self) -> Option<u64> {
        match self {
            Self::Week => Some(7),
            Self::Month => Some(30),
            Self::NinetyDays => Some(90),
            Self::TenMinutes | Self::OneHour | Self::Day => None,
        }
    }
}

/// One aggregated time bucket returned by `/v1/usage/series` and `usage --series`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, serde::Deserialize)]
pub(crate) struct UsageSeriesBucket {
    pub(crate) bucket_start_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provider_id: Option<String>,
    pub(crate) requests: u64,
    pub(crate) errors: u64,
    pub(crate) cached_requests: u64,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    #[serde(default)]
    pub(crate) cache_creation_tokens: u64,
    pub(crate) estimated_cost_usd: f64,
    #[serde(default)]
    pub(crate) unpriced_request_count: u64,
}

/// The serving gateway owns the publication policy for each provider/model.
pub(crate) type UsageModelFilter<'a> = dyn Fn(&str, &str) -> bool + 'a;

/// Turn rows live only in usage.sqlite3; queries read them on demand so the
/// gateway does not keep thousands of rows resident between dashboard refreshes.
#[derive(Debug, Default)]
pub(crate) struct TurnLedger {
    persist_path: Option<PathBuf>,
}

impl Drop for TurnLedger {
    fn drop(&mut self) {
        if self.persist_path.is_some() {
            flush_usage_writer();
        }
    }
}

impl TurnLedger {
    pub(crate) fn load(path: Option<PathBuf>) -> anyhow::Result<Self> {
        Ok(Self { persist_path: path })
    }

    pub(crate) fn record(&self, turn: TurnUsage) {
        let Some(path) = self.persist_path.clone() else {
            return;
        };
        enqueue_usage_command(UsageWriteCommand::Turn {
            path,
            turn: Box::new(turn),
        });
    }

    /// Newest turns first.
    pub(crate) fn query(
        &self,
        query: &TurnQuery,
        include: Option<&UsageModelFilter<'_>>,
    ) -> Vec<TurnUsage> {
        let Some(path) = self.persist_path.as_deref().filter(|path| path.exists()) else {
            return Vec::new();
        };
        match query_turns(path, query, include, None) {
            Ok(turns) => turns,
            Err(error) => {
                tracing::warn!(error = %error, "failed to read turn usage");
                Vec::new()
            }
        }
    }

    /// Estimates old rows once, at base rates, for providers still configured.
    /// Base rates match aggregate estimates whose per-request prompt tiers are
    /// unavailable. A failed reply is free; an unpriced completed reply stays
    /// unpriced and is retried next start.
    pub(crate) fn price_legacy_rows(
        &self,
        path: &Path,
        prices: &crate::provider::ModelPrices,
        configured_providers: &HashSet<String>,
        agy_providers: &HashSet<String>,
    ) -> anyhow::Result<()> {
        flush_usage_writer();
        let mut write = USAGE_DB_WRITE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if write.as_ref().is_none_or(|(current, _)| current != path) {
            let connection = Connection::open(path)?;
            configure_usage_connection(&connection)?;
            *write = Some((path.to_path_buf(), connection));
        }
        let Some((_, connection)) = write.as_mut() else {
            anyhow::bail!("usage database connection is unavailable");
        };
        connection.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
        connection.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        ensure_turn_table(connection)?;
        let mut statement = connection.prepare(
            "SELECT id, at_ms, provider_id, upstream_model_id, input_tokens,
                    cache_read_tokens, cache_creation_tokens, output_tokens, status
             FROM token_usage_turns
             WHERE estimated_cost_usd IS NULL",
        )?;
        let mut estimates = Vec::new();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let at_ms: u64 = row.get::<_, i64>(1)?.max(0) as u64;
            let provider_id: String = row.get(2)?;
            if !configured_providers.contains(&provider_id) {
                continue;
            }
            let status: String = row.get(8)?;
            let cost = if status == TurnStatus::Failed.as_str() {
                Some(0.0)
            } else {
                let model_id: String = row.get(3)?;
                let at = UNIX_EPOCH
                    .checked_add(Duration::from_millis(at_ms))
                    .unwrap_or_else(SystemTime::now);
                let input_tokens = row.get::<_, Option<u64>>(4)?.unwrap_or(0);
                let cache_read_tokens = row.get::<_, Option<u64>>(5)?.unwrap_or(0);
                let cache_creation_tokens = row.get::<_, Option<u64>>(6)?.unwrap_or(0);
                let output_tokens = row.get::<_, Option<u64>>(7)?.unwrap_or(0);
                prices
                    .lookup(&model_id)
                    .or_else(|| {
                        agy_providers
                            .contains(&provider_id)
                            .then(|| {
                                crate::provider::ModelPrices::published_agy_price(&model_id, at)
                            })
                            .flatten()
                    })
                    .map(|price| {
                        price.base_cost_usd(
                            input_tokens,
                            cache_read_tokens,
                            cache_creation_tokens,
                            output_tokens,
                        )
                    })
            };
            if let Some(cost) = cost {
                estimates.push((id, cost));
            }
        }
        drop(rows);
        drop(statement);
        let transaction = connection.unchecked_transaction()?;
        for (id, cost) in estimates {
            transaction.execute(
                "UPDATE token_usage_turns SET estimated_cost_usd = ?1
                 WHERE id = ?2 AND estimated_cost_usd IS NULL",
                params![cost, id],
            )?;
        }
        transaction.commit().map_err(Into::into)
    }

    /// Bucketed counts from the turn ledger for short windows (`10m`, `1h`, `24h`).
    pub(crate) fn series(
        &self,
        window: UsageSeriesWindow,
        provider_id: Option<&str>,
        by_provider: bool,
        include: Option<&UsageModelFilter<'_>>,
        grant_id: Option<&str>,
    ) -> Vec<UsageSeriesBucket> {
        let now_ms = unix_millis();
        let bucket_ms = window.bucket_ms();
        let count = window.bucket_count();
        let current_bucket = (now_ms / bucket_ms) * bucket_ms;
        let start_ms =
            current_bucket.saturating_sub(bucket_ms.saturating_mul(count.saturating_sub(1) as u64));
        let end_ms = current_bucket.saturating_add(bucket_ms);
        let mut buckets: Vec<UsageSeriesBucket> = if by_provider {
            Vec::new()
        } else {
            (0..count)
                .map(|index| UsageSeriesBucket {
                    bucket_start_ms: start_ms
                        .saturating_add(bucket_ms.saturating_mul(index as u64)),
                    ..UsageSeriesBucket::default()
                })
                .collect()
        };
        let Some(path) = self.persist_path.as_deref().filter(|path| path.exists()) else {
            return buckets;
        };
        match query_series(
            path,
            start_ms..end_ms,
            bucket_ms,
            provider_id,
            by_provider,
            include,
            grant_id,
        ) {
            Ok(rows) => {
                if by_provider {
                    return rows;
                }
                for row in rows {
                    if row.bucket_start_ms >= start_ms {
                        let index = ((row.bucket_start_ms - start_ms) / bucket_ms) as usize;
                        if let Some(slot) = buckets.get_mut(index) {
                            *slot = row;
                        }
                    }
                }
                buckets
            }
            Err(error) => {
                tracing::warn!(error = %error, "failed to read usage series");
                buckets
            }
        }
    }
}

fn query_series(
    path: &Path,
    range: std::ops::Range<u64>,
    bucket_ms: u64,
    provider_id: Option<&str>,
    by_provider: bool,
    include: Option<&UsageModelFilter<'_>>,
    grant_id: Option<&str>,
) -> anyhow::Result<Vec<UsageSeriesBucket>> {
    flush_usage_writer();
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
    configure_usage_connection(&connection)?;
    let table_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'token_usage_turns')",
        [],
        |row| row.get(0),
    )?;
    if !table_exists {
        return Ok(Vec::new());
    }
    let columns = turn_columns(&connection)?;
    let has = |name: &str| columns.iter().any(|column| column == name);
    let status_expr = if has("status") {
        "status"
    } else {
        "'completed'"
    };
    let cost_expr = if has("estimated_cost_usd") {
        "estimated_cost_usd"
    } else {
        "NULL"
    };
    let creation_expr = if has("cache_creation_tokens") {
        "cache_creation_tokens"
    } else {
        "0"
    };
    let grant_expr = if has("grant_id") { "grant_id" } else { "NULL" };
    // Check publication before summing different models from the same provider.
    // A private or retired model must not contribute to the public chart.
    let mut statement = connection.prepare(&format!(
        "SELECT ((at_ms / ?1) * ?1) AS bucket_start_ms,
                provider_id,
                SUM(CASE WHEN {status_expr} = 'failed' THEN 0 ELSE 1 END) AS requests,
                SUM(CASE WHEN {status_expr} = 'failed' THEN 1 ELSE 0 END) AS errors,
                SUM(CASE WHEN COALESCE(cache_read_tokens, 0) > 0 THEN 1 ELSE 0 END) AS cached_requests,
                SUM(COALESCE(input_tokens, 0)) AS input_tokens,
                SUM(COALESCE(output_tokens, 0)) AS output_tokens,
                SUM(COALESCE(cache_read_tokens, 0)) AS cache_read_tokens,
                SUM(COALESCE({cost_expr}, 0.0)) AS estimated_cost_usd,
                upstream_model_id,
                SUM(COALESCE({creation_expr}, 0)) AS cache_creation_tokens,
                SUM(CASE WHEN {status_expr} != 'failed' AND {cost_expr} IS NULL THEN 1 ELSE 0 END) AS unpriced
         FROM token_usage_turns
         WHERE at_ms >= ?2 AND at_ms < ?3 AND (?4 IS NULL OR provider_id = ?4 OR instr(provider_id, ?4 || '/') = 1)
               AND (?5 IS NULL OR {grant_expr} = ?5)
         GROUP BY bucket_start_ms, provider_id, upstream_model_id
         ORDER BY bucket_start_ms ASC, provider_id ASC"
    ))?;
    let mut rows = statement.query(params![
        bucket_ms.min(i64::MAX as u64) as i64,
        range.start.min(i64::MAX as u64) as i64,
        range.end.min(i64::MAX as u64) as i64,
        provider_id,
        grant_id,
    ])?;
    let mut merged = std::collections::BTreeMap::<(u64, Option<String>), UsageSeriesBucket>::new();
    while let Some(row) = rows.next()? {
        let bucket_start_ms: u64 = row.get::<_, i64>(0)?.max(0) as u64;
        let row_provider: String = row.get(1)?;
        let model = row.get_ref(9)?.as_str()?;
        if include.is_some_and(|accept| !accept(&row_provider, model)) {
            continue;
        }
        let key_provider = by_provider.then_some(row_provider);
        let entry = merged
            .entry((bucket_start_ms, key_provider.clone()))
            .or_insert_with(|| UsageSeriesBucket {
                bucket_start_ms,
                provider_id: key_provider,
                ..UsageSeriesBucket::default()
            });
        entry.requests = entry
            .requests
            .saturating_add(row.get::<_, i64>(2)?.max(0) as u64);
        entry.errors = entry
            .errors
            .saturating_add(row.get::<_, i64>(3)?.max(0) as u64);
        entry.cached_requests = entry
            .cached_requests
            .saturating_add(row.get::<_, i64>(4)?.max(0) as u64);
        entry.input_tokens = entry
            .input_tokens
            .saturating_add(row.get::<_, i64>(5)?.max(0) as u64);
        entry.output_tokens = entry
            .output_tokens
            .saturating_add(row.get::<_, i64>(6)?.max(0) as u64);
        entry.cache_read_tokens = entry
            .cache_read_tokens
            .saturating_add(row.get::<_, i64>(7)?.max(0) as u64);
        entry.estimated_cost_usd += row.get::<_, f64>(8)?;
        entry.cache_creation_tokens = entry.cache_creation_tokens.saturating_add(row.get(10)?);
        entry.unpriced_request_count = entry.unpriced_request_count.saturating_add(row.get(11)?);
    }
    Ok(merged.into_values().collect())
}

/// Reads the same ledger the gateway writes, without bootstrapping providers
/// or requiring a running gateway. The offline CLI is the only caller.
/// Candidate queues index the returned rows in descending (at_ms, id) order.
/// Pairing relies on this order for binary search and equal-distance ties.
pub(crate) fn read_ledger_turns(
    state_dir: &Path,
    query: &TurnQuery,
    candidates: Option<&mut HashMap<[u64; 3], VecDeque<usize>>>,
) -> anyhow::Result<Vec<TurnUsage>> {
    let path = state_dir.join(USAGE_LEDGER_FILENAME);
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    query_turns(&path, query, None, candidates).context("read local gateway usage ledger")
}

// Index the part of the prompt that was not read from cache. One meter
// may include writes in input. Pairing still checks the split and identity.
// Missing input or output must never mask a metered reply.
pub(crate) fn signature(
    input: Option<u64>,
    read: Option<u64>,
    creation: Option<u64>,
    output: Option<u64>,
) -> Option<[u64; 3]> {
    Some([
        input?.checked_add(creation.unwrap_or(0))?,
        read.unwrap_or(0),
        output?,
    ])
}

fn query_turns(
    path: &Path,
    query: &TurnQuery,
    include: Option<&UsageModelFilter<'_>>,
    mut candidates: Option<&mut HashMap<[u64; 3], VecDeque<usize>>>,
) -> anyhow::Result<Vec<TurnUsage>> {
    flush_usage_writer();
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
    configure_usage_connection(&connection)?;
    let table_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'token_usage_turns')",
        [],
        |row| row.get(0),
    )?;
    if !table_exists {
        return Ok(Vec::new());
    }
    // The reader is read-only, so a ledger last written by an older build
    // reports every row as completed instead of failing the query.
    let columns = turn_columns(&connection)?;
    let has = |name: &str| columns.iter().any(|column| column == name);
    let status_columns = if has("status") {
        "status, error"
    } else {
        "'completed', NULL"
    };
    let cost_column = if has("estimated_cost_usd") {
        "estimated_cost_usd"
    } else {
        "NULL"
    };
    let client_column = if has("client") { "client" } else { "NULL" };
    // Inserts run on the blocking pool and may land out of order, so order by
    // the reply timestamp rather than the row id. Keep both time bounds
    // indexable even when only one end of the range is specified.
    let upper = if query.until_ms.is_some() { "<" } else { "<=" };
    let mut statement = connection.prepare(&format!(
        "SELECT at_ms, session, provider_id, catalog_slug, upstream_model_id, returned_model,
                protocol, prefix_state, input_tokens, cache_read_tokens, cache_creation_tokens,
                output_tokens, reasoning_tokens, reasoning_chars, ttft_ms, output_tps,
                {status_columns}, {cost_column}, {client_column}
         FROM token_usage_turns
         WHERE at_ms >= ?1 AND (?2 IS NULL OR provider_id = ?2 OR instr(provider_id, ?2 || '/') = 1)
               AND at_ms {upper} ?3
               AND (?4 IS NULL OR {client_column} = ?4 COLLATE NOCASE)
         ORDER BY at_ms DESC, id DESC"
    ))?;
    let since = query
        .since_ms
        .map_or(i64::MIN, |since| since.min(i64::MAX as u64) as i64);
    let until = query
        .until_ms
        .map_or(i64::MAX, |until| until.min(i64::MAX as u64) as i64);
    let mut rows = statement.query(params![since, query.provider_id, until, query.client])?;
    let mut turns = Vec::new();
    let mut scanned = 0;
    while scanned < query.limit {
        let Some(row) = rows.next()? else {
            break;
        };
        if let Some(accept) = include
            && !accept(row.get_ref(2)?.as_str()?, row.get_ref(4)?.as_str()?)
        {
            continue;
        }
        scanned += 1;
        // Dedup scans the same newest N rows as before, not N matches.
        // Reject impossible matches before allocating any strings.
        if let Some(candidates) = candidates.as_deref_mut() {
            let Some(key) = signature(row.get(8)?, row.get(9)?, row.get(10)?, row.get(11)?) else {
                continue;
            };
            let Some(indices) = candidates.get_mut(&key) else {
                continue;
            };
            if TurnStatus::from_column(row.get_ref(16)?.as_str()?) != TurnStatus::Completed {
                continue;
            }
            indices.push_back(turns.len());
        }
        turns.push(
            TurnUsage {
                grant_id: None,
                at_ms: row.get(0)?,
                session: row.get(1)?,
                session_display: None,
                client: row.get(19)?,
                provider_id: row.get(2)?,
                catalog_slug: row.get(3)?,
                upstream_model_id: row.get(4)?,
                returned_model: row.get(5)?,
                model_matches: None,
                protocol: row.get(6)?,
                prefix_state: row.get(7)?,
                input_tokens: row.get(8)?,
                cache_read_tokens: row.get(9)?,
                cache_creation_tokens: row.get(10)?,
                output_tokens: row.get(11)?,
                reasoning_tokens: row.get(12)?,
                reasoning_chars: row.get(13)?,
                cache_hit_percent: None,
                ttft_ms: row.get(14)?,
                output_tps: row.get(15)?,
                status: TurnStatus::from_column(&row.get::<_, String>(16)?),
                estimated_cost_usd: row.get(18)?,
                error: row.get(17)?,
            }
            .finalize(),
        );
    }
    Ok(turns)
}

enum UsageWriteCommand {
    Turn {
        path: PathBuf,
        turn: Box<TurnUsage>,
    },
    Aggregate {
        path: PathBuf,
        delta: Box<UsageAggregateWrite>,
    },
    Failure {
        path: PathBuf,
        day: u64,
        provider_id: String,
        model_id: String,
    },
    Flush(mpsc::SyncSender<()>),
}

static USAGE_WRITER: OnceLock<Option<mpsc::Sender<UsageWriteCommand>>> = OnceLock::new();

fn usage_writer_sender() -> Option<&'static mpsc::Sender<UsageWriteCommand>> {
    USAGE_WRITER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            match std::thread::Builder::new()
                .name("usage-db-writer".to_owned())
                .spawn(move || run_usage_writer_loop(rx))
            {
                Ok(_) => Some(tx),
                Err(error) => {
                    tracing::warn!(%error, "failed to spawn usage batch writer thread");
                    None
                }
            }
        })
        .as_ref()
}

fn enqueue_usage_command(command: UsageWriteCommand) {
    if let Some(sender) = usage_writer_sender()
        && sender.send(command).is_ok()
    {
        return;
    }
    tracing::warn!("usage batch writer unavailable; dropping background write");
}

pub(crate) fn enqueue_usage_aggregate(path: PathBuf, delta: UsageAggregateWrite) {
    enqueue_usage_command(UsageWriteCommand::Aggregate {
        path,
        delta: Box::new(delta),
    });
}

pub(crate) fn enqueue_usage_failure(
    path: PathBuf,
    day: u64,
    provider_id: String,
    model_id: String,
) {
    enqueue_usage_command(UsageWriteCommand::Failure {
        path,
        day,
        provider_id,
        model_id,
    });
}

pub(crate) fn flush_usage_writer() {
    let Some(Some(sender)) = USAGE_WRITER.get() else {
        return;
    };
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    if sender.send(UsageWriteCommand::Flush(reply_tx)).is_ok() {
        let _ = reply_rx.recv();
    }
}

#[derive(Default)]
struct UsageWriterState {
    initialized_path: Option<PathBuf>,
    turns_since_prune: u64,
    last_shrink: Option<Instant>,
}

fn run_usage_writer_loop(rx: mpsc::Receiver<UsageWriteCommand>) {
    let mut state = UsageWriterState::default();
    let mut batch = Vec::with_capacity(MAX_BATCH_COMMANDS);
    while let Ok(first) = rx.recv() {
        batch.clear();
        batch.push(first);
        while batch.len() < MAX_BATCH_COMMANDS {
            match rx.try_recv() {
                Ok(command) => batch.push(command),
                Err(_) => break,
            }
        }
        process_usage_batch(&mut state, &mut batch);
        // The batch just committed; shrinking now returns the pages it touched
        // while the channel is otherwise idle. Rate-limit so bursts do not pay
        // for a full page-cache rebuild on every batch.
        let now = Instant::now();
        if state
            .last_shrink
            .is_none_or(|last| now.duration_since(last) >= SHRINK_INTERVAL)
        {
            state.last_shrink = Some(now);
            shrink_usage_writer_memory();
        }
    }
}

fn shrink_usage_writer_memory() {
    let write = USAGE_DB_WRITE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some((_, connection)) = write.as_ref()
        && let Err(error) = connection.execute_batch("PRAGMA shrink_memory;")
    {
        tracing::debug!(%error, "failed to release usage database pages");
    }
}

fn flush_pending_ops(
    state: &mut UsageWriterState,
    pending_path: &mut Option<PathBuf>,
    pending_ops: &mut Vec<UsageWriteCommand>,
) {
    if let Some(path) = pending_path.take() {
        if let Err(error) = commit_usage_ops(state, &path, pending_ops) {
            tracing::warn!(%error, "failed to persist usage batch");
        }
        pending_ops.clear();
    }
}

fn process_usage_batch(state: &mut UsageWriterState, batch: &mut Vec<UsageWriteCommand>) {
    let mut pending_path: Option<PathBuf> = None;
    let mut pending_ops: Vec<UsageWriteCommand> = Vec::new();
    for command in batch.drain(..) {
        match command {
            UsageWriteCommand::Flush(reply) => {
                flush_pending_ops(state, &mut pending_path, &mut pending_ops);
                let _ = reply.send(());
            }
            op => {
                let op_path = command_path(&op);
                if pending_path.as_deref() != Some(op_path) {
                    flush_pending_ops(state, &mut pending_path, &mut pending_ops);
                    pending_path = Some(op_path.to_path_buf());
                }
                pending_ops.push(op);
            }
        }
    }
    flush_pending_ops(state, &mut pending_path, &mut pending_ops);
}

fn command_path(command: &UsageWriteCommand) -> &Path {
    match command {
        UsageWriteCommand::Turn { path, .. }
        | UsageWriteCommand::Aggregate { path, .. }
        | UsageWriteCommand::Failure { path, .. } => path.as_path(),
        UsageWriteCommand::Flush(_) => Path::new(""),
    }
}

fn commit_usage_ops(
    state: &mut UsageWriterState,
    path: &Path,
    ops: &[UsageWriteCommand],
) -> anyhow::Result<()> {
    if ops.is_empty() {
        return Ok(());
    }
    let mut write = USAGE_DB_WRITE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let reopened = write.as_ref().is_none_or(|(current, _)| current != path);
    if reopened {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(path)?;
        configure_usage_connection(&connection)?;
        *write = Some((path.to_path_buf(), connection));
        state.initialized_path = None;
    }
    let Some((_, connection)) = write.as_mut() else {
        anyhow::bail!("usage database connection is unavailable");
    };
    if state.initialized_path.as_deref() != Some(path) {
        connection.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
        ensure_usage_tables(connection)?;
        ensure_turn_table(connection)?;
        state.initialized_path = Some(path.to_path_buf());
        state.turns_since_prune = 0;
    }
    let transaction = connection.transaction()?;
    let mut inserted_turns = 0_u64;
    let mut last_turn_id: Option<i64> = None;
    for op in ops {
        match op {
            UsageWriteCommand::Turn { turn, .. } => {
                insert_turn_row(&transaction, turn)?;
                last_turn_id = Some(transaction.last_insert_rowid());
                inserted_turns += 1;
            }
            UsageWriteCommand::Aggregate { delta, .. } => {
                upsert_usage_aggregate(&transaction, delta)?;
            }
            UsageWriteCommand::Failure {
                day,
                provider_id,
                model_id,
                ..
            } => {
                upsert_usage_failure(&transaction, *day, provider_id, model_id)?;
            }
            UsageWriteCommand::Flush(_) => {}
        }
    }
    state.turns_since_prune = state.turns_since_prune.saturating_add(inserted_turns);
    if let Some(turn_id) = last_turn_id
        && state.turns_since_prune >= TURN_PRUNE_INTERVAL
    {
        let mut prune =
            transaction.prepare_cached("DELETE FROM token_usage_turns WHERE id <= ?1 - ?2")?;
        prune.execute(params![turn_id, MAX_TRACKED_TURNS as i64])?;
        state.turns_since_prune = 0;
    }
    transaction.commit().map_err(Into::into)
}

fn insert_turn_row(connection: &Connection, turn: &TurnUsage) -> rusqlite::Result<()> {
    let mut stmt = connection.prepare_cached(
        "INSERT INTO token_usage_turns (
            at_ms, session, provider_id, catalog_slug, upstream_model_id, returned_model,
            protocol, prefix_state, input_tokens, cache_read_tokens, cache_creation_tokens,
            output_tokens, reasoning_tokens, reasoning_chars, ttft_ms, output_tps, status, error,
            estimated_cost_usd, client, grant_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                   ?19, ?20, ?21)",
    )?;
    stmt.execute(params![
        turn.at_ms,
        turn.session,
        turn.provider_id,
        turn.catalog_slug,
        turn.upstream_model_id,
        turn.returned_model,
        turn.protocol,
        turn.prefix_state,
        turn.input_tokens,
        turn.cache_read_tokens,
        turn.cache_creation_tokens,
        turn.output_tokens,
        turn.reasoning_tokens,
        turn.reasoning_chars,
        turn.ttft_ms,
        turn.output_tps,
        turn.status.as_str(),
        turn.error,
        turn.estimated_cost_usd,
        turn.client,
        turn.grant_id,
    ])?;
    Ok(())
}

fn upsert_usage_aggregate(
    connection: &Connection,
    delta: &UsageAggregateWrite,
) -> rusqlite::Result<()> {
    let mut total_stmt = connection.prepare_cached(
        "INSERT INTO token_usage (
            provider_id, model_id, request_count, input_tokens, cache_read_tokens,
            cache_creation_tokens, output_tokens, observed_cache_read_tokens,
            observed_uncached_input_tokens, timing_sample_count, total_ttft_micros,
            total_generation_micros, timed_output_tokens, total_output_tps, tps_sample_count,
            estimated_cost_usd, unpriced_request_count
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
         ON CONFLICT(provider_id, model_id) DO UPDATE SET
            request_count = token_usage.request_count + excluded.request_count,
            input_tokens = token_usage.input_tokens + excluded.input_tokens,
            cache_read_tokens = token_usage.cache_read_tokens + excluded.cache_read_tokens,
            cache_creation_tokens = token_usage.cache_creation_tokens + excluded.cache_creation_tokens,
            output_tokens = token_usage.output_tokens + excluded.output_tokens,
            observed_cache_read_tokens = token_usage.observed_cache_read_tokens + excluded.observed_cache_read_tokens,
            observed_uncached_input_tokens = token_usage.observed_uncached_input_tokens + excluded.observed_uncached_input_tokens,
            timing_sample_count = token_usage.timing_sample_count + excluded.timing_sample_count,
            total_ttft_micros = token_usage.total_ttft_micros + excluded.total_ttft_micros,
            total_generation_micros = token_usage.total_generation_micros + excluded.total_generation_micros,
            timed_output_tokens = token_usage.timed_output_tokens + excluded.timed_output_tokens,
            total_output_tps = token_usage.total_output_tps + excluded.total_output_tps,
            tps_sample_count = token_usage.tps_sample_count + excluded.tps_sample_count,
            estimated_cost_usd = CASE WHEN excluded.estimated_cost_usd IS NULL
                THEN token_usage.estimated_cost_usd
                ELSE COALESCE(token_usage.estimated_cost_usd, 0) + excluded.estimated_cost_usd END,
            unpriced_request_count = token_usage.unpriced_request_count + excluded.unpriced_request_count",
    )?;
    total_stmt.execute(params![
        delta.provider_id,
        delta.model_id,
        1_u64,
        delta.input_tokens,
        delta.cache_read_tokens,
        delta.cache_creation_tokens,
        delta.output_tokens,
        delta.observed_cache_read_tokens,
        delta.observed_uncached_input_tokens,
        delta.timing_sample_count,
        delta.total_ttft_micros,
        delta.total_generation_micros,
        delta.timed_output_tokens,
        delta.output_tps,
        delta.tps_sample_count,
        delta.cost,
        delta.unpriced_request_count,
    ])?;
    let mut daily_stmt = connection.prepare_cached(
        "INSERT INTO token_usage_daily (
            day, provider_id, model_id, request_count, input_tokens, cache_read_tokens,
            cache_creation_tokens, output_tokens, observed_cache_read_tokens,
            observed_uncached_input_tokens, timing_sample_count, total_ttft_micros,
            total_generation_micros, timed_output_tokens, total_output_tps, tps_sample_count,
            estimated_cost_usd, unpriced_request_count
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT(day, provider_id, model_id) DO UPDATE SET
            request_count = token_usage_daily.request_count + excluded.request_count,
            input_tokens = token_usage_daily.input_tokens + excluded.input_tokens,
            cache_read_tokens = token_usage_daily.cache_read_tokens + excluded.cache_read_tokens,
            cache_creation_tokens = token_usage_daily.cache_creation_tokens + excluded.cache_creation_tokens,
            output_tokens = token_usage_daily.output_tokens + excluded.output_tokens,
            observed_cache_read_tokens = token_usage_daily.observed_cache_read_tokens + excluded.observed_cache_read_tokens,
            observed_uncached_input_tokens = token_usage_daily.observed_uncached_input_tokens + excluded.observed_uncached_input_tokens,
            timing_sample_count = token_usage_daily.timing_sample_count + excluded.timing_sample_count,
            total_ttft_micros = token_usage_daily.total_ttft_micros + excluded.total_ttft_micros,
            total_generation_micros = token_usage_daily.total_generation_micros + excluded.total_generation_micros,
            timed_output_tokens = token_usage_daily.timed_output_tokens + excluded.timed_output_tokens,
            total_output_tps = token_usage_daily.total_output_tps + excluded.total_output_tps,
            tps_sample_count = token_usage_daily.tps_sample_count + excluded.tps_sample_count,
            estimated_cost_usd = CASE WHEN excluded.estimated_cost_usd IS NULL
                THEN token_usage_daily.estimated_cost_usd
                ELSE COALESCE(token_usage_daily.estimated_cost_usd, 0) + excluded.estimated_cost_usd END,
            unpriced_request_count = token_usage_daily.unpriced_request_count + excluded.unpriced_request_count",
    )?;
    daily_stmt.execute(params![
        delta.day,
        delta.provider_id,
        delta.model_id,
        1_u64,
        delta.input_tokens,
        delta.cache_read_tokens,
        delta.cache_creation_tokens,
        delta.output_tokens,
        delta.observed_cache_read_tokens,
        delta.observed_uncached_input_tokens,
        delta.timing_sample_count,
        delta.total_ttft_micros,
        delta.total_generation_micros,
        delta.timed_output_tokens,
        delta.output_tps,
        delta.tps_sample_count,
        delta.cost,
        delta.unpriced_request_count,
    ])?;
    Ok(())
}

fn upsert_usage_failure(
    connection: &Connection,
    day: u64,
    provider_id: &str,
    model_id: &str,
) -> rusqlite::Result<()> {
    let mut total_stmt = connection.prepare_cached(
        "INSERT INTO token_usage (
            provider_id, model_id, request_count, input_tokens, cache_read_tokens,
            cache_creation_tokens, output_tokens, observed_cache_read_tokens,
            observed_uncached_input_tokens, error_count
         ) VALUES (?1, ?2, 0, 0, 0, 0, 0, 0, 0, 1)
         ON CONFLICT(provider_id, model_id) DO UPDATE SET
            error_count = token_usage.error_count + 1",
    )?;
    total_stmt.execute(params![provider_id, model_id])?;
    let mut daily_stmt = connection.prepare_cached(
        "INSERT INTO token_usage_daily (
            day, provider_id, model_id, request_count, input_tokens, cache_read_tokens,
            cache_creation_tokens, output_tokens, observed_cache_read_tokens,
            observed_uncached_input_tokens, error_count
         ) VALUES (?1, ?2, ?3, 0, 0, 0, 0, 0, 0, 0, 1)
         ON CONFLICT(day, provider_id, model_id) DO UPDATE SET
            error_count = token_usage_daily.error_count + 1",
    )?;
    daily_stmt.execute(params![day, provider_id, model_id])?;
    Ok(())
}

pub(crate) fn ensure_usage_tables(connection: &Connection) -> anyhow::Result<()> {
    configure_usage_connection(connection)?;
    connection.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    connection.execute_batch(AGGREGATE_SCHEMA)?;
    ensure_timing_columns(connection, "token_usage")?;
    ensure_timing_columns(connection, "token_usage_daily")?;
    Ok(())
}

fn ensure_timing_columns(connection: &Connection, table: &str) -> anyhow::Result<()> {
    let columns = table_columns(connection, table)?;
    for (column, definition) in TIMING_COLUMNS {
        if !columns.iter().any(|existing| existing == column)
            && let Err(error) = connection.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
                [],
            )
            && !table_columns(connection, table)?
                .iter()
                .any(|existing| existing == column)
        {
            return Err(error.into());
        }
    }
    Ok(())
}

fn table_columns(connection: &Connection, table: &str) -> anyhow::Result<Vec<String>> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(columns)
}

fn ensure_turn_table(connection: &Connection) -> anyhow::Result<()> {
    connection.execute_batch(TURNS_SCHEMA)?;
    let columns = turn_columns(connection)?;
    for (column, definition) in TURN_STATUS_COLUMNS {
        // Another process may add the column between the check and ALTER.
        if !columns.iter().any(|existing| existing == column)
            && let Err(error) = connection.execute(
                &format!("ALTER TABLE token_usage_turns ADD COLUMN {column} {definition}"),
                [],
            )
            && !turn_columns(connection)?
                .iter()
                .any(|existing| existing == column)
        {
            return Err(error.into());
        }
    }
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS token_usage_turns_grant_at
        ON token_usage_turns (grant_id, at_ms) WHERE grant_id IS NOT NULL;",
    )?;
    Ok(())
}

fn turn_columns(connection: &Connection) -> anyhow::Result<Vec<String>> {
    let mut statement = connection.prepare("PRAGMA table_info(token_usage_turns)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(columns)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_db_path(label: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "codex-mixin-usage-series-{label}-{}-{id}.sqlite",
            std::process::id()
        ))
    }

    fn sample_turn(
        at_ms: i64,
        provider_id: &str,
        cache_read_tokens: u64,
        status: TurnStatus,
        cost: Option<f64>,
    ) -> TurnUsage {
        TurnUsage {
            grant_id: None,
            at_ms: at_ms as u64,
            session: "sess-1".to_string(),
            session_display: None,
            provider_id: provider_id.to_string(),
            catalog_slug: "gpt-5".to_string(),
            upstream_model_id: "gpt-5".to_string(),
            returned_model: None,
            model_matches: Some(true),
            protocol: "openai_responses".to_string(),
            prefix_state: "hit".to_string(),
            input_tokens: Some(100),
            cache_read_tokens: Some(cache_read_tokens),
            cache_creation_tokens: Some(0),
            output_tokens: Some(50),
            reasoning_tokens: Some(0),
            reasoning_chars: 0,
            cache_hit_percent: None,
            ttft_ms: Some(120.0),
            output_tps: Some(40.0),
            status,
            error: (status == TurnStatus::Failed).then(|| "boom".to_string()),
            estimated_cost_usd: cost,
            client: Some("codex".to_string()),
        }
    }

    #[tokio::test]
    async fn series_zero_fills_buckets_and_aggregates_requests_cached_errors() {
        let path = temp_db_path("agg");
        let ledger = TurnLedger::load(Some(path.clone())).expect("load temp ledger");
        let now_ms = chrono::Utc::now().timestamp_millis();
        let bucket_ms = UsageSeriesWindow::TenMinutes.bucket_ms() as i64;
        let current_slot = now_ms - now_ms.rem_euclid(bucket_ms);
        let prev_slot = current_slot - bucket_ms;

        ledger.record(sample_turn(
            current_slot + 100,
            "openai",
            64,
            TurnStatus::Completed,
            Some(0.25),
        ));
        ledger.record(sample_turn(
            current_slot + 200,
            "anthropic",
            0,
            TurnStatus::Failed,
            Some(0.10),
        ));
        ledger.record(sample_turn(
            prev_slot + 50,
            "openai",
            32,
            TurnStatus::Completed,
            Some(0.50),
        ));
        let mut buckets = Vec::new();
        for _ in 0..50 {
            buckets = ledger.series(UsageSeriesWindow::TenMinutes, None, false, None, None);
            let total: u64 = buckets
                .iter()
                .map(|bucket| bucket.requests + bucket.errors)
                .sum();
            if total == 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        assert_eq!(buckets.len(), UsageSeriesWindow::TenMinutes.bucket_count());
        let total_requests: u64 = buckets.iter().map(|bucket| bucket.requests).sum();
        let total_cached: u64 = buckets.iter().map(|bucket| bucket.cached_requests).sum();
        let total_errors: u64 = buckets.iter().map(|bucket| bucket.errors).sum();
        let total_cost: f64 = buckets.iter().map(|bucket| bucket.estimated_cost_usd).sum();
        assert_eq!(total_requests, 2);
        assert_eq!(total_cached, 2);
        assert_eq!(total_errors, 1);
        assert!((total_cost - 0.85).abs() < 1e-6);

        let by_provider = ledger.series(UsageSeriesWindow::TenMinutes, None, true, None, None);
        let openai_requests: u64 = by_provider
            .iter()
            .filter(|bucket| bucket.provider_id.as_deref() == Some("openai"))
            .map(|bucket| bucket.requests)
            .sum();
        let anthropic_errors: u64 = by_provider
            .iter()
            .filter(|bucket| bucket.provider_id.as_deref() == Some("anthropic"))
            .map(|bucket| bucket.errors)
            .sum();
        assert_eq!(openai_requests, 2);
        assert_eq!(anthropic_errors, 1);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn series_window_parses_ninety_days() {
        let window = UsageSeriesWindow::parse("90d").expect("parse 90d");
        assert_eq!(window, UsageSeriesWindow::NinetyDays);
        assert_eq!(window.days(), Some(90));
        assert_eq!(window.bucket_count(), 90);
        assert_eq!(window.bucket_ms(), DAY_MS);
    }
}
