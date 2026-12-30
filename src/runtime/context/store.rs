use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

use super::body::{self, BodyTags};
use super::fingerprint::{FingerprintValue, fingerprint};
use super::guidance::NudgeState;
use super::types::{
    CacheStats, DirectRef, SegmentKind, SessionSummary, Tier, TierCounts, estimate_item_tokens,
    estimate_raw_json_tokens,
};

const REASONING_FINGERPRINT_VERSION: i64 = 1;
/// From this data version `messages.fingerprint` holds a SHA-256 of the
/// normalized item instead of the normalized JSON itself.
const HASHED_FINGERPRINT_VERSION: i64 = 2;
// v4 rehashes retained originals without duplicate turn stamps or empty reasoning arrays.
const SEMANTIC_FINGERPRINT_VERSION: i64 = 4;
/// The archive worker limits each pass to this many sessions.
pub(crate) const MAINTENANCE_BATCH_SIZE: usize = 8;
// Decimal MB, measured in SQLite pages (including committed WAL changes).
const ARCHIVE_LIMIT_BYTES: i64 = 500_000_000;
const BODY_BATCH_BYTES: usize = 4 * 1024 * 1024;
type StoredBody = (SqlValue, i64, i64, Option<Vec<u8>>);
type StoredResponseAnchor = (StoredBody, Option<i64>, Option<i64>, Option<String>);
type ResponseAnchor = (Vec<Value>, Option<usize>, Option<String>);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    session_key TEXT PRIMARY KEY,
    revision INTEGER NOT NULL DEFAULT 0,
    next_ref INTEGER NOT NULL DEFAULT 1,
    next_block INTEGER NOT NULL DEFAULT 1,
    updated_at INTEGER NOT NULL,
    last_error TEXT,
    preview TEXT,
    preview_resolved INTEGER NOT NULL DEFAULT 0,
    view_stats_valid INTEGER NOT NULL DEFAULT 0,
    view_stats_gen INTEGER NOT NULL DEFAULT 0,
    cached_view_tokens INTEGER NOT NULL DEFAULT 0,
    cached_expired_messages INTEGER NOT NULL DEFAULT 0,
    cached_tier_messages INTEGER NOT NULL DEFAULT 0,
    cached_tier_t1 INTEGER NOT NULL DEFAULT 0,
    cached_tier_t2 INTEGER NOT NULL DEFAULT 0,
    cached_tier_t3 INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS sessions_recent ON sessions (updated_at DESC, session_key DESC);
CREATE TABLE IF NOT EXISTS inherited_checkpoints (
    session_key TEXT PRIMARY KEY,
    token_digest BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS nudge_state (
    session_key TEXT PRIMARY KEY,
    state_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS messages (
    session_key TEXT NOT NULL,
    reference TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    legacy_fingerprint INTEGER NOT NULL DEFAULT 0,
    item_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expired_at INTEGER,
    body_codec INTEGER NOT NULL DEFAULT 0,
    body_bytes INTEGER NOT NULL DEFAULT 0,
    body_checksum BLOB,
    body_kind TEXT,
    body_tool TEXT,
    token_estimate INTEGER,
    PRIMARY KEY (session_key, reference)
);
-- These two ordered maps are accessed by their composite keys. Keep one
-- B-tree each for new archives; existing rowid tables need no rebuild.
CREATE TABLE IF NOT EXISTS history (
    session_key TEXT NOT NULL,
    position INTEGER NOT NULL,
    reference TEXT NOT NULL,
    PRIMARY KEY (session_key, position)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS history_anchor_rebases (
    session_key TEXT NOT NULL,
    anchor_tip TEXT NOT NULL,
    prefix_len INTEGER NOT NULL,
    prefix_tip TEXT,
    PRIMARY KEY (session_key, anchor_tip)
);
CREATE TABLE IF NOT EXISTS blocks (
    session_key TEXT NOT NULL,
    block_id TEXT NOT NULL,
    tier INTEGER NOT NULL,
    topic TEXT NOT NULL,
    summary TEXT NOT NULL,
    direct_refs TEXT NOT NULL,
    full_refs TEXT NOT NULL,
    start_position INTEGER NOT NULL,
    end_position INTEGER NOT NULL,
    superseded_by TEXT,
    covered_tokens INTEGER NOT NULL DEFAULT 0,
    replacement_tokens INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (session_key, block_id)
);
CREATE TABLE IF NOT EXISTS segments (
    session_key TEXT NOT NULL,
    revision INTEGER NOT NULL,
    position INTEGER NOT NULL,
    end_position INTEGER NOT NULL,
    kind TEXT NOT NULL,
    reference TEXT NOT NULL,
    PRIMARY KEY (session_key, revision, position)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS responses (
    session_key TEXT NOT NULL,
    response_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    output_json TEXT NOT NULL DEFAULT '[]',
    body_codec INTEGER NOT NULL DEFAULT 0,
    body_bytes INTEGER NOT NULL DEFAULT 0,
    body_checksum BLOB,
    created_at INTEGER NOT NULL,
    expired_at INTEGER,
    history_len INTEGER,
    history_tip TEXT,
    legacy_grant TEXT,
    PRIMARY KEY (session_key, response_id)
);
CREATE INDEX IF NOT EXISTS responses_by_id ON responses (response_id);
CREATE TABLE IF NOT EXISTS leases (
    session_key TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    acquired_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS turns (
    session_key TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL,
    cached_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_metrics_available INTEGER NOT NULL DEFAULT 0,
    codex_thread_id TEXT
);
CREATE INDEX IF NOT EXISTS turns_session ON turns (session_key, at_ms);
CREATE TABLE IF NOT EXISTS maintenance (
    name TEXT PRIMARY KEY,
    at INTEGER NOT NULL
);
";

/// Stored fingerprint of one normalized history item.
pub(super) fn fingerprint_digest(normalized: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, normalized.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Cached prompt tokens are a subset of the billed input tokens.
pub(crate) fn cache_hit_percent(cached_tokens: u64, input_tokens: u64) -> Option<f64> {
    (input_tokens > 0).then_some(cached_tokens as f64 / input_tokens as f64 * 100.0)
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
pub(crate) struct SessionRow {
    pub revision: i64,
    pub next_ref: u64,
    pub next_block: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct HistoryEntry {
    pub position: i64,
    pub reference: String,
}

#[derive(Clone, Debug)]
pub(crate) struct SegmentRow {
    pub position: i64,
    pub end_position: i64,
    pub kind: SegmentKind,
    pub reference: String,
}

#[derive(Clone, Debug)]
pub(crate) struct BlockRow {
    pub id: String,
    pub tier: Tier,
    pub topic: String,
    pub summary: String,
    pub direct_refs: Vec<DirectRef>,
    pub full_refs: Vec<String>,
}

/// Billed usage of one upstream round; unknown counters are not recorded so
/// cached-token totals stay honest.
#[derive(Clone, Debug)]
pub(crate) struct TurnSample {
    pub at_ms: i64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub cache_metrics_available: bool,
    pub codex_thread_id: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct SessionUsage {
    pub session: String,
    pub codex_thread_id: Option<String>,
    pub revision: i64,
    pub updated_at: i64,
    pub messages: u64,
    /// Blocks created, including the ones a higher tier superseded.
    pub compressions: u64,
    /// Tokens the live blocks removed from the view.
    pub saved_tokens: u64,
    pub cache: CacheStats,
}

#[derive(Clone, Debug)]
pub(crate) struct SearchHit {
    pub kind: String,
    pub reference: String,
    pub title: String,
    pub snippet: String,
}

pub(crate) struct Store {
    connection: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("create context database directory {}", parent.display())
            })?;
        }
        let connection = Connection::open(path)
            .with_context(|| format!("open context database {}", path.display()))?;
        let store = Self { connection };
        store.configure()?;
        Ok(store)
    }

    fn configure(&self) -> Result<()> {
        self.connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .context("set context busy timeout")?;
        // WAL initializes the file header. Set the pointer-map mode first so a
        // new archive can shrink incrementally without an initial full VACUUM.
        if self
            .connection
            .pragma_query_value(None, "page_count", |r| r.get::<_, i64>(0))?
            == 0
        {
            self.connection
                .pragma_update(None, "auto_vacuum", "INCREMENTAL")
                .context("set context auto vacuum mode")?;
        }
        self.connection
            .pragma_update(None, "journal_mode", "WAL")
            .context("set context journal mode")?;
        self.connection
            .pragma_update(None, "synchronous", "NORMAL")
            .context("set context synchronous mode")?;
        self.connection
            .pragma_update(None, "journal_size_limit", 8 * 1024 * 1024)?;
        self.connection
            .pragma_update(None, "wal_autocheckpoint", 256)?;
        self.connection
            .pragma_update(None, "cache_size", -64)
            .context("set context sqlite cache size")?;
        self.connection
            .pragma_update(None, "temp_store", "FILE")
            .context("set context sqlite temp store")?;
        // A new database starts in the current format, so it needs neither
        // the digest upgrade, its backup, nor a full VACUUM later.
        let fresh: bool = self
            .connection
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'messages')",
                [],
                |row| row.get(0),
            )
            .context("inspect context schema")?;
        self.connection
            .execute_batch(SCHEMA)
            .context("create context schema")?;
        if fresh {
            self.connection
                .pragma_update(None, "user_version", SEMANTIC_FINGERPRINT_VERSION)
                .context("save context data version")?;
        }
        self.upgrade_response_output()
            .context("upgrade context schema")?;
        self.upgrade_block_tokens()
            .context("upgrade context schema")?;
        let mut statement = self.connection.prepare("PRAGMA table_info(turns)")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        if !columns
            .iter()
            .any(|column| column == "cache_metrics_available")
        {
            // Legacy rounds have no provider/model identity. Keep billed usage,
            // but do not claim their cache counters are comparable.
            self.connection.execute("ALTER TABLE turns ADD COLUMN cache_metrics_available INTEGER NOT NULL DEFAULT 0", [])
                .context("upgrade context cache accounting")?;
        }
        if !columns.iter().any(|column| column == "codex_thread_id") {
            self.connection
                .execute("ALTER TABLE turns ADD COLUMN codex_thread_id TEXT", [])
                .context("upgrade context thread metadata")?;
        }
        self.upgrade_retention_columns()
            .context("upgrade context retention schema")?;
        self.backfill_latest_response_anchor()
            .context("backfill latest context response anchor")?;
        self.upgrade_reasoning_fingerprints()?;
        // CLI readers share this database with the gateway. Opening another
        // connection must never revoke a live turn's lease.
        self.connection
            .execute("DELETE FROM leases WHERE expires_at <= ?1", [unix_now()])
            .context("clear expired context leases")?;
        self.upgrade_fingerprints()?;
        Ok(())
    }

    /// Rehashes retained originals with the current comparison semantics.
    /// Expired originals keep their legacy digest for verified replay matching.
    fn upgrade_fingerprints(&self) -> Result<bool> {
        let version: i64 = self
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("read context data version")?;
        if version >= SEMANTIC_FINGERPRINT_VERSION {
            return Ok(false);
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
                .context("begin context fingerprint upgrade")?;
        let version: i64 = transaction
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("read context data version")?;
        if version >= SEMANTIC_FINGERPRINT_VERSION {
            return Ok(false);
        }
        let mut last_rowid = 0_i64;
        loop {
            let batch = {
                let mut statement = transaction
                    .prepare_cached(
                        "SELECT rowid FROM messages WHERE rowid > ?1 ORDER BY rowid LIMIT 512",
                    )
                    .context("prepare fingerprint digest batch")?;
                statement
                    .query_map([last_rowid], |row| row.get::<_, i64>(0))
                    .context("read fingerprint digest batch")?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .context("read fingerprint digest row")?
            };
            let Some(rowid) = batch.last() else {
                break;
            };
            last_rowid = *rowid;
            let mut update = transaction
                .prepare_cached(
                    "UPDATE messages SET fingerprint = ?2, legacy_fingerprint = ?3 WHERE rowid = ?1",
                )
                .context("prepare fingerprint digest update")?;
            let mut read = transaction.prepare_cached(
                "SELECT fingerprint, item_json, body_codec, body_bytes, body_checksum, expired_at
                 FROM messages WHERE rowid = ?1",
            )?;
            for rowid in &batch {
                // Decode one body at a time; a batch can contain huge tool outputs.
                let (legacy, stored, expired): (String, StoredBody, Option<i64>) = read
                    .query_row([rowid], |row| {
                        Ok((row.get(0)?, stored_body(row, 1)?, row.get(5)?))
                    })
                    .context("read archived fingerprint body")?;
                let retained = expired.is_none()
                    && !matches!(&stored.0, SqlValue::Text(raw) if raw.is_empty());
                let digest = if retained {
                    let raw = body::decode(stored.0, stored.1, stored.2, stored.3.as_deref())?;
                    let item: Value =
                        serde_json::from_str(&raw).context("parse archived fingerprint body")?;
                    fingerprint(&item)?
                } else if version < HASHED_FINGERPRINT_VERSION {
                    fingerprint_digest(&legacy)
                } else {
                    legacy
                };
                update
                    .execute(params![rowid, digest, !retained])
                    .context("store fingerprint digest")?;
            }
        }
        transaction
            .pragma_update(None, "user_version", SEMANTIC_FINGERPRINT_VERSION)
            .context("save context data version")?;
        transaction
            .commit()
            .context("commit fingerprint digest upgrade")?;
        Ok(true)
    }

    fn upgrade_retention_columns(&self) -> Result<()> {
        let columns = [
            ("messages", "expired_at", "expired_at INTEGER"),
            (
                "messages",
                "legacy_fingerprint",
                "legacy_fingerprint INTEGER NOT NULL DEFAULT 0",
            ),
            ("responses", "expired_at", "expired_at INTEGER"),
            ("responses", "history_len", "history_len INTEGER"),
            ("responses", "history_tip", "history_tip TEXT"),
            ("responses", "legacy_grant", "legacy_grant TEXT"),
            (
                "messages",
                "body_codec",
                "body_codec INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "messages",
                "body_bytes",
                "body_bytes INTEGER NOT NULL DEFAULT 0",
            ),
            ("messages", "body_checksum", "body_checksum BLOB"),
            ("messages", "body_kind", "body_kind TEXT"),
            ("messages", "body_tool", "body_tool TEXT"),
            ("messages", "token_estimate", "token_estimate INTEGER"),
            ("sessions", "preview", "preview TEXT"),
            (
                "sessions",
                "preview_resolved",
                "preview_resolved INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "sessions",
                "view_stats_valid",
                "view_stats_valid INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "sessions",
                "view_stats_gen",
                "view_stats_gen INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "sessions",
                "cached_view_tokens",
                "cached_view_tokens INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "sessions",
                "cached_expired_messages",
                "cached_expired_messages INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "sessions",
                "cached_tier_messages",
                "cached_tier_messages INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "sessions",
                "cached_tier_t1",
                "cached_tier_t1 INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "sessions",
                "cached_tier_t2",
                "cached_tier_t2 INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "sessions",
                "cached_tier_t3",
                "cached_tier_t3 INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "responses",
                "body_codec",
                "body_codec INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "responses",
                "body_bytes",
                "body_bytes INTEGER NOT NULL DEFAULT 0",
            ),
            ("responses", "body_checksum", "body_checksum BLOB"),
        ];
        let mut missing = Vec::new();
        for (table, column, definition) in columns {
            if !self.has_column(table, column)? {
                missing.push((table, column, definition));
            }
        }
        if !missing.is_empty() {
            let transaction =
                Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
            // A concurrent CLI may have completed the same schema upgrade.
            for (table, column, definition) in missing {
                if self.has_column(table, column)? {
                    continue;
                }
                transaction
                    .execute(&format!("ALTER TABLE {table} ADD COLUMN {definition}"), [])
                    .with_context(|| format!("add context {table}.{column}"))?;
            }
            transaction.commit().context("commit context body schema")?;
        }
        let has_v2_triggers: bool = self.connection.query_row(
            "SELECT COUNT(*) = 2 FROM sqlite_master
             WHERE type = 'trigger'
               AND name IN ('messages_invalidate_view_stats_upd', 'messages_invalidate_view_stats_del')
               AND sql LIKE '%view_stats_gen%'",
            [],
            |row| row.get(0),
        )?;
        if !has_v2_triggers {
            self.connection
                .execute_batch(
                    "DROP TRIGGER IF EXISTS messages_invalidate_view_stats_upd;
                     DROP TRIGGER IF EXISTS messages_invalidate_view_stats_del;
                     CREATE TRIGGER messages_invalidate_view_stats_upd
                     AFTER UPDATE OF expired_at, item_json ON messages
                     BEGIN
                         UPDATE sessions
                         SET view_stats_valid = 0, view_stats_gen = view_stats_gen + 1
                         WHERE session_key = NEW.session_key;
                     END;
                     CREATE TRIGGER messages_invalidate_view_stats_del
                     AFTER DELETE ON messages
                     BEGIN
                         UPDATE sessions
                         SET view_stats_valid = 0, view_stats_gen = view_stats_gen + 1
                         WHERE session_key = OLD.session_key;
                     END;",
                )
                .context("create context view stats triggers")?;
        }
        Ok(())
    }

    fn backfill_latest_response_anchor(&self) -> Result<()> {
        let done: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM maintenance WHERE name = 'response-anchors')",
            [],
            |row| row.get(0),
        )?;
        if done {
            return Ok(());
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let done: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM maintenance WHERE name = 'response-anchors')",
            [],
            |row| row.get(0),
        )?;
        if done {
            return Ok(());
        }
        transaction.execute(
            "WITH latest AS (
                 SELECT rowid AS id, ROW_NUMBER() OVER (
                     PARTITION BY session_key ORDER BY created_at DESC, rowid DESC
                 ) AS rank FROM responses
             ) UPDATE responses SET
                 history_len = (SELECT COUNT(*) FROM history h WHERE h.session_key = responses.session_key),
                 history_tip = (SELECT h.reference FROM history h
                     WHERE h.session_key = responses.session_key ORDER BY h.position DESC LIMIT 1)
             WHERE history_len IS NULL AND rowid IN (SELECT id FROM latest WHERE rank = 1)
               AND revision = (SELECT s.revision FROM sessions s WHERE s.session_key = responses.session_key)
               AND created_at > (SELECT s.updated_at FROM sessions s WHERE s.session_key = responses.session_key)",
            [],
        ).context("backfill current response history anchor")?;
        transaction.execute(
            "INSERT INTO maintenance(name,at) VALUES ('response-anchors',?1)",
            [unix_now()],
        )?;
        transaction
            .commit()
            .context("commit context response anchors")?;
        Ok(())
    }

    /// Migrate bounded batches; session age never permits deleting history.
    pub(crate) fn maintenance_candidates(&self, limit: usize) -> Result<Vec<String>> {
        let mut statement = self.connection.prepare(
            "SELECT session_key FROM (
                SELECT session_key, MIN(created_at) AS oldest FROM messages
                WHERE (body_bytes = 0 AND item_json <> '' AND expired_at IS NULL)
                   OR length(fingerprint) > 64 GROUP BY session_key
                UNION ALL
                SELECT session_key, MIN(created_at) AS oldest FROM responses
                WHERE body_bytes = 0 AND output_json <> '' AND expired_at IS NULL GROUP BY session_key
             ) GROUP BY session_key ORDER BY MIN(oldest) LIMIT ?1",
        ).context("prepare lossless body migration")?;
        let rows = statement.query_map([limit as i64], |row| row.get(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .context("read body migration candidates")
    }

    pub(crate) fn maintain_session(&mut self, key: &str) -> Result<()> {
        let transaction = self
            .connection
            .transaction()
            .context("begin lossless body migration")?;
        let mut processed = 0;
        let mut compressor = None;
        for (table, column) in [("messages", "item_json"), ("responses", "output_json")] {
            let ids = {
                let mut statement = transaction.prepare(&format!(
                    "SELECT rowid FROM {table} WHERE session_key = ?1 AND body_bytes = 0
                     AND {column} <> '' AND expired_at IS NULL ORDER BY rowid LIMIT 128"
                ))?;
                statement
                    .query_map([key], |row| row.get::<_, i64>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            for id in ids {
                if processed >= BODY_BATCH_BYTES {
                    break;
                }
                let raw: String = transaction.query_row(
                    &format!("SELECT {column} FROM {table} WHERE rowid = ?1"),
                    [id],
                    |row| row.get(0),
                )?;
                let tags = if table == "messages" {
                    Some(
                        serde_json::from_str::<BodyTags>(&raw)
                            .context("read message tags for compression")?,
                    )
                } else {
                    None
                };
                processed += raw.len();
                let encoded = body::encode(raw, true, &mut compressor)?;
                transaction.execute(
                    &format!(
                        "UPDATE {table} SET {column} = ?2, body_codec = ?3,
                    body_bytes = ?4, body_checksum = ?5 WHERE rowid = ?1"
                    ),
                    params![
                        id,
                        encoded.payload,
                        encoded.codec,
                        encoded.bytes,
                        encoded.checksum.as_ref()
                    ],
                )?;
                if let Some(tags) = tags {
                    transaction.execute(
                        "UPDATE messages SET body_kind = ?2, body_tool = ?3 WHERE rowid = ?1",
                        params![id, tags.role.or(tags.item_type), tags.name],
                    )?;
                }
            }
        }
        let fingerprints = {
            let mut statement = transaction.prepare(
                "SELECT reference, fingerprint FROM messages
                WHERE session_key = ?1 AND length(fingerprint) > 64 LIMIT 128",
            )?;
            statement
                .query_map([key], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (reference, fingerprint) in fingerprints {
            transaction.execute(
                "UPDATE messages SET fingerprint = ?3 WHERE session_key = ?1 AND reference = ?2",
                params![key, reference, fingerprint_digest(&fingerprint)],
            )?;
        }
        transaction
            .commit()
            .context("commit lossless body migration")?;
        self.shrink_memory();
        Ok(())
    }

    pub(crate) fn storage_stats(&self) -> Result<Value> {
        let mut result = json!({});
        for (table, column) in [("messages", "item_json"), ("responses", "output_json")] {
            let (count, original, stored, compressed, missing): (i64,i64,i64,i64,i64) = self.connection.query_row(
                &format!("SELECT COUNT(*), COALESCE(SUM(CASE WHEN body_bytes > 0 THEN body_bytes
                    ELSE length(CAST({column} AS BLOB)) END),0), COALESCE(SUM(length(CAST({column} AS BLOB))),0),
                    COALESCE(SUM(body_codec = 1 AND {column} <> '' AND expired_at IS NULL),0),
                    COALESCE(SUM({column} = '' OR expired_at IS NOT NULL),0) FROM {table}"), [],
                |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)))?;
            result[table] = json!({"count":count,"original_bytes":original,"stored_bytes":stored,
                "compressed":compressed,"missing":missing});
        }
        result["missing_messages"] = result["messages"]["missing"].clone();
        result["page_count"] = json!(self.connection.query_row(
            "PRAGMA page_count",
            [],
            |row| row.get::<_, i64>(0)
        )?);
        result["free_pages"] = json!(self.connection.query_row(
            "PRAGMA freelist_count",
            [],
            |row| row.get::<_, i64>(0)
        )?);
        let (busy, log, checkpointed) = self.checkpoint()?;
        result["wal"] = json!({"busy":busy,"log_pages":log,"checkpointed_pages":checkpointed});
        Ok(result)
    }

    pub(crate) fn compact(&self) -> Result<()> {
        self.connection
            .execute_batch("VACUUM")
            .context("compact context database")?;
        self.checkpoint()?;
        self.shrink_memory();
        Ok(())
    }

    /// Releases SQLite's transient page cache after a heavy maintenance pass.
    fn shrink_memory(&self) {
        if let Err(error) = self.connection.execute_batch("PRAGMA shrink_memory;") {
            tracing::debug!(%error, "context sqlite shrink_memory failed");
        }
    }

    fn checkpoint(&self) -> Result<(i64, i64, i64)> {
        let checkpoint: (i64, i64, i64) =
            self.connection
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
        if checkpoint.0 != 0 || checkpoint.1 != checkpoint.2 || checkpoint.1 < 2048 {
            tracing::debug!(
                busy = checkpoint.0,
                log_pages = checkpoint.1,
                checkpointed_pages = checkpoint.2,
                "context WAL checkpoint"
            );
            return Ok(checkpoint);
        }
        // A pinned reader must not stall forwarding just to reclaim WAL space.
        self.connection.busy_timeout(std::time::Duration::ZERO)?;
        let truncated = self
            .connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            });
        self.connection
            .busy_timeout(std::time::Duration::from_secs(5))?;
        truncated.context("truncate checkpointed context WAL")
    }

    pub(crate) fn reclaim_archive(
        &mut self,
        engine: &std::sync::Arc<super::ContextEngine>,
        size_only: bool,
    ) -> Result<bool> {
        let page_size: i64 = self
            .connection
            .pragma_query_value(None, "page_size", |r| r.get(0))?;
        let limit = ARCHIVE_LIMIT_BYTES / page_size;
        let pages: i64 = self
            .connection
            .pragma_query_value(None, "page_count", |r| r.get(0))?;
        if size_only && pages <= limit {
            return Ok(false);
        }
        let mut evicted = 0;
        if pages > limit {
            // Request preparation can read this store before it knows which
            // session to lease. Never wait on a reader under the store mutex.
            let Ok(_guard) = engine.selecting_session.try_write() else {
                return Ok(!size_only);
            };
            // Serialize selection with other maintenance processes. Never wait for
            // a turn while holding the writer lock, or evict it mid-request.
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut leases = Vec::new();
            {
                let mut candidates = tx.prepare(
                    "SELECT session_key FROM sessions AS s
                     WHERE NOT EXISTS (SELECT 1 FROM leases AS l
                         WHERE l.session_key = s.session_key AND l.expires_at > ?1)
                     ORDER BY updated_at, session_key",
                )?;
                let mut rows = candidates.query([unix_now()])?;
                let mut victims = Vec::new();
                while victims.len() < MAINTENANCE_BATCH_SIZE
                    && let Some(row) = rows.next()?
                {
                    let key: String = row.get(0)?;
                    if let Some(lease) = engine.try_acquire_lease(&key)? {
                        leases.push(lease);
                        victims.push(key);
                    }
                }
                drop(rows);
                for key in victims {
                    // Free pages are reusable. Stop before deleting another session
                    // if incremental vacuum alone can meet the budget.
                    let live: i64 = tx.query_row(
                        "SELECT page_count - freelist_count FROM pragma_page_count, pragma_freelist_count",
                        [], |row| row.get(0),
                    )?;
                    if live <= limit {
                        break;
                    }
                    // Legacy schemas have no cascading foreign keys.
                    for table in [
                        "sessions",
                        "messages",
                        "responses",
                        "history",
                        "history_anchor_rebases",
                        "blocks",
                        "segments",
                        "inherited_checkpoints",
                        "nudge_state",
                        "turns",
                        "leases",
                    ] {
                        tx.execute(
                            &format!("DELETE FROM {table} WHERE session_key = ?1"),
                            [&key],
                        )?;
                    }
                    evicted += 1;
                }
            }
            tx.commit()?;
            drop(leases);
            if evicted > 0 {
                tracing::info!(evicted, "removed oldest idle context sessions");
            }
        }
        // This pragma yields one row per page; stopping after the first row
        // would return only one page even when a larger batch was requested.
        {
            let mut statement = self.connection.prepare("PRAGMA incremental_vacuum(8192)")?;
            let mut pages = statement.query([])?;
            while pages
                .next()
                .context("reclaim context archive pages")?
                .is_some()
            {}
        }
        self.checkpoint()?;
        self.shrink_memory();
        let free_pages: i64 = self
            .connection
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
        let auto_vacuum: i64 = self
            .connection
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
        let remaining: i64 = self
            .connection
            .pragma_query_value(None, "page_count", |r| r.get(0))?;
        if remaining > limit && remaining - free_pages <= limit && auto_vacuum == 0 {
            // Older archives need one rebuild to enable incremental reclamation.
            self.connection
                .pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
            self.compact()?;
            return Ok(true);
        }
        // If only leased sessions remain, skip fast retries until the next poll.
        Ok((remaining > limit && (!size_only || evicted > 0))
            || (auto_vacuum == 2 && free_pages > 0))
    }

    /// Context databases written before response mapping existed lack the
    /// recorded output column, so an in-place upgrade has to add it.
    fn upgrade_response_output(&self) -> Result<()> {
        let mut statement = self
            .connection
            .prepare("PRAGMA table_info(responses)")
            .context("inspect context responses table")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .context("read context responses columns")?;
        let mut present = false;
        for column in columns {
            if column.context("read context responses column")? == "output_json" {
                present = true;
            }
        }
        drop(statement);
        if present {
            return Ok(());
        }
        self.connection
            .execute(
                "ALTER TABLE responses ADD COLUMN output_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )
            .context("add context responses output column")?;
        Ok(())
    }

    fn upgrade_reasoning_fingerprints(&self) -> Result<()> {
        let version: i64 = self
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("read context data version")?;
        if version >= REASONING_FINGERPRINT_VERSION {
            return Ok(());
        }
        let transaction = self
            .connection
            .unchecked_transaction()
            .context("begin reasoning fingerprint upgrade")?;
        // Old fingerprints treated omitted reasoning content and null as edits.
        transaction
            .execute(
                "UPDATE messages SET fingerprint = json_remove(fingerprint, '$.content')
                 WHERE json_type(fingerprint, '$.content') = 'null'
                   AND json_extract(fingerprint, '$.type') = 'reasoning'",
                [],
            )
            .context("normalize archived reasoning fingerprints")?;
        transaction
            .pragma_update(None, "user_version", REASONING_FINGERPRINT_VERSION)
            .context("save context data version")?;
        transaction
            .commit()
            .context("commit reasoning fingerprint upgrade")
    }

    /// Blocks written before compression sizes were tracked report zero, which
    /// the statistics show as "no saving recorded" rather than a wrong number.
    fn upgrade_block_tokens(&self) -> Result<()> {
        for (column, definition) in [
            (
                "covered_tokens",
                "covered_tokens INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "replacement_tokens",
                "replacement_tokens INTEGER NOT NULL DEFAULT 0",
            ),
        ] {
            if self.has_column("blocks", column)? {
                continue;
            }
            self.connection
                .execute(&format!("ALTER TABLE blocks ADD COLUMN {definition}"), [])
                .with_context(|| format!("add context block {column} column"))?;
        }
        Ok(())
    }

    fn has_column(&self, table: &str, column: &str) -> Result<bool> {
        let mut statement = self
            .connection
            .prepare(&format!("PRAGMA table_info({table})"))
            .with_context(|| format!("inspect context {table} table"))?;
        let mut rows = statement
            .query([])
            .with_context(|| format!("read context {table} columns"))?;
        while let Some(row) = rows.next().context("read context column")? {
            let name: String = row.get(1).context("read context column name")?;
            if name == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn nudge_state(&self, key: &str) -> Result<NudgeState> {
        let encoded: Option<String> = self
            .connection
            .query_row(
                "SELECT state_json FROM nudge_state WHERE session_key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .context("read context nudge state")?;
        match encoded {
            Some(encoded) => serde_json::from_str(&encoded).context("decode context nudge state"),
            None => Ok(NudgeState::default()),
        }
    }

    pub(super) fn save_nudge_state(&self, key: &str, state: &NudgeState) -> Result<()> {
        let encoded = serde_json::to_string(state).context("encode context nudge state")?;
        self.connection
            .execute(
                "INSERT INTO nudge_state (session_key, state_json) VALUES (?1, ?2)
             ON CONFLICT(session_key) DO UPDATE SET state_json = excluded.state_json",
                params![key, encoded],
            )
            .context("save context nudge state")?;
        Ok(())
    }

    pub fn ensure_session(&mut self, key: &str) -> Result<SessionRow> {
        self.connection
            .execute(
                "INSERT OR IGNORE INTO sessions (session_key, revision, next_ref, next_block, updated_at)
                 VALUES (?1, 0, 1, 1, ?2)",
                params![key, unix_now()],
            )
            .context("create context session")?;
        self.session_row(&self.connection, key)
    }

    fn session_row(&self, connection: &Connection, key: &str) -> Result<SessionRow> {
        connection
            .query_row(
                "SELECT revision, next_ref, next_block FROM sessions WHERE session_key = ?1",
                params![key],
                |row| {
                    Ok(SessionRow {
                        revision: row.get(0)?,
                        next_ref: row.get::<_, i64>(1)?.max(1) as u64,
                        next_block: row.get::<_, i64>(2)?.max(1) as u64,
                    })
                },
            )
            .optional()
            .context("read context session")?
            .context("context session disappeared")
    }

    /// Old gateway archives identified a session but not an individual API
    /// key. Freeze the upgrade decision once, including ambiguous installs.
    /// New replies and replacements must never become eligible on restart.
    pub(super) fn bind_legacy_gateway(&mut self, grant: Option<(&str, i64)>) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "INSERT OR IGNORE INTO maintenance(name,at) VALUES ('gateway-grant-cutover',?1)",
            [unix_now()],
        )? == 1
            && let Some((owner, since)) = grant
        {
            let prefix = format!("gateway{}", super::types::SESSION_SEPARATOR);
            tx.execute(
                "UPDATE responses SET legacy_grant=?1
                 WHERE legacy_grant IS NULL AND created_at>=?2 AND expired_at IS NULL
                   AND substr(session_key,1,length(?3))=?3
                   AND session_key IN (SELECT session_key FROM messages
                       GROUP BY session_key HAVING MIN(created_at)>=?2)",
                params![owner, since, prefix],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn legacy_input(&self, grant: &str, session: &str, id: &str) -> Result<Vec<Value>> {
        // Keep the owner, anchor and contents on a single SQLite read snapshot.
        let tx = self.connection.unchecked_transaction()?;
        let authorized: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM responses WHERE session_key=?1 AND response_id=?2
               AND legacy_grant=?3 AND expired_at IS NULL)",
            params![session, id, grant],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            authorized && self.response_owner(id)?.as_deref() == Some(session),
            "unverified legacy response"
        );
        let Some((output, Some(len), tip)) = self.response_anchor(session, id)? else {
            bail!("missing legacy response anchor")
        };
        self.validate_history_anchor(session, len, tip.as_deref())?;
        let mut input = self.history_items_until(session, len)?;
        anyhow::ensure!(input.len() == len, "incomplete legacy response prefix");
        input.extend(output);
        tx.commit()?;
        Ok(input)
    }

    /// Records the client-visible output of a completed response so a later
    /// chained request can rebuild its full input from the archive.
    pub fn record_response(
        &mut self,
        key: &str,
        response_id: &str,
        revision: i64,
        output: &[Value],
    ) -> Result<()> {
        let output_json =
            serde_json::to_string(output).context("encode recorded response output")?;
        let encoded = body::encode(output_json, false, &mut None)?;
        let (history_len, history_tip) = self.history_anchor(key)?;
        self.connection
            .execute(
                "INSERT INTO responses (session_key, response_id, revision, output_json, created_at, history_len, history_tip,
                     body_codec, body_bytes, body_checksum, legacy_grant)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '')
                 ON CONFLICT(session_key, response_id) DO UPDATE SET
                   legacy_grant = '',
                   revision = excluded.revision,
                   output_json = excluded.output_json,
                   body_codec = excluded.body_codec,
                   body_bytes = excluded.body_bytes,
                   body_checksum = excluded.body_checksum,
                   expired_at = NULL,
                   history_len = excluded.history_len,
                   history_tip = excluded.history_tip",
                params![key, response_id, revision, encoded.payload, unix_now(), history_len as i64, history_tip, encoded.codec, encoded.bytes, encoded.checksum.as_ref()],
            )
            .context("record context response")?;
        Ok(())
    }

    pub fn response_output(&self, key: &str, response_id: &str) -> Result<Option<Vec<Value>>> {
        let recorded: Option<(StoredBody, Option<i64>)> = self
            .connection
            .query_row(
                "SELECT output_json, body_codec, body_bytes, body_checksum, expired_at FROM responses WHERE session_key = ?1 AND response_id = ?2",
                params![key, response_id],
                |row| Ok((stored_body(row, 0)?, row.get(4)?)),
            )
            .optional()
            .context("read recorded response output")?;
        recorded
            .map(|(json, expired_at)| {
                if expired_at.is_some() {
                    bail!("response {response_id} output expired from the context archive")
                }
                serde_json::from_str(&body::decode(json.0, json.1, json.2, json.3.as_deref())?)
                    .context("parse recorded response output")
            })
            .transpose()
    }

    pub(crate) fn response_anchor(
        &self,
        key: &str,
        response_id: &str,
    ) -> Result<Option<ResponseAnchor>> {
        let record: Option<StoredResponseAnchor> = self
            .connection
            .query_row(
                "SELECT output_json, body_codec, body_bytes, body_checksum, expired_at, history_len, history_tip FROM responses
                 WHERE session_key = ?1 AND response_id = ?2",
                params![key, response_id],
                |row| Ok((stored_body(row, 0)?, row.get(4)?, row.get(5)?, row.get(6)?)),
            )
            .optional()
            .context("read context response anchor")?;
        let Some((output, expired_at, history_len, history_tip)) = record else {
            return Ok(None);
        };
        if expired_at.is_some() {
            bail!("response {response_id} output expired from the context archive");
        }
        let output = serde_json::from_str(&body::decode(
            output.0,
            output.1,
            output.2,
            output.3.as_deref(),
        )?)
        .context("parse recorded response output")?;
        let history_len = history_len
            .map(|length| usize::try_from(length).context("response history anchor length"))
            .transpose()?;
        Ok(Some((output, history_len, history_tip)))
    }

    pub(crate) fn history_anchor(&self, key: &str) -> Result<(usize, Option<String>)> {
        let (length, tip): (i64, Option<String>) = self
            .connection
            .query_row(
                "SELECT COUNT(*), (SELECT h.reference FROM history h
                 WHERE h.session_key = ?1 ORDER BY h.position DESC LIMIT 1)
             FROM history WHERE session_key = ?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .context("read context history anchor")?;
        Ok((
            usize::try_from(length).context("context history anchor length")?,
            tip,
        ))
    }

    pub(crate) fn validate_history_anchor(
        &self,
        key: &str,
        length: usize,
        tip: Option<&str>,
    ) -> Result<()> {
        let (current_len, _) = self.history_anchor(key)?;
        if length > current_len {
            bail!("context history anchor is ahead of the archive");
        }
        if length > 0 && tip.is_none() {
            bail!("context history anchor is missing its tip reference");
        }
        if let Some(expected) = tip {
            if length == 0 {
                bail!("empty context history anchor has a fingerprint");
            }
            let actual: Option<String> = self.connection.query_row(
                "SELECT h.reference FROM history h WHERE h.session_key = ?1 AND h.position = ?2",
                params![key, length as i64 - 1],
                |row| row.get(0),
            ).optional().context("read context anchor fingerprint")?;
            if actual.as_deref() != Some(expected) {
                bail!("context history anchor does not match the archive");
            }
        }
        Ok(())
    }

    pub(super) fn inherited_checkpoint(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.connection
            .query_row(
                "SELECT token_digest FROM inherited_checkpoints WHERE session_key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .context("read inherited context checkpoint")
    }

    /// Takes a snapshot of the checkpoint prefix. Copying only the reachable
    /// rows keeps later parent turns out of the child's archive and search.
    pub(super) fn inherit_checkpoint(
        &self,
        key: &str,
        checkpoint: &super::checkpoint::Checkpoint,
        prefix_len: usize,
        token_digest: &[u8],
    ) -> Result<SessionRow> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
                .context("begin inherited context archive")?;
        let source = &checkpoint.session;
        let parent = self.session_row(&transaction, source)?;
        if checkpoint.revision > parent.revision {
            bail!("inherited compaction checkpoint is newer than the archived parent revision");
        }
        self.validate_history_anchor(source, prefix_len, checkpoint.history_tip.as_deref())?;
        let prefix_len = i64::try_from(prefix_len).context("context checkpoint prefix length")?;
        transaction
            .execute(
                "INSERT INTO history (session_key, position, reference)
                 SELECT ?1, position, reference FROM history WHERE session_key = ?2 AND position < ?3",
                params![key, source, prefix_len],
            )
            .context("copy checkpoint history")?;
        transaction
            .execute(
                "INSERT INTO messages (session_key,reference,fingerprint,legacy_fingerprint,item_json,created_at,expired_at,
                                       body_codec,body_bytes,body_checksum,body_kind,body_tool,token_estimate)
                 SELECT ?1,m.reference,m.fingerprint,m.legacy_fingerprint,m.item_json,m.created_at,m.expired_at,
                        m.body_codec,m.body_bytes,m.body_checksum,m.body_kind,m.body_tool,m.token_estimate
                 FROM history h JOIN messages m ON m.reference = h.reference AND m.session_key = ?2
                 WHERE h.session_key = ?1",
                params![key, source],
            )
            .context("copy checkpoint originals")?;
        transaction
            .execute(
                "INSERT INTO segments (session_key,revision,position,end_position,kind,reference)
                 SELECT ?1,revision,position,end_position,kind,reference FROM segments
                 WHERE session_key = ?2 AND revision = ?3 AND end_position < ?4",
                params![key, source, parent.revision, prefix_len],
            )
            .context("copy checkpoint segments")?;
        transaction
            .execute(
                "WITH RECURSIVE block_tree(id) AS (
                     SELECT reference FROM segments WHERE session_key = ?1 AND kind = 'block'
                     UNION
                     SELECT json_extract(ref.value, '$.reference')
                     FROM block_tree t JOIN blocks b ON b.session_key = ?2 AND b.block_id = t.id,
                          json_each(b.direct_refs) ref
                     WHERE json_extract(ref.value, '$.kind') = 'block'
                 )
                 INSERT INTO blocks (session_key,block_id,tier,topic,summary,direct_refs,full_refs,
                                     start_position,end_position,superseded_by,covered_tokens,
                                     replacement_tokens,created_at)
                 SELECT ?1,b.block_id,b.tier,b.topic,b.summary,b.direct_refs,b.full_refs,
                        b.start_position,b.end_position,b.superseded_by,b.covered_tokens,
                        b.replacement_tokens,b.created_at
                 FROM block_tree t JOIN blocks b ON b.session_key = ?2 AND b.block_id = t.id",
                params![key, source],
            )
            .context("copy checkpoint summary blocks")?;
        // Later parent compression may span the checkpoint boundary. Restore
        // only the part covered by the checkpoint, from retained originals.
        let covered: i64 = transaction
            .query_row(
                "SELECT COALESCE(MAX(end_position) + 1, 0) FROM segments WHERE session_key = ?1",
                [key],
                |row| row.get(0),
            )
            .context("read inherited segment coverage")?;
        let expired: bool = transaction
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM history h LEFT JOIN messages m
                         ON m.session_key = h.session_key AND m.reference = h.reference
                     WHERE h.session_key = ?1 AND h.position >= ?2
                         AND (m.reference IS NULL OR m.expired_at IS NOT NULL OR m.item_json = '')
                 )",
                params![key, covered],
                |row| row.get(0),
            )
            .context("check checkpoint originals")?;
        if expired {
            bail!(
                "cannot inherit compaction checkpoint: originals needed at the fork point expired"
            );
        }
        transaction
            .execute(
                "INSERT INTO segments (session_key,revision,position,end_position,kind,reference)
                 SELECT ?1,?2,position,position,'message',reference FROM history
                 WHERE session_key = ?1 AND position >= ?3",
                params![key, parent.revision, covered],
            )
            .context("restore checkpoint originals at the fork point")?;
        transaction
            .execute(
                "UPDATE sessions SET revision=?2,next_ref=?3,next_block=?4,updated_at=?5,view_stats_valid=0,view_stats_gen=view_stats_gen+1 WHERE session_key=?1",
                params![key, parent.revision, parent.next_ref, parent.next_block, unix_now()],
            )
            .context("initialize inherited context session")?;
        transaction
            .execute(
                "INSERT INTO inherited_checkpoints (session_key, token_digest) VALUES (?1, ?2)",
                params![key, token_digest],
            )
            .context("record inherited context checkpoint")?;
        transaction
            .commit()
            .context("commit inherited context archive")?;
        Ok(parent)
    }

    /// Reconciles a same-session delta with the current archive. If its
    /// authenticated anchor is no longer reachable, use the available prefix.
    /// Keep message encoding and token estimates in sync with `sync_history`.
    pub(crate) fn sync_history_from(
        &mut self,
        key: &str,
        items: &[Value],
        fingerprint: impl Fn(&Value) -> Result<String>,
        prefix_len: usize,
        tip: Option<&str>,
    ) -> Result<()> {
        let mut session = self.ensure_session(key)?;
        let history = self.history(key)?;
        let history_len = history.len();
        let reference_at = |length: usize| {
            length
                .checked_sub(1)
                .and_then(|position| history.get(position))
                .map(|entry| entry.reference.as_str())
        };
        let unaligned_tip = match (prefix_len, tip) {
            (0, None) => None,
            (0, Some(_)) | (_, None) => bail!("invalid context history anchor"),
            (_, Some(tip)) => (reference_at(prefix_len) != Some(tip)).then_some(tip),
        };
        let mut rebase = None;
        let prefix_len = if let Some(tip) = unaligned_tip {
            let saved: Option<(usize, Option<String>)> = self
                .connection
                .query_row(
                    "SELECT prefix_len, prefix_tip FROM history_anchor_rebases
                 WHERE session_key = ?1 AND anchor_tip = ?2",
                    params![key, tip],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .context("read reconciled context anchor")?;
            let valid = saved.filter(|(length, reference)| {
                *length <= history_len && reference_at(*length) == reference.as_deref()
            });
            if let Some((length, _)) = valid {
                length
            } else {
                let length = prefix_len.min(history_len);
                rebase = Some((tip, length, reference_at(length)));
                length
            }
        } else {
            prefix_len
        };
        let (_, common) = self.history_prefix(key, items, &fingerprint, prefix_len)?;
        let divergence = prefix_len + common;
        if common == items.len() && divergence == history_len && rebase.is_none() {
            return Ok(());
        }
        let kept: Vec<SegmentRow> = self
            .segments(key, session.revision)?
            .into_iter()
            .filter(|segment| segment.end_position < divergence as i64)
            .collect();
        let mut coverage = kept.iter().peekable();
        let uncovered: Vec<&HistoryEntry> = history
            .iter()
            .take(divergence)
            .filter(|entry| {
                while coverage
                    .peek()
                    .is_some_and(|segment| segment.end_position < entry.position)
                {
                    coverage.next();
                }
                coverage
                    .peek()
                    .is_none_or(|segment| segment.position > entry.position)
            })
            .collect();
        for entry in &uncovered {
            if self.message_json(key, &entry.reference)?.is_none() {
                bail!(
                    "cannot fork context history: original {} expired from the archive",
                    entry.reference
                );
            }
        }
        let transaction = self
            .connection
            .transaction()
            .context("begin context continuation")?;
        if let Some((tip, length, reference)) = rebase {
            // Keep the same offset when the client retries an old token, even
            // after appending enough items to reach its original length.
            transaction.execute(
                "INSERT INTO history_anchor_rebases (session_key, anchor_tip, prefix_len, prefix_tip)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_key, anchor_tip) DO UPDATE SET
                     prefix_len = excluded.prefix_len, prefix_tip = excluded.prefix_tip",
                params![key, tip, length, reference],
            ).context("record reconciled context anchor")?;
        }
        if divergence < history_len || !uncovered.is_empty() {
            let next_revision = session.revision + 1;
            transaction
                .execute("DELETE FROM segments WHERE session_key = ?1", [key])
                .context("clear segments for continuation fork")?;
            for segment in &kept {
                insert_segment(&transaction, key, next_revision, segment)?;
            }
            for entry in &uncovered {
                insert_segment(
                    &transaction,
                    key,
                    next_revision,
                    &SegmentRow {
                        position: entry.position,
                        end_position: entry.position,
                        kind: SegmentKind::Message,
                        reference: entry.reference.clone(),
                    },
                )?;
            }
            transaction
                .execute(
                    "DELETE FROM history WHERE session_key = ?1 AND position >= ?2",
                    params![key, divergence as i64],
                )
                .context("trim context history at continuation fork")?;
            transaction
                .execute(
                    "UPDATE sessions SET revision = ?2, updated_at = ?3 WHERE session_key = ?1",
                    params![key, next_revision, unix_now()],
                )
                .context("bump context revision for continuation fork")?;
            transaction
                .execute("DELETE FROM nudge_state WHERE session_key = ?1", [key])
                .context("reset context nudge at continuation fork")?;
            session.revision = next_revision;
        }
        let mut next_ref = session.next_ref;
        let mut compressor = None;
        for (offset, item) in items.iter().enumerate().skip(common) {
            let reference = format!("m{next_ref:06}");
            let position = prefix_len + offset;
            let encoded =
                serde_json::to_string(item).context("encode context continuation item")?;
            let token_estimate = estimate_raw_json_tokens(&encoded);
            let stored = body::encode(encoded, false, &mut compressor)?;
            transaction.prepare_cached(
                "INSERT INTO messages (session_key, reference, fingerprint, item_json, created_at,
                    body_codec, body_bytes, body_checksum, body_kind, body_tool, token_estimate)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?.execute(params![key, reference, fingerprint(item)?, stored.payload, unix_now(), stored.codec,
                    stored.bytes, stored.checksum.as_ref(), item.get("role").or_else(|| item.get("type")).and_then(Value::as_str),
                    item.get("name").and_then(Value::as_str), token_estimate],
            ).context("append context continuation message")?;
            transaction
                .prepare_cached(
                    "INSERT INTO history (session_key, position, reference) VALUES (?1, ?2, ?3)",
                )?
                .execute(params![key, position as i64, reference])
                .context("append context continuation history")?;
            insert_segment(
                &transaction,
                key,
                session.revision,
                &SegmentRow {
                    position: position as i64,
                    end_position: position as i64,
                    kind: SegmentKind::Message,
                    reference,
                },
            )?;
            next_ref += 1;
        }
        transaction
            .execute(
                "UPDATE sessions SET next_ref = ?2, updated_at = ?3, view_stats_valid = 0,
                     view_stats_gen = view_stats_gen + 1,
                     preview_resolved = CASE WHEN preview IS NULL THEN 0 ELSE preview_resolved END
                 WHERE session_key = ?1",
                params![key, next_ref as i64, unix_now()],
            )
            .context("update context continuation reference counter")?;
        transaction
            .commit()
            .context("commit context continuation")?;
        if let Some((_, length, _)) = rebase {
            tracing::info!(
                session = %super::types::session_display_name(key),
                prefix_len = length,
                history_len,
                "reconciled a displaced context history anchor"
            );
        }
        Ok(())
    }

    pub fn response_owner(&self, response_id: &str) -> Result<Option<String>> {
        // Providers can reuse IDs. The primary key only guarantees uniqueness
        // within a session, so never let row order select a conversation.
        let mut statement = self
            .connection
            .prepare_cached("SELECT session_key FROM responses WHERE response_id = ?1 LIMIT 2")?;
        let mut rows = statement.query([response_id])?;
        let owner = rows.next()?.map(|row| row.get(0)).transpose()?;
        if rows.next()?.is_some() {
            bail!(super::AmbiguousResponseId);
        }
        Ok(owner)
    }

    /// Returns the archived originals in conversation order.
    pub fn history_items(&self, key: &str) -> Result<Vec<Value>> {
        self.history_items_until(key, usize::MAX)
    }

    fn history_items_until(&self, key: &str, limit: usize) -> Result<Vec<Value>> {
        // Walk the history primary key in order and decode each joined body
        // before stepping the cursor, without keeping a second list of refs.
        let mut statement = self
            .connection
            .prepare_cached(
                "SELECT m.item_json, m.body_codec, m.body_bytes, m.body_checksum,
                    m.expired_at, h.reference, m.reference IS NULL
             FROM history h LEFT JOIN messages m
               ON m.session_key = h.session_key AND m.reference = h.reference
             WHERE h.session_key = ?1 ORDER BY h.position",
            )
            .context("prepare history replay query")?;
        let mut rows = statement
            .query([key])
            .context("query context history for replay")?;
        let mut items = Vec::new();
        while items.len() < limit
            && let Some(row) = rows.next().context("read context history for replay")?
        {
            // Reject a broken reference before decoding the nullable join columns.
            if row.get::<_, bool>(6)? {
                let reference: String = row.get(5)?;
                bail!("context history is missing {reference}");
            }
            let stored = stored_body(row, 0)?;
            if row.get::<_, Option<i64>>(4)?.is_some()
                || matches!(&stored.0, SqlValue::Text(raw) if raw.is_empty())
            {
                let reference: String = row.get(5)?;
                bail!("original {reference} expired from the context archive");
            }
            let encoded = body::decode(stored.0, stored.1, stored.2, stored.3.as_deref())?;
            items.push(serde_json::from_str(&encoded).context("parse archived history item")?);
        }
        Ok(items)
    }

    pub fn history(&self, key: &str) -> Result<Vec<HistoryEntry>> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT h.position, h.reference
                 FROM history h JOIN messages m
                   ON m.session_key = h.session_key AND m.reference = h.reference
                 WHERE h.session_key = ?1 ORDER BY h.position",
            )
            .context("prepare history query")?;
        let rows = statement
            .query_map(params![key], |row| {
                Ok(HistoryEntry {
                    position: row.get(0)?,
                    reference: row.get(1)?,
                })
            })
            .context("query context history")?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row.context("read context history row")?);
        }
        Ok(entries)
    }

    /// Archived history length and the length of its common prefix with
    /// `incoming` items from `start_position`. Rows are compared one at a time, so the
    /// archived fingerprints are never held in memory together.
    pub fn history_prefix(
        &self,
        key: &str,
        incoming: &[Value],
        fingerprint: impl Fn(&Value) -> Result<String>,
        start_position: usize,
    ) -> Result<(usize, usize)> {
        let history_len: i64 = self
            .connection
            .query_row(
                "SELECT COUNT(*) FROM history h JOIN messages m
                   ON m.session_key = h.session_key AND m.reference = h.reference
                 WHERE h.session_key = ?1",
                params![key],
                |row| row.get(0),
            )
            .context("count context history")?;
        let history_len = usize::try_from(history_len).context("context history length")?;
        let mut statement = self
            .connection
            .prepare(
                "SELECT m.fingerprint, m.legacy_fingerprint
                 FROM history h JOIN messages m
                   ON m.session_key = h.session_key AND m.reference = h.reference
                 WHERE h.session_key = ?1 AND h.position >= ?2 ORDER BY h.position",
            )
            .context("prepare history prefix query")?;
        let mut rows = statement
            .query(params![key, start_position as i64])
            .context("query context history prefix")?;
        let mut divergence = 0;
        let mut incoming = incoming.iter();
        while let Some(row) = rows.next().context("read context history prefix row")? {
            let Some(next) = incoming.next() else { break };
            let archived = row
                .get_ref(0)
                .context("read context history fingerprint")?
                .as_str()
                .context("context history fingerprint is not text")?;
            if archived != fingerprint(next)? {
                // Expiry alone does not change comparison semantics. Only old
                // digests that could not be rehashed during migration qualify.
                if !row
                    .get::<_, bool>(1)
                    .context("read legacy fingerprint flag")?
                {
                    break;
                }
                // Reconstruct only the optional stamps removed by v4. Verify
                // each candidate against the saved digest, never by position.
                let mut candidate = serde_json::to_value(FingerprintValue(next))?;
                let Some(fields) = candidate.as_object_mut() else {
                    break;
                };
                let passthrough = "internal_chat_message_metadata_passthrough";
                let turn = next[passthrough]["turn_id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && !fields.contains_key("metadata"));
                let reasoning = next["type"] == "reasoning" && !fields.contains_key("content");
                let mut matched = false;
                // v3 projected tool results. v2 kept the original passthrough.
                'formats: for wire in [false, true] {
                    if wire {
                        let Some(raw) = next.get(passthrough) else {
                            break;
                        };
                        fields.insert(passthrough.into(), raw.clone());
                    }
                    for (echo, array) in
                        [(false, false), (false, true), (true, false), (true, true)]
                    {
                        if (echo && turn.is_none()) || (array && !reasoning) {
                            continue;
                        }
                        if echo {
                            fields.insert("metadata".into(), json!({"turn_id":turn}));
                        }
                        if array {
                            fields.insert("content".into(), json!([]));
                        }
                        if archived == fingerprint_digest(&serde_json::to_string(&fields)?) {
                            matched = true;
                            break 'formats;
                        }
                        if echo {
                            fields.remove("metadata");
                        }
                        if array {
                            fields.remove("content");
                        }
                    }
                }
                if !matched {
                    break;
                }
            }
            divergence += 1;
        }
        Ok((history_len, divergence))
    }

    pub fn message_json(&self, key: &str, reference: &str) -> Result<Option<String>> {
        let record: Option<(StoredBody, Option<i64>)> = self
            .connection
            .prepare_cached(
                "SELECT item_json, body_codec, body_bytes, body_checksum, expired_at FROM messages
             WHERE session_key = ?1 AND reference = ?2",
            )?
            .query_row(params![key, reference], |row| {
                Ok((stored_body(row, 0)?, row.get(4)?))
            })
            .optional()
            .context("read archived message")?;
        let Some((stored, expired_at)) = record else {
            return Ok(None);
        };
        if expired_at.is_some() || matches!(&stored.0, SqlValue::Text(raw) if raw.is_empty()) {
            bail!("original {reference} expired from the context archive");
        }
        Ok(Some(body::decode(
            stored.0,
            stored.1,
            stored.2,
            stored.3.as_deref(),
        )?))
    }

    pub(crate) fn expired_message_count(&self, key: &str) -> Result<u64> {
        let count: i64 = self
            .connection
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_key = ?1 AND expired_at IS NOT NULL",
                [key],
                |row| row.get(0),
            )
            .context("count expired context archive bodies")?;
        u64::try_from(count).context("expired context body count")
    }

    pub(crate) fn expired_direct_refs<'a>(
        &self,
        key: &str,
        refs: impl IntoIterator<Item = (SegmentKind, &'a str)>,
    ) -> Result<Vec<String>> {
        let mut expired = Vec::new();
        let mut statement = self
            .connection
            .prepare_cached(
                "SELECT length(item_json), expired_at FROM messages
                 WHERE session_key = ?1 AND reference = ?2",
            )
            .context("check direct reference expiration")?;
        for (kind, reference) in refs {
            if kind != SegmentKind::Message {
                continue;
            }
            let exists: Option<(i64, Option<i64>)> = statement
                .query_row(params![key, reference], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()
                .context("check direct reference expiration")?;
            if exists.is_none_or(|(length, expired_at)| expired_at.is_some() || length == 0) {
                expired.push(reference.to_owned());
            }
        }
        Ok(expired)
    }

    pub(super) fn session_preview(&self, key: &str) -> Result<Option<String>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT item_json, body_codec, body_bytes, body_checksum FROM messages
             WHERE session_key = ?1 AND expired_at IS NULL
             AND item_json <> '' AND (body_kind = 'user' OR body_kind IS NULL) ORDER BY reference",
        )?;
        let mut rows = statement.query([key])?;
        while let Some(row) = rows.next()? {
            let stored = stored_body(row, 0)?;
            let raw = body::decode(stored.0, stored.1, stored.2, stored.3.as_deref())?;
            let item = serde_json::from_str(&raw).context("decode session preview message")?;
            if let Some(preview) = crate::clients::session_titles::request_preview(&item) {
                return Ok(Some(preview));
            }
        }
        Ok(None)
    }

    /// Aligns stored history with the client-sent items.
    ///
    /// Returns the session row and the token count when every item was
    /// freshly encoded. A retained fingerprint prefix can differ in metadata.
    /// A mismatch, a shorter input or an edited item opens a revision
    /// and keeps the superseded originals archived.
    ///
    /// Only items after the divergence point are fingerprinted twice and
    /// encoded, so an unchanged prefix never exists as owned strings.
    /// Unlike `sync_history_from`, this can supply the entire rendered input.
    pub fn sync_history(
        &mut self,
        key: &str,
        items: &[Value],
        fingerprint: impl Fn(&Value) -> Result<String>,
    ) -> Result<(SessionRow, Option<u64>)> {
        let mut session = self.ensure_session(key)?;
        let (_, divergence) = self.history_prefix(key, items, &fingerprint, 0)?;
        let history = self.history(key)?;
        let kept: Vec<SegmentRow> = self
            .segments(key, session.revision)?
            .into_iter()
            .filter(|segment| segment.end_position < divergence as i64)
            .collect();
        let mut coverage = kept.iter().peekable();
        // A fork inside a block invalidates its summary, not its unchanged
        // prefix. This also recovers holes left by older gateway versions.
        let uncovered: Vec<&HistoryEntry> = history
            .iter()
            .take(divergence)
            .filter(|entry| {
                while coverage
                    .peek()
                    .is_some_and(|segment| segment.end_position < entry.position)
                {
                    coverage.next();
                }
                coverage
                    .peek()
                    .is_none_or(|segment| segment.position > entry.position)
            })
            .collect();
        let changed = divergence < history.len() || !uncovered.is_empty();
        let transaction = self
            .connection
            .transaction()
            .context("begin history synchronization")?;
        let mut compressor = None;
        // A fork through a block exposes part of its raw prefix. Restore only
        // visible originals from the fingerprint-verified full replay; leave
        // bodies still covered by summaries expired. This also repairs views
        // left incomplete by older versions, even without a new divergence.
        for (position, reference) in kept
            .iter()
            .filter(|segment| segment.kind == SegmentKind::Message)
            .map(|segment| (segment.position, segment.reference.as_str()))
            .chain(
                uncovered
                    .iter()
                    .map(|entry| (entry.position, entry.reference.as_str())),
            )
        {
            let expired: bool = transaction
                .prepare_cached(
                    "SELECT expired_at IS NOT NULL OR item_json = '' FROM messages
                     WHERE session_key = ?1 AND reference = ?2",
                )?
                .query_row(params![key, reference], |row| row.get(0))
                .context("check replayed visible original")?;
            if !expired {
                continue;
            }
            let item = &items[position as usize];
            let encoded = serde_json::to_string(item)?;
            let token_estimate = estimate_raw_json_tokens(&encoded);
            let stored = body::encode(encoded, false, &mut compressor)?;
            transaction
                .execute(
                    "UPDATE messages SET item_json = ?3, expired_at = NULL, body_codec = ?4,
                        body_bytes = ?5, body_checksum = ?6, body_kind = ?7, body_tool = ?8,
                        token_estimate = ?9, fingerprint = ?10, legacy_fingerprint = 0
                 WHERE session_key = ?1 AND reference = ?2
                   AND (expired_at IS NOT NULL OR item_json = '')",
                    params![
                        key,
                        reference,
                        stored.payload,
                        stored.codec,
                        stored.bytes,
                        stored.checksum.as_ref(),
                        item.get("role")
                            .or_else(|| item.get("type"))
                            .and_then(Value::as_str),
                        item.get("name").and_then(Value::as_str),
                        token_estimate,
                        fingerprint(item)?
                    ],
                )
                .context("restore replayed visible original")?;
        }
        if changed {
            let next_revision = session.revision + 1;
            transaction
                .execute("DELETE FROM segments WHERE session_key = ?1", params![key])
                .context("clear segments for fork")?;
            for segment in &kept {
                insert_segment(&transaction, key, next_revision, segment)?;
            }
            for entry in &uncovered {
                insert_segment(
                    &transaction,
                    key,
                    next_revision,
                    &SegmentRow {
                        position: entry.position,
                        end_position: entry.position,
                        kind: SegmentKind::Message,
                        reference: entry.reference.clone(),
                    },
                )?;
            }
            transaction
                .execute(
                    "DELETE FROM history WHERE session_key = ?1 AND position >= ?2",
                    params![key, divergence as i64],
                )
                .context("trim history at fork")?;
            transaction
                .execute(
                    "UPDATE sessions SET revision = ?2, updated_at = ?3 WHERE session_key = ?1",
                    params![key, next_revision, unix_now()],
                )
                .context("bump session revision")?;
            transaction
                .execute("DELETE FROM nudge_state WHERE session_key = ?1", [key])
                .context("reset context nudge at history fork")?;
            session.revision = next_revision;
        }
        let mut next_ref = session.next_ref;
        let mut written_tokens = 0u64;
        for (index, item) in items.iter().enumerate().skip(divergence) {
            let reference = format!("m{next_ref:06}");
            let encoded = serde_json::to_string(item).context("encode history item")?;
            let token_estimate = estimate_raw_json_tokens(&encoded);
            written_tokens = written_tokens.saturating_add(token_estimate);
            let stored = body::encode(encoded, false, &mut compressor)?;
            transaction
                .prepare_cached(
                    "INSERT INTO messages (session_key, reference, fingerprint, item_json, created_at,
                        body_codec, body_bytes, body_checksum, body_kind, body_tool, token_estimate)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                )?
                .execute(params![key, reference, fingerprint(item)?, stored.payload, unix_now(), stored.codec,
                        stored.bytes, stored.checksum.as_ref(), item.get("role").or_else(|| item.get("type")).and_then(Value::as_str),
                        item.get("name").and_then(Value::as_str), token_estimate],
                )
                .context("append archived message")?;
            transaction
                .prepare_cached(
                    "INSERT INTO history (session_key, position, reference) VALUES (?1, ?2, ?3)",
                )?
                .execute(params![key, index as i64, reference])
                .context("append history entry")?;
            insert_segment(
                &transaction,
                key,
                session.revision,
                &SegmentRow {
                    position: index as i64,
                    end_position: index as i64,
                    kind: SegmentKind::Message,
                    reference: reference.clone(),
                },
            )?;
            next_ref += 1;
        }
        transaction
            .execute(
                "UPDATE sessions SET next_ref = ?2, updated_at = ?3, view_stats_valid = 0,
                     view_stats_gen = view_stats_gen + 1,
                     preview_resolved = CASE WHEN preview IS NULL THEN 0 ELSE preview_resolved END
                 WHERE session_key = ?1",
                params![key, next_ref as i64, unix_now()],
            )
            .context("update session reference counter")?;
        transaction
            .commit()
            .context("commit history synchronization")?;
        if !uncovered.is_empty() {
            tracing::info!(
                session = key,
                restored_messages = uncovered.len(),
                "restored uncovered archived messages to the context view"
            );
        }
        session.next_ref = next_ref;
        Ok((session, (divergence == 0).then_some(written_tokens)))
    }

    pub(super) fn has_block_at_or_after(&self, key: &str, position: usize) -> Result<bool> {
        self.connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM segments s JOIN sessions t
                 ON s.session_key = t.session_key AND s.revision = t.revision
                 WHERE s.session_key = ?1 AND s.kind = 'block' AND s.end_position >= ?2)",
                params![key, position as i64],
                |row| row.get(0),
            )
            .context("check context blocks at divergence")
    }

    pub fn segments(&self, key: &str, revision: i64) -> Result<Vec<SegmentRow>> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT position, end_position, kind, reference FROM segments
                 WHERE session_key = ?1 AND revision = ?2 ORDER BY position",
            )
            .context("prepare segment query")?;
        let rows = statement
            .query_map(params![key, revision], |row| {
                let kind: String = row.get(2)?;
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    kind,
                    row.get::<_, String>(3)?,
                ))
            })
            .context("query segments")?;
        let mut segments = Vec::new();
        for row in rows {
            let (position, end_position, kind, reference) = row.context("read segment row")?;
            let kind = SegmentKind::parse(&kind)
                .with_context(|| format!("unknown stored segment kind {kind}"))?;
            segments.push(SegmentRow {
                position,
                end_position,
                kind,
                reference,
            });
        }
        Ok(segments)
    }
    pub fn block(&self, key: &str, block_id: &str) -> Result<Option<BlockRow>> {
        self.connection
            .query_row(
                "SELECT block_id, tier, topic, summary, direct_refs, full_refs
                 FROM blocks WHERE session_key = ?1 AND block_id = ?2",
                params![key, block_id],
                |row| {
                    let tier_value: u8 = row.get(1)?;
                    let direct: String = row.get(4)?;
                    let full: String = row.get(5)?;
                    Ok((
                        row.get::<_, String>(0)?,
                        tier_value,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        direct,
                        full,
                    ))
                },
            )
            .optional()
            .context("read context block")?
            .map(|row| {
                let (id, tier_value, topic, summary, direct, full) = row;
                let tier = Tier::from_u8(tier_value)
                    .with_context(|| format!("unknown stored tier {tier_value}"))?;
                let direct_refs: Vec<DirectRef> =
                    serde_json::from_str(&direct).context("decode block direct references")?;
                let full_refs: Vec<String> =
                    serde_json::from_str(&full).context("decode block full references")?;
                Ok(BlockRow {
                    id,
                    tier,
                    topic,
                    summary,
                    direct_refs,
                    full_refs,
                })
            })
            .transpose()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_compression(
        &mut self,
        key: &str,
        expected_revision: i64,
        covered: &[SegmentRow],
        tier: Tier,
        topic: &str,
        summary: &str,
        direct_refs: &[DirectRef],
        full_refs: &[String],
        covered_tokens: u64,
        replacement_tokens: u64,
    ) -> Result<(String, i64)> {
        if covered.is_empty() {
            bail!("compression cover is empty");
        }
        for pair in covered.windows(2) {
            if pair[0].end_position + 1 != pair[1].position {
                bail!("compression cover is not contiguous");
            }
        }
        let current = self.segments(key, expected_revision)?;
        for segment in covered {
            let present = current.iter().any(|candidate| {
                candidate.position == segment.position
                    && candidate.end_position == segment.end_position
                    && candidate.reference == segment.reference
            });
            if !present {
                bail!("compression cover does not match the current view");
            }
        }
        let start = covered[0].position;
        let end = covered
            .last()
            .map(|segment| segment.end_position)
            .context("compression cover has no end")?;
        let session = self.ensure_session(key)?;
        if session.revision != expected_revision {
            bail!("context revision changed while compressing");
        }
        let block_id = format!("b{}", session.next_block);
        let new_revision = expected_revision + 1;
        let transaction = self.connection.transaction().context("begin compression")?;
        transaction
            .execute(
                "INSERT INTO blocks (session_key, block_id, tier, topic, summary, direct_refs,
                                     full_refs, start_position, end_position, superseded_by,
                                     covered_tokens, replacement_tokens, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10, ?11, ?12)",
                params![
                    key,
                    block_id,
                    tier.as_u8(),
                    topic,
                    summary,
                    serde_json::to_string(direct_refs).context("encode block direct references")?,
                    serde_json::to_string(full_refs).context("encode block full references")?,
                    start,
                    end,
                    covered_tokens as i64,
                    replacement_tokens as i64,
                    unix_now()
                ],
            )
            .context("insert context block")?;
        for reference in direct_refs {
            if reference.kind == SegmentKind::Block {
                transaction
                    .execute(
                        "UPDATE blocks SET superseded_by = ?3
                         WHERE session_key = ?1 AND block_id = ?2",
                        params![key, reference.reference, block_id],
                    )
                    .context("mark superseded block")?;
            }
        }
        for segment in current
            .iter()
            .filter(|segment| segment.position < start || segment.end_position > end)
        {
            insert_segment(&transaction, key, new_revision, segment)?;
        }
        insert_segment(
            &transaction,
            key,
            new_revision,
            &SegmentRow {
                position: start,
                end_position: end,
                kind: SegmentKind::Block,
                reference: block_id.clone(),
            },
        )?;
        transaction
            .execute(
                "DELETE FROM segments WHERE session_key = ?1 AND revision = ?2",
                params![key, expected_revision],
            )
            .context("retire old segments")?;
        transaction
            .execute(
                "UPDATE sessions SET revision = ?2, next_block = next_block + 1, updated_at = ?3,
                     view_stats_valid = 0, view_stats_gen = view_stats_gen + 1
                 WHERE session_key = ?1",
                params![key, new_revision, unix_now()],
            )
            .context("advance session revision")?;
        transaction
            .execute("DELETE FROM nudge_state WHERE session_key = ?1", [key])
            .context("reset context nudge after compression")?;
        transaction.commit().context("commit compression")?;
        Ok((block_id, new_revision))
    }

    pub fn restore_block(
        &mut self,
        key: &str,
        expected_revision: i64,
        block_id: &str,
    ) -> Result<i64> {
        let block = self
            .block(key, block_id)?
            .with_context(|| format!("context block {block_id} does not exist"))?;
        let current = self.segments(key, expected_revision)?;
        let target = current
            .iter()
            .find(|segment| segment.kind == SegmentKind::Block && segment.reference == block_id)
            .with_context(|| format!("context block {block_id} is not in the current view"))?
            .clone();
        let expired = self.expired_direct_refs(
            key,
            block
                .direct_refs
                .iter()
                .map(|r| (r.kind, r.reference.as_str())),
        )?;
        if !expired.is_empty() {
            bail!(
                "cannot restore context block {block_id}: original messages expired ({})",
                expired.join(", ")
            );
        }
        let new_revision = expected_revision + 1;
        let transaction = self.connection.transaction().context("begin restore")?;
        for segment in current
            .iter()
            .filter(|segment| segment.position != target.position)
        {
            insert_segment(&transaction, key, new_revision, segment)?;
        }
        for reference in &block.direct_refs {
            insert_segment(
                &transaction,
                key,
                new_revision,
                &SegmentRow {
                    position: reference.position,
                    end_position: reference.end_position,
                    kind: reference.kind,
                    reference: reference.reference.clone(),
                },
            )?;
        }
        transaction
            .execute(
                "DELETE FROM segments WHERE session_key = ?1 AND revision = ?2",
                params![key, expected_revision],
            )
            .context("retire old segments on restore")?;
        transaction
            .execute(
                "UPDATE sessions SET revision = ?2, updated_at = ?3, view_stats_valid = 0,
                     view_stats_gen = view_stats_gen + 1 WHERE session_key = ?1",
                params![key, new_revision, unix_now()],
            )
            .context("advance session revision on restore")?;
        transaction.commit().context("commit restore")?;
        Ok(new_revision)
    }

    pub fn search(&self, key: &str, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let pattern = format!("%{}%", query.replace('%', ""));
        let mut hits = Vec::new();
        let mut statement = self
            .connection
            .prepare(
                "SELECT block_id, tier, topic, summary FROM blocks
                 WHERE session_key = ?1 AND (topic LIKE ?2 OR summary LIKE ?2)
                 ORDER BY created_at DESC LIMIT ?3",
            )
            .context("prepare block search")?;
        let rows = statement
            .query_map(params![key, pattern, limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u8>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .context("search blocks")?;
        for row in rows {
            let (reference, tier, topic, summary) = row.context("read block search hit")?;
            hits.push(SearchHit {
                kind: format!("t{tier}_block"),
                reference,
                title: topic,
                snippet: snippet(&summary),
            });
        }
        let mut statement = self.connection.prepare(
            "SELECT reference FROM messages WHERE session_key = ?1 AND expired_at IS NULL
             AND item_json <> '' ORDER BY created_at DESC, rowid DESC",
        )?;
        let mut rows = statement.query([key])?;
        let needle = query.as_bytes();
        while hits.len() < limit {
            let Some(row) = rows.next()? else {
                break;
            };
            let reference: String = row.get(0)?;
            let item = self
                .message_json(key, &reference)?
                .context("search original missing")?;
            let item_bytes = item.as_bytes();
            let matches = needle.is_empty()
                || (needle.len() <= item_bytes.len()
                    && item_bytes
                        .windows(needle.len())
                        .any(|window| window.eq_ignore_ascii_case(needle)));
            if matches {
                hits.push(SearchHit {
                    kind: "message".to_owned(),
                    reference,
                    title: String::new(),
                    snippet: snippet(&item),
                });
            }
        }
        hits.truncate(limit);
        Ok(hits)
    }

    pub fn tier_counts(
        &self,
        key: &str,
        revision: i64,
    ) -> Result<(super::types::TierCounts, u64, u64)> {
        let mut counts = super::types::TierCounts::default();
        for segment in self.segments(key, revision)? {
            match segment.kind {
                SegmentKind::Message => counts.messages += 1,
                SegmentKind::Block => {
                    if let Some(block) = self.block(key, &segment.reference)? {
                        match block.tier {
                            Tier::One => counts.t1_blocks += 1,
                            Tier::Two => counts.t2_blocks += 1,
                            Tier::Three => counts.t3_blocks += 1,
                        }
                    }
                }
            }
        }
        let (archive_messages, archive_bytes) = self
            .connection
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN body_bytes > 0 AND expired_at IS NULL AND item_json <> ''
                    THEN body_bytes ELSE length(CAST(item_json AS BLOB)) END), 0) FROM messages WHERE session_key = ?1",
                params![key],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
            )
            .context("count archived messages")?;
        Ok((counts, archive_messages, archive_bytes))
    }

    pub fn record_turn(&mut self, key: &str, sample: TurnSample) -> Result<()> {
        self.ensure_session(key)?;
        self.connection
            .execute(
                "INSERT INTO turns (session_key, at_ms, input_tokens, cached_tokens, output_tokens, cache_metrics_available, codex_thread_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    key,
                    sample.at_ms,
                    sample.input_tokens as i64,
                    sample.cached_tokens as i64,
                    sample.output_tokens as i64,
                    sample.cache_metrics_available,
                    sample.codex_thread_id
                ],
            )
            .context("record context turn usage")?;
        Ok(())
    }

    /// Per-session compression and cache aggregates for the console page. View
    /// sizes stay out of this query because only the engine can render a view.
    pub fn session_usage(
        &self,
        limit: i64,
        before: Option<&(i64, String)>,
    ) -> Result<Vec<SessionUsage>> {
        let query = if limit > 0 {
            let filter = if before.is_some() {
                "WHERE (s.updated_at, s.session_key) < (?2, ?3)"
            } else {
                ""
            };
            format!(
                "WITH page_sessions AS (
                     SELECT s.session_key, s.revision, s.updated_at
                     FROM sessions s {filter}
                     ORDER BY s.updated_at DESC, s.session_key DESC
                     LIMIT ?1
                 ),
                 h_agg AS (
                     SELECT session_key, COUNT(*) AS messages
                     FROM history
                     WHERE session_key IN (SELECT session_key FROM page_sessions)
                     GROUP BY session_key
                 ),
                 b_agg AS (
                     SELECT session_key,
                            COUNT(*) AS compressions,
                            COALESCE(SUM(CASE WHEN superseded_by IS NULL
                                THEN covered_tokens - replacement_tokens ELSE 0 END), 0) AS saved_tokens
                     FROM blocks
                     WHERE session_key IN (SELECT session_key FROM page_sessions)
                     GROUP BY session_key
                 ),
                 t_agg AS (
                     SELECT session_key,
                            COUNT(*) AS turns,
                            COALESCE(SUM(input_tokens), 0) AS input_tokens,
                            COALESCE(SUM(cached_tokens), 0) AS cached_tokens,
                            COALESCE(SUM(output_tokens), 0) AS output_tokens,
                            COALESCE(SUM(CASE WHEN cache_metrics_available = 1 THEN input_tokens ELSE 0 END), 0) AS obs_in,
                            COALESCE(SUM(CASE WHEN cache_metrics_available = 1 THEN cached_tokens ELSE 0 END), 0) AS obs_cached,
                            MIN(codex_thread_id) AS codex_thread_id
                     FROM turns
                     WHERE session_key IN (SELECT session_key FROM page_sessions)
                     GROUP BY session_key
                 )
                 SELECT p.session_key, p.revision, p.updated_at,
                        COALESCE(h.messages, 0),
                        COALESCE(b.compressions, 0),
                        COALESCE(b.saved_tokens, 0),
                        COALESCE(t.turns, 0),
                        COALESCE(t.input_tokens, 0),
                        COALESCE(t.cached_tokens, 0),
                        COALESCE(t.output_tokens, 0),
                        COALESCE(t.obs_in, 0),
                        COALESCE(t.obs_cached, 0),
                        t.codex_thread_id
                 FROM page_sessions p
                 LEFT JOIN h_agg h ON h.session_key = p.session_key
                 LEFT JOIN b_agg b ON b.session_key = p.session_key
                 LEFT JOIN t_agg t ON t.session_key = p.session_key
                 ORDER BY p.updated_at DESC, p.session_key DESC"
            )
        } else {
            let filter = if before.is_some() {
                "WHERE (s.updated_at, s.session_key) < (?2, ?3)"
            } else {
                ""
            };
            format!(
                "WITH h_agg AS (
                     SELECT session_key, COUNT(*) AS messages FROM history GROUP BY session_key
                 ),
                 b_agg AS (
                     SELECT session_key,
                            COUNT(*) AS compressions,
                            COALESCE(SUM(CASE WHEN superseded_by IS NULL
                                THEN covered_tokens - replacement_tokens ELSE 0 END), 0) AS saved_tokens
                     FROM blocks GROUP BY session_key
                 ),
                 t_agg AS (
                     SELECT session_key,
                            COUNT(*) AS turns,
                            COALESCE(SUM(input_tokens), 0) AS input_tokens,
                            COALESCE(SUM(cached_tokens), 0) AS cached_tokens,
                            COALESCE(SUM(output_tokens), 0) AS output_tokens,
                            COALESCE(SUM(CASE WHEN cache_metrics_available = 1 THEN input_tokens ELSE 0 END), 0) AS obs_in,
                            COALESCE(SUM(CASE WHEN cache_metrics_available = 1 THEN cached_tokens ELSE 0 END), 0) AS obs_cached,
                            MIN(codex_thread_id) AS codex_thread_id
                     FROM turns GROUP BY session_key
                 )
                 SELECT s.session_key, s.revision, s.updated_at,
                        COALESCE(h.messages, 0),
                        COALESCE(b.compressions, 0),
                        COALESCE(b.saved_tokens, 0),
                        COALESCE(t.turns, 0),
                        COALESCE(t.input_tokens, 0),
                        COALESCE(t.cached_tokens, 0),
                        COALESCE(t.output_tokens, 0),
                        COALESCE(t.obs_in, 0),
                        COALESCE(t.obs_cached, 0),
                        t.codex_thread_id
                 FROM sessions s
                 LEFT JOIN h_agg h ON h.session_key = s.session_key
                 LEFT JOIN b_agg b ON b.session_key = s.session_key
                 LEFT JOIN t_agg t ON t.session_key = s.session_key
                 {filter}
                 ORDER BY s.updated_at DESC, s.session_key DESC LIMIT ?1"
            )
        };
        let mut statement = self
            .connection
            .prepare(&query)
            .context("prepare session usage")?;
        let mut bindings: Vec<&dyn rusqlite::ToSql> = vec![&limit];
        if let Some((updated_at, session)) = before {
            bindings.extend([updated_at as &dyn rusqlite::ToSql, session]);
        }
        let rows = statement
            .query_map(bindings.as_slice(), |row| {
                Ok(SessionUsage {
                    session: row.get(0)?,
                    codex_thread_id: row.get(12)?,
                    revision: row.get(1)?,
                    updated_at: row.get(2)?,
                    messages: row.get::<_, i64>(3)?.max(0) as u64,
                    compressions: row.get::<_, i64>(4)?.max(0) as u64,
                    saved_tokens: row.get::<_, i64>(5)?.max(0) as u64,
                    cache: CacheStats {
                        turns: row.get::<_, i64>(6)?.max(0) as u64,
                        input_tokens: row.get::<_, i64>(7)?.max(0) as u64,
                        cached_tokens: row.get::<_, i64>(8)?.max(0) as u64,
                        output_tokens: row.get::<_, i64>(9)?.max(0) as u64,
                        hit_percent: None,
                        observed_input_tokens: row.get::<_, i64>(10)?.max(0) as u64,
                        observed_cached_tokens: row.get::<_, i64>(11)?.max(0) as u64,
                    },
                })
            })
            .context("read session usage")?;
        let mut usage = Vec::new();
        for row in rows {
            let mut row = row.context("read session usage row")?;
            row.cache.hit_percent = cache_hit_percent(
                row.cache.observed_cached_tokens,
                row.cache.observed_input_tokens,
            );
            usage.push(row);
        }
        Ok(usage)
    }

    pub(super) fn session_view_stats(
        &self,
        sessions: &[(&str, i64)],
        base_view_tokens: u64,
    ) -> Result<HashMap<String, SessionViewStats>> {
        if sessions.is_empty() {
            return Ok(HashMap::new());
        }
        let (mut stats_map, uncached) = self.load_cached_view_stats(sessions, base_view_tokens)?;
        if uncached.is_empty() {
            return Ok(stats_map);
        }
        let mut missing_estimates: Vec<(String, String)> = Vec::new();
        if uncached.len() > 200 {
            let mut statement = self.connection.prepare(
                "SELECT seg.session_key, seg.kind, seg.reference,
                        CASE
                            WHEN m.reference IS NULL OR m.expired_at IS NOT NULL THEN 1
                            WHEN m.body_bytes > 0 THEN 0
                            WHEN length(m.item_json) = 0 THEN 1
                            ELSE 0
                        END AS is_expired,
                        m.token_estimate,
                        b.tier, b.topic, b.summary, b.direct_refs
                 FROM sessions s
                 JOIN segments seg
                   ON seg.session_key = s.session_key AND seg.revision = s.revision
                 LEFT JOIN messages m
                   ON seg.kind = 'message' AND m.session_key = seg.session_key AND m.reference = seg.reference
                 LEFT JOIN blocks b
                   ON seg.kind = 'block' AND b.session_key = seg.session_key AND b.block_id = seg.reference
                 WHERE s.view_stats_valid = 0",
            )?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let session_key: String = row.get(0)?;
                let Some(entry) = stats_map.get_mut(&session_key) else {
                    continue;
                };
                accumulate_segment_stat(row, &session_key, entry, &mut missing_estimates)?;
            }
        } else {
            let mut statement = self.connection.prepare_cached(
                "SELECT seg.session_key, seg.kind, seg.reference,
                        CASE
                            WHEN m.reference IS NULL OR m.expired_at IS NOT NULL THEN 1
                            WHEN m.body_bytes > 0 THEN 0
                            WHEN length(m.item_json) = 0 THEN 1
                            ELSE 0
                        END AS is_expired,
                        m.token_estimate,
                        b.tier, b.topic, b.summary, b.direct_refs
                 FROM segments seg
                 LEFT JOIN messages m
                   ON seg.kind = 'message' AND m.session_key = seg.session_key AND m.reference = seg.reference
                 LEFT JOIN blocks b
                   ON seg.kind = 'block' AND b.session_key = seg.session_key AND b.block_id = seg.reference
                 WHERE seg.session_key = ?1 AND seg.revision = ?2",
            )?;
            for &(session_key, revision, _) in &uncached {
                let Some(entry) = stats_map.get_mut(session_key) else {
                    continue;
                };
                let mut rows = statement.query(params![session_key, revision])?;
                while let Some(row) = rows.next()? {
                    accumulate_segment_stat(row, session_key, entry, &mut missing_estimates)?;
                }
            }
        }
        if !missing_estimates.is_empty() {
            self.backfill_token_estimates(&missing_estimates, &mut stats_map)?;
        }
        self.persist_cached_view_stats(&uncached, &stats_map, base_view_tokens);
        Ok(stats_map)
    }

    fn load_cached_view_stats<'a>(
        &self,
        sessions: &[(&'a str, i64)],
        base_view_tokens: u64,
    ) -> Result<CachedViewStats<'a>> {
        let mut stats_map: HashMap<String, SessionViewStats> =
            HashMap::with_capacity(sessions.len());
        let mut uncached: Vec<(&'a str, i64, i64)> = Vec::new();
        if sessions.len() > 200 {
            let wanted: HashMap<&str, i64> = sessions.iter().copied().collect();
            let mut statement = self.connection.prepare(
                "SELECT session_key, view_stats_valid, view_stats_gen, cached_view_tokens,
                        cached_expired_messages, cached_tier_messages,
                        cached_tier_t1, cached_tier_t2, cached_tier_t3
                 FROM sessions",
            )?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let Some((&session_key, &revision)) = wanted.get_key_value(key.as_str()) else {
                    continue;
                };
                let valid: i64 = row.get(1)?;
                let generation: i64 = row.get(2)?;
                if valid != 0 {
                    stats_map.insert(key, cached_view_stats_from_row(row, 3, base_view_tokens)?);
                } else {
                    stats_map.insert(key, empty_view_stats(base_view_tokens));
                    uncached.push((session_key, revision, generation));
                }
            }
        } else {
            let mut statement = self.connection.prepare_cached(
                "SELECT view_stats_valid, view_stats_gen, cached_view_tokens,
                        cached_expired_messages, cached_tier_messages,
                        cached_tier_t1, cached_tier_t2, cached_tier_t3
                 FROM sessions WHERE session_key = ?1",
            )?;
            for &(session_key, revision) in sessions {
                let cached = statement
                    .query_row([session_key], |row| {
                        let valid: i64 = row.get(0)?;
                        let generation: i64 = row.get(1)?;
                        Ok((
                            valid != 0,
                            generation,
                            cached_view_stats_from_row(row, 2, base_view_tokens)?,
                        ))
                    })
                    .optional()?;
                match cached {
                    Some((true, _, stats)) => {
                        stats_map.insert(session_key.to_owned(), stats);
                    }
                    Some((false, generation, _)) => {
                        stats_map
                            .insert(session_key.to_owned(), empty_view_stats(base_view_tokens));
                        uncached.push((session_key, revision, generation));
                    }
                    None => {
                        stats_map
                            .insert(session_key.to_owned(), empty_view_stats(base_view_tokens));
                        uncached.push((session_key, revision, 0));
                    }
                }
            }
        }
        Ok((stats_map, uncached))
    }

    fn persist_cached_view_stats(
        &self,
        uncached: &[(&str, i64, i64)],
        stats_map: &HashMap<String, SessionViewStats>,
        base_view_tokens: u64,
    ) {
        if uncached.is_empty() {
            return;
        }
        if let Ok(tx) = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
        {
            let write_result = (|| -> rusqlite::Result<()> {
                let mut update = tx.prepare_cached(
                    "UPDATE sessions SET
                         view_stats_valid = 1,
                         cached_view_tokens = ?2,
                         cached_expired_messages = ?3,
                         cached_tier_messages = ?4,
                         cached_tier_t1 = ?5,
                         cached_tier_t2 = ?6,
                         cached_tier_t3 = ?7
                     WHERE session_key = ?1 AND revision = ?8 AND view_stats_gen = ?9",
                )?;
                for &(session_key, revision, generation) in uncached {
                    let Some(stats) = stats_map.get(session_key) else {
                        continue;
                    };
                    let body_tokens = stats.view_tokens.saturating_sub(base_view_tokens) as i64;
                    update.execute(params![
                        session_key,
                        body_tokens,
                        stats.expired_messages as i64,
                        stats.tiers.messages as i64,
                        stats.tiers.t1_blocks as i64,
                        stats.tiers.t2_blocks as i64,
                        stats.tiers.t3_blocks as i64,
                        revision,
                        generation,
                    ])?;
                }
                Ok(())
            })();
            if write_result.is_ok() {
                let _ = tx.commit();
            }
        }
    }

    fn backfill_token_estimates(
        &self,
        missing: &[(String, String)],
        stats_map: &mut HashMap<String, SessionViewStats>,
    ) -> Result<()> {
        let mut read = self.connection.prepare_cached(
            "SELECT item_json, body_codec, body_bytes, body_checksum FROM messages
             WHERE session_key = ?1 AND reference = ?2",
        )?;
        let mut updates: Vec<(&str, &str, i64)> = Vec::with_capacity(missing.len());
        for (session_key, reference) in missing {
            let record: Option<StoredBody> = read
                .query_row(params![session_key, reference], |row| stored_body(row, 0))
                .optional()
                .context("read message body for token estimate backfill")?;
            let Some(stored) = record else {
                continue;
            };
            let raw = body::decode(stored.0, stored.1, stored.2, stored.3.as_deref())?;
            let tokens = estimate_raw_json_tokens(&raw);
            if let Some(entry) = stats_map.get_mut(session_key) {
                entry.view_tokens = entry.view_tokens.saturating_add(tokens);
            }
            updates.push((session_key.as_str(), reference.as_str(), tokens as i64));
        }
        drop(read);
        if updates.is_empty() {
            return Ok(());
        }
        if let Ok(tx) = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
        {
            let write_result = (|| -> rusqlite::Result<()> {
                let mut update = tx.prepare_cached(
                    "UPDATE messages SET token_estimate = ?3
                     WHERE session_key = ?1 AND reference = ?2 AND token_estimate IS NULL",
                )?;
                for (session_key, reference, tokens) in &updates {
                    update.execute(params![session_key, reference, tokens])?;
                }
                Ok(())
            })();
            if write_result.is_ok() {
                let _ = tx.commit();
            }
        }
        Ok(())
    }

    pub(super) fn session_previews_batch(
        &self,
        keys: &[&str],
    ) -> Result<HashMap<String, Option<String>>> {
        let mut previews: HashMap<String, Option<String>> = HashMap::with_capacity(keys.len());
        if keys.is_empty() {
            return Ok(previews);
        }
        let mut unresolved: Vec<String> = Vec::new();
        if keys.len() > 200 {
            let wanted: std::collections::HashSet<&str> = keys.iter().copied().collect();
            let mut statement = self
                .connection
                .prepare("SELECT session_key, preview, preview_resolved FROM sessions")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                if !wanted.contains(key.as_str()) {
                    continue;
                }
                let preview: Option<String> = row.get(1)?;
                let resolved: i64 = row.get(2)?;
                if resolved != 0 {
                    previews.insert(key, preview);
                } else {
                    unresolved.push(key);
                }
            }
        } else {
            let mut statement = self.connection.prepare_cached(
                "SELECT preview, preview_resolved FROM sessions WHERE session_key = ?1",
            )?;
            for key in keys {
                let row: Option<(Option<String>, i64)> = statement
                    .query_row([key], |row| Ok((row.get(0)?, row.get(1)?)))
                    .optional()?;
                if let Some((preview, resolved)) = row {
                    if resolved != 0 {
                        previews.insert((*key).to_owned(), preview);
                    } else {
                        unresolved.push((*key).to_owned());
                    }
                }
            }
        }
        if unresolved.is_empty() {
            return Ok(previews);
        }
        let mut updates: Vec<(String, Option<String>)> = Vec::with_capacity(unresolved.len());
        for key in unresolved {
            let preview = self.session_preview(&key)?;
            previews.insert(key.clone(), preview.clone());
            updates.push((key, preview));
        }
        if let Ok(tx) = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
        {
            let write_result = (|| -> rusqlite::Result<()> {
                let mut update = tx.prepare_cached(
                    "UPDATE sessions SET preview = ?2, preview_resolved = 1 WHERE session_key = ?1",
                )?;
                for (key, preview) in &updates {
                    update.execute(params![key, preview])?;
                }
                Ok(())
            })();
            if write_result.is_ok() {
                let _ = tx.commit();
            }
        }
        Ok(previews)
    }

    pub fn session_summaries(&self) -> Result<Vec<SessionSummary>> {
        let mut statement = self
            .connection
            .prepare(
                "WITH h_agg AS (
                     SELECT session_key, COUNT(*) AS messages FROM history GROUP BY session_key
                 ),
                 b_agg AS (
                     SELECT session_key, COUNT(*) AS blocks FROM blocks GROUP BY session_key
                 )
                 SELECT s.session_key, s.revision, s.updated_at,
                        COALESCE(h.messages, 0),
                        COALESCE(b.blocks, 0)
                 FROM sessions s
                 LEFT JOIN h_agg h ON h.session_key = s.session_key
                 LEFT JOIN b_agg b ON b.session_key = s.session_key
                 ORDER BY s.updated_at DESC",
            )
            .context("prepare session list")?;
        let rows = statement
            .query_map([], |row| {
                Ok(SessionSummary {
                    session: row.get(0)?,
                    revision: row.get(1)?,
                    updated_at: row.get(2)?,
                    messages: row.get::<_, i64>(3)? as u64,
                    blocks: row.get::<_, i64>(4)? as u64,
                })
            })
            .context("list context sessions")?;
        let mut summaries = Vec::new();
        for row in rows {
            summaries.push(row.context("read session summary")?);
        }
        Ok(summaries)
    }

    pub fn export(&self, key: &str, compact: bool) -> Result<Value> {
        let session = self
            .connection
            .query_row(
                "SELECT revision, next_ref, next_block FROM sessions WHERE session_key = ?1",
                params![key],
                |row| {
                    Ok(SessionRow {
                        revision: row.get(0)?,
                        next_ref: row.get::<_, i64>(1)?.max(1) as u64,
                        next_block: row.get::<_, i64>(2)?.max(1) as u64,
                    })
                },
            )
            .optional()
            .context("read session for export")?;
        let Some(session) = session else {
            bail!("context session does not exist");
        };
        let mut items = Vec::new();
        if compact {
            // Project metadata in one query: no N+1 body reads or JSON/body
            // copies in Rust. SQLite still scans the stored JSON for its tags.
            let mut statement = self
                .connection
                .prepare(
                    "SELECT h.position, h.reference, CASE WHEN m.body_bytes > 0 AND m.item_json <> ''
                            AND m.expired_at IS NULL THEN m.body_bytes ELSE length(CAST(m.item_json AS BLOB)) END,
                        CASE WHEN m.expired_at IS NOT NULL OR m.item_json = '' THEN 'expired'
                             ELSE COALESCE(m.body_kind, json_extract(CASE WHEN m.body_codec = 0 THEN NULLIF(m.item_json, '') END, '$.role'),
                                           json_extract(CASE WHEN m.body_codec = 0 THEN NULLIF(m.item_json, '') END, '$.type'), 'other') END,
                        COALESCE(m.body_tool, json_extract(CASE WHEN m.body_codec = 0 THEN NULLIF(m.item_json, '') END, '$.name')),
                        m.expired_at IS NOT NULL OR m.item_json = '',
                        CASE WHEN m.expired_at IS NOT NULL OR m.item_json = '' THEN 'missing'
                             WHEN m.body_codec = 1 THEN 'zstd' ELSE 'plain' END
                 FROM history h JOIN messages m
                   ON m.session_key = h.session_key AND m.reference = h.reference
                 WHERE h.session_key = ?1 ORDER BY h.position",
                )
                .context("prepare compact history export")?;
            let rows = statement
                .query_map(params![key], |row| {
                    Ok(json!({
                        "position": row.get::<_, i64>(0)?,
                        "reference": row.get::<_, String>(1)?,
                        "bytes": row.get::<_, i64>(2)?,
                        "kind": row.get::<_, String>(3)?,
                        "tool": row.get::<_, Option<String>>(4)?,
                        "expired": row.get::<_, bool>(5)?,
                        "storage": row.get::<_, String>(6)?,
                    }))
                })
                .context("export compact history")?;
            for row in rows {
                items.push(row.context("read compact history metadata")?);
            }
        } else {
            for entry in self.history(key)? {
                items.push(json!({
                    "position": entry.position,
                    "reference": entry.reference,
                    "item": self.message_json(key, &entry.reference)?.map(|raw| serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null)),
                }));
            }
        }
        let segments: Vec<Value> = self
            .segments(key, session.revision)?
            .into_iter()
            .map(|segment| {
                json!({
                    "position": segment.position,
                    "end_position": segment.end_position,
                    "kind": segment.kind.as_str(),
                    "reference": segment.reference,
                })
            })
            .collect();
        let mut statement = self
            .connection
            .prepare(
                "SELECT block_id, tier, topic, summary, direct_refs, full_refs,
                        start_position, end_position, superseded_by, created_at
                 FROM blocks WHERE session_key = ?1 ORDER BY created_at",
            )
            .context("prepare block export")?;
        let rows = statement
            .query_map(params![key], |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "tier": row.get::<_, u8>(1)?,
                    "topic": row.get::<_, String>(2)?,
                    "summary": row.get::<_, String>(3)?,
                    "direct_refs": row.get::<_, String>(4)?,
                    "full_refs": row.get::<_, String>(5)?,
                    "start_position": row.get::<_, i64>(6)?,
                    "end_position": row.get::<_, i64>(7)?,
                    "superseded_by": row.get::<_, Option<String>>(8)?,
                    "created_at": row.get::<_, i64>(9)?,
                }))
            })
            .context("export blocks")?;
        let mut blocks = Vec::new();
        for row in rows {
            blocks.push(row.context("read exported block")?);
        }
        let mut document = json!({
            "session": key,
            "revision": session.revision,
            "history": items,
            "segments": segments,
            "blocks": blocks,
        });
        if compact {
            document["compact"] = json!(true);
        }
        Ok(document)
    }
}

type CachedViewStats<'a> = (HashMap<String, SessionViewStats>, Vec<(&'a str, i64, i64)>);

pub(super) struct SessionViewStats {
    pub view_tokens: u64,
    pub tiers: TierCounts,
    pub expired_messages: u64,
}

fn empty_view_stats(base_view_tokens: u64) -> SessionViewStats {
    SessionViewStats {
        view_tokens: base_view_tokens,
        tiers: TierCounts::default(),
        expired_messages: 0,
    }
}

fn cached_view_stats_from_row(
    row: &rusqlite::Row<'_>,
    offset: usize,
    base_view_tokens: u64,
) -> rusqlite::Result<SessionViewStats> {
    let body_tokens = row.get::<_, i64>(offset)?.max(0) as u64;
    Ok(SessionViewStats {
        view_tokens: base_view_tokens.saturating_add(body_tokens),
        expired_messages: row.get::<_, i64>(offset + 1)?.max(0) as u64,
        tiers: TierCounts {
            messages: row.get::<_, i64>(offset + 2)?.max(0) as u64,
            t1_blocks: row.get::<_, i64>(offset + 3)?.max(0) as u64,
            t2_blocks: row.get::<_, i64>(offset + 4)?.max(0) as u64,
            t3_blocks: row.get::<_, i64>(offset + 5)?.max(0) as u64,
        },
    })
}

pub(super) fn render_block_item(
    id: &str,
    tier: Tier,
    topic: &str,
    summary: &str,
    direct_refs: &[DirectRef],
) -> Value {
    let refs = direct_refs
        .iter()
        .map(|entry| entry.reference.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let text = format!(
        "<context_summary id=\"{id}\" tier=\"{}\" refs=\"{refs}\">\n{topic}\n{summary}\n</context_summary>",
        tier.as_u8()
    );
    json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": text}],
    })
}

fn accumulate_segment_stat(
    row: &rusqlite::Row<'_>,
    session_key: &str,
    entry: &mut SessionViewStats,
    missing_estimates: &mut Vec<(String, String)>,
) -> Result<()> {
    let kind_raw: String = row.get(1)?;
    let reference: String = row.get(2)?;
    match SegmentKind::parse(&kind_raw) {
        Some(SegmentKind::Message) => {
            entry.tiers.messages += 1;
            let is_expired: i64 = row.get(3)?;
            if is_expired != 0 {
                entry.expired_messages += 1;
                return Ok(());
            }
            let token_estimate: Option<i64> = row.get(4)?;
            if let Some(tokens) = token_estimate {
                entry.view_tokens = entry.view_tokens.saturating_add(tokens.max(0) as u64);
            } else {
                missing_estimates.push((session_key.to_owned(), reference));
            }
        }
        Some(SegmentKind::Block) => {
            let tier_raw: Option<i64> = row.get(5)?;
            let Some(tier) =
                tier_raw.and_then(|value| u8::try_from(value).ok().and_then(Tier::from_u8))
            else {
                return Ok(());
            };
            match tier {
                Tier::One => entry.tiers.t1_blocks += 1,
                Tier::Two => entry.tiers.t2_blocks += 1,
                Tier::Three => entry.tiers.t3_blocks += 1,
            }
            let topic: String = row.get::<_, Option<String>>(6)?.unwrap_or_default();
            let summary: String = row.get::<_, Option<String>>(7)?.unwrap_or_default();
            let direct_refs_raw: String = row.get::<_, Option<String>>(8)?.unwrap_or_default();
            let direct_refs: Vec<DirectRef> =
                serde_json::from_str(&direct_refs_raw).unwrap_or_default();
            let item = render_block_item(&reference, tier, &topic, &summary, &direct_refs);
            entry.view_tokens = entry
                .view_tokens
                .saturating_add(estimate_item_tokens(&item));
        }
        None => {}
    }
    Ok(())
}

fn stored_body(row: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<StoredBody> {
    Ok((
        row.get(offset)?,
        row.get(offset + 1)?,
        row.get(offset + 2)?,
        row.get(offset + 3)?,
    ))
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.connection.busy_timeout(std::time::Duration::ZERO);
        let result = self
            .connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                row.get::<_, i64>(0)
            });
        if !matches!(result, Ok(0)) {
            tracing::debug!(
                ?result,
                "context WAL retained by another connection at close"
            );
        }
    }
}

fn insert_segment(
    transaction: &Transaction<'_>,
    key: &str,
    revision: i64,
    segment: &SegmentRow,
) -> Result<()> {
    transaction
        .prepare_cached(
            "INSERT INTO segments (session_key, revision, position, end_position, kind, reference)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?
        .execute(params![
            key,
            revision,
            segment.position,
            segment.end_position,
            segment.kind.as_str(),
            segment.reference
        ])
        .context("insert context segment")?;
    Ok(())
}

fn snippet(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(240).collect()
}
