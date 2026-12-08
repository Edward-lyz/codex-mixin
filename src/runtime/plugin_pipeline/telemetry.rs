use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use fs2::FileExt;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::platform::{ensure_owner_only_dir, set_owner_only_mode_on, write_owner_only};
use crate::plugin::{
    HealthObserverSpec, HealthRecord, HealthStatus, PluginManifest, TurnTelemetry,
};
use crate::plugin_host::{
    LoadedPlugin, SHARED_SIDECAR_POOL, TargetTelemetryStats, build_declarative_health_update,
    effective_settings, now_ms, record_redaction_counters, record_telemetry,
};

use super::health::HealthStore;

const TELEMETRY_QUEUE_CAPACITY: usize = 256;
const OBSERVER_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// Identity markers of the official Model Fingerprint plugin. Passive turn
/// handling for exactly this plugin (verified by script SHA-256) runs natively
/// so a 107 MB Node.js child is never spawned just to update a few moving
/// averages. Any other observer (custom, third-party, upgraded, or a locally
/// modified script) automatically falls back to the sidecar.
const MODEL_FINGERPRINT_PLUGIN_ID: &str = "model-fingerprint";
const MODEL_FINGERPRINT_AUTHOR: &str = "Edward-lyz";
const MODEL_FINGERPRINT_HOMEPAGE: &str =
    "https://github.com/Edward-lyz/codex-mixin-plugins/tree/main/plugins/model-fingerprint";
const MODEL_FINGERPRINT_ENTRY: &str = "index.mjs";
const MODEL_FINGERPRINT_SCRIPT_SHA256: &str =
    "9b1bd2f3c6f770d196d9c0a651b15ebb83f359c67b3c2e95b45697221d62ad04";
const MODEL_FINGERPRINT_DB_FILE: &str = "fingerprint-db.json";
const MODEL_FINGERPRINT_DB_LOCK: &str = "fingerprint-db.lock";
const MODEL_FINGERPRINT_FAMILIES: [&str; 12] = [
    "opus", "sonnet", "haiku", "gpt5", "gpt4", "gpt6", "gemini", "deepseek", "qwen", "glm", "kimi",
    "minimax",
];
const DEFAULT_HEALTH_TTL_SECS: f64 = 1800.0;
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_992.0;

pub(super) struct TelemetryEvent {
    pub(super) turn: TurnTelemetry,
    pub(super) masked_delta: u64,
    pub(super) restored_delta: u64,
}

pub(super) struct TelemetryHub {
    tx: mpsc::Sender<TelemetryEvent>,
    dropped: Arc<AtomicU64>,
}

impl TelemetryHub {
    pub(super) fn spawn(
        root: PathBuf,
        declarative_observers: Vec<(String, HealthObserverSpec)>,
        sidecar_observers: Vec<LoadedPlugin>,
        health_store: Arc<HealthStore>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<TelemetryEvent>(TELEMETRY_QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                process_telemetry_event(
                    &root,
                    &declarative_observers,
                    &sidecar_observers,
                    &health_store,
                    event,
                )
                .await;
            }
        });
        Self { tx, dropped }
    }

    pub(super) fn emit(&self, event: TelemetryEvent) {
        if self.tx.try_send(event).is_err() {
            let count = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if count == 1 || count.is_multiple_of(100) {
                tracing::warn!(
                    dropped = count,
                    "plugin telemetry queue full; dropping summary to protect hot path"
                );
            }
        }
    }
}

async fn process_telemetry_event(
    root: &Path,
    declarative_observers: &[(String, HealthObserverSpec)],
    sidecar_observers: &[LoadedPlugin],
    health_store: &Arc<HealthStore>,
    event: TelemetryEvent,
) {
    if let Some(stats) = persist_turn_telemetry(root, &event).await {
        apply_declarative_health(root, declarative_observers, health_store, &stats).await;
    }
    if !event.turn.provider_id.is_empty() && !sidecar_observers.is_empty() {
        notify_sidecar_observers(root, sidecar_observers, health_store, &event.turn).await;
    }
}

async fn persist_turn_telemetry(
    root: &Path,
    event: &TelemetryEvent,
) -> Option<TargetTelemetryStats> {
    let root_owned = root.to_path_buf();
    let turn = event.turn.clone();
    let masked = event.masked_delta;
    let restored = event.restored_delta;
    let recorded = tokio::task::spawn_blocking(move || {
        if turn.provider_id.is_empty() {
            record_redaction_counters(&root_owned, masked, restored)?;
            Ok(None)
        } else {
            record_telemetry(&root_owned, &turn, masked, restored).map(Some)
        }
    })
    .await;
    match recorded {
        Ok(Ok(stats)) => stats,
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "failed to record plugin telemetry");
            None
        }
        Err(error) => {
            tracing::warn!(error = %error, "telemetry worker join error");
            None
        }
    }
}

async fn apply_declarative_health(
    root: &Path,
    declarative_observers: &[(String, HealthObserverSpec)],
    health_store: &Arc<HealthStore>,
    stats: &TargetTelemetryStats,
) {
    let updates: Vec<HealthRecord> = declarative_observers
        .iter()
        .filter_map(|(plugin_id, spec)| {
            build_declarative_health_update(
                plugin_id,
                stats,
                spec.consecutive_failures_degraded,
                spec.slow_ttft_ms,
                spec.degraded_ttl_secs,
            )
        })
        .collect();
    if updates.is_empty() {
        return;
    }
    let root_clone = root.to_path_buf();
    let store_clone = Arc::clone(health_store);
    let _ = tokio::task::spawn_blocking(move || {
        store_clone.persist_and_apply(&root_clone, &updates);
    })
    .await;
}

async fn notify_sidecar_observers(
    root: &Path,
    sidecar_observers: &[LoadedPlugin],
    health_store: &Arc<HealthStore>,
    turn: &TurnTelemetry,
) {
    let payload = json!({ "turn": turn });
    for observer in sidecar_observers {
        if is_official_model_fingerprint(observer) {
            notify_model_fingerprint_native(root, health_store, observer, turn).await;
            continue;
        }
        let result = SHARED_SIDECAR_POOL
            .call_plugin_with_timeout(
                root,
                observer,
                "observer.on_turn_finished",
                payload.clone(),
                OBSERVER_RPC_TIMEOUT,
            )
            .await;
        match result {
            Ok(value) => {
                ingest_observer_health(root, health_store, &observer.manifest.id, value).await
            }
            Err(error) => tracing::debug!(
                plugin_id = %observer.manifest.id,
                error = %error,
                "sidecar observer telemetry call failed"
            ),
        }
    }
}

type ScriptHashCache = HashMap<PathBuf, (u64, u128, bool)>;

fn matches_official_model_fingerprint_script(entry_path: &Path) -> bool {
    static CACHE: OnceLock<StdMutex<ScriptHashCache>> = OnceLock::new();
    let Ok(metadata) = std::fs::metadata(entry_path) else {
        return false;
    };
    let len = metadata.len();
    let mtime_nanos = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    let cache = CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&(cached_len, cached_mtime, matched)) = guard.get(entry_path)
        && cached_len == len
        && cached_mtime == mtime_nanos
    {
        return matched;
    }
    let matched = std::fs::read(entry_path).ok().is_some_and(|bytes| {
        let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
        let hex: String = digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        hex == MODEL_FINGERPRINT_SCRIPT_SHA256
    });
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 16 && !guard.contains_key(entry_path) {
            guard.clear();
        }
        guard.insert(entry_path.to_path_buf(), (len, mtime_nanos, matched));
    }
    matched
}

fn is_official_model_fingerprint(observer: &LoadedPlugin) -> bool {
    let manifest = &observer.manifest;
    manifest.id == MODEL_FINGERPRINT_PLUGIN_ID
        && manifest.author.as_deref() == Some(MODEL_FINGERPRINT_AUTHOR)
        && manifest.homepage.as_deref() == Some(MODEL_FINGERPRINT_HOMEPAGE)
        && manifest.runtime.entry.as_deref() == Some(MODEL_FINGERPRINT_ENTRY)
        && manifest.permissions.fs_data
        && declares_setting(manifest, "strict_model_match")
        && declares_setting(manifest, "health_ttl_secs")
        && matches_official_model_fingerprint_script(&observer.dir.join(MODEL_FINGERPRINT_ENTRY))
}

fn declares_setting(manifest: &PluginManifest, key: &str) -> bool {
    manifest
        .settings_schema
        .iter()
        .any(|field| field.key == key)
}

async fn notify_model_fingerprint_native(
    root: &Path,
    health_store: &Arc<HealthStore>,
    observer: &LoadedPlugin,
    turn: &TurnTelemetry,
) {
    let settings = effective_settings(&observer.manifest, &observer.record.settings);
    let data_dir = observer.data_dir.clone();
    let turn = turn.clone();
    let processed = tokio::task::spawn_blocking(move || {
        process_model_fingerprint_turn(&data_dir, &settings, &turn)
    })
    .await;
    match processed {
        Ok(updates) => {
            ingest_observer_health(
                root,
                health_store,
                &observer.manifest.id,
                json!({ "health_updates": updates }),
            )
            .await;
        }
        Err(error) => tracing::debug!(
            plugin_id = %observer.manifest.id,
            error = %error,
            "native model-fingerprint worker join error"
        ),
    }
}

/// Rust port of the official plugin's `observer.on_turn_finished` handler.
/// Returns the same `health_updates` list the Node.js handler would return and
/// persists `fingerprint-db.json` with the same schema.
fn process_model_fingerprint_turn(
    data_dir: &Path,
    settings: &BTreeMap<String, Value>,
    turn: &TurnTelemetry,
) -> Vec<Value> {
    if turn.provider_id.is_empty() || turn.upstream_model_id.is_empty() {
        return Vec::new();
    }
    let _lock = acquire_fingerprint_db_lock(data_dir);
    let path = data_dir.join(MODEL_FINGERPRINT_DB_FILE);
    let (mut db, can_save) = match load_fingerprint_db(&path) {
        Ok(db) => (db, true),
        Err(error) => {
            // A concurrent non-atomic write (e.g. sidecar `probe.analyze`) can
            // expose a partially written file. Keep computing passive health
            // updates from an empty baseline without overwriting the DB on disk.
            tracing::debug!(
                path = %path.display(),
                error = %error,
                "skipping fingerprint db write after unreadable db"
            );
            (default_fingerprint_db(), false)
        }
    };
    let key = format!("{}/{}", turn.provider_id, turn.upstream_model_id);
    let Some(db_object) = db.as_object_mut() else {
        return Vec::new();
    };
    let baselines = db_object
        .entry("baselines".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if !baselines.is_object() {
        *baselines = Value::Object(Map::new());
    }
    let Some(baselines_object) = baselines.as_object_mut() else {
        return Vec::new();
    };
    let baseline = baselines_object
        .get(&key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| default_baseline(turn));

    let tps = if turn.output_tokens > 0 && turn.total_ms > 0 {
        (turn.output_tokens as f64 * 1000.0) / turn.total_ms as f64
    } else {
        0.0
    };
    let reasoning_ratio = if turn.output_tokens > 0 {
        turn.reasoning_tokens as f64 / turn.output_tokens as f64
    } else {
        0.0
    };
    let reported_model = turn
        .reported_model
        .as_deref()
        .filter(|model| !model.is_empty());
    let PassiveSignals {
        status,
        confidence,
        signals,
    } = evaluate_passive_signals(
        turn,
        &baseline,
        tps,
        reasoning_ratio,
        strict_model_match(settings),
    );

    let baseline = apply_turn_to_baseline(baseline, turn, tps, reasoning_ratio, reported_model);
    baselines_object.insert(key, Value::Object(baseline));
    if can_save {
        save_fingerprint_db(&path, &db);
    }

    let Some(status) = status else {
        return Vec::new();
    };
    let ttl_ms = coerce_ttl_secs(settings) * 1000.0;
    let now = now_ms();
    let expires = now as f64 + ttl_ms;
    // The Node.js handler emits a bare JSON number; a non-integral or out of
    // range value cannot deserialize into `HealthRecord`, so it was dropped.
    if !expires.is_finite() || expires.fract() != 0.0 || expires < 0.0 || expires > u64::MAX as f64
    {
        return Vec::new();
    }
    let expires_at_ms = expires as u64;
    let summary = format!("Passive traffic anomaly: {}", signals.join(", "));
    vec![json!({
        "plugin_id": MODEL_FINGERPRINT_PLUGIN_ID,
        "provider_id": turn.provider_id,
        "model_id": turn.upstream_model_id,
        "status": status,
        "confidence": confidence,
        "summary": summary,
        "fingerprint_score": Value::Null,
        "signals": signals,
        "updated_at_ms": now,
        "expires_at_ms": expires_at_ms,
    })]
}

struct PassiveSignals {
    status: Option<HealthStatus>,
    confidence: f64,
    signals: Vec<String>,
}

/// Decide whether a single turn looks suspicious by comparing it with the
/// stored rolling baseline, mirroring the official plugin's branch order.
fn evaluate_passive_signals(
    turn: &TurnTelemetry,
    baseline: &Map<String, Value>,
    tps: f64,
    reasoning_ratio: f64,
    strict_match: bool,
) -> PassiveSignals {
    let previous_turns = baseline_f64(baseline, "turns");
    let previous_avg_ttft_ms = baseline_f64(baseline, "avg_ttft_ms");
    let previous_avg_tps = baseline_f64(baseline, "avg_tps");
    let previous_avg_reasoning_ratio = baseline_f64(baseline, "avg_reasoning_ratio");
    let reported_model = turn
        .reported_model
        .as_deref()
        .filter(|model| !model.is_empty());
    let mut result = PassiveSignals {
        status: None,
        confidence: 0.8,
        signals: Vec::new(),
    };
    if strict_match && family_mismatch(&turn.upstream_model_id, reported_model) {
        result.status = Some(HealthStatus::SuspectedSubstitution);
        result.confidence = 0.92;
        if let Some(model) = reported_model {
            result
                .signals
                .push(format!("reported_model_mismatch:{model}"));
        }
    } else if previous_turns >= 5.0 && tps > 0.0 && previous_avg_tps > 0.0 {
        if tps > previous_avg_tps * 2.5
            && previous_avg_reasoning_ratio > 0.25
            && reasoning_ratio < previous_avg_reasoning_ratio * 0.25
        {
            result.status = Some(HealthStatus::SuspectedSubstitution);
            result.confidence = 0.78;
            result.signals.push(format!(
                "speed_jump:{}vs{}",
                js_to_fixed(tps, 1),
                js_to_fixed(previous_avg_tps, 1)
            ));
            result.signals.push(format!(
                "reasoning_drop:{}",
                js_to_fixed(reasoning_ratio, 2)
            ));
        } else if let Some(ttft_ms) = turn.ttft_ms.filter(|value| *value > 0)
            && previous_avg_ttft_ms > 0.0
            && ttft_ms as f64 > previous_avg_ttft_ms * 3.5
            && ttft_ms > 8000
        {
            result.status = Some(HealthStatus::Degraded);
            result.confidence = 0.72;
            result.signals.push(format!("ttft_spike:{ttft_ms}ms"));
        }
    }
    result
}

/// Fold one turn into the rolling baseline, mirroring the Node.js arithmetic
/// and field names exactly.
fn apply_turn_to_baseline(
    mut baseline: Map<String, Value>,
    turn: &TurnTelemetry,
    tps: f64,
    reasoning_ratio: f64,
    reported_model: Option<&str>,
) -> Map<String, Value> {
    let previous_turns = baseline_f64(&baseline, "turns");
    let previous_avg_ttft_ms = baseline_f64(&baseline, "avg_ttft_ms");
    let previous_avg_tps = baseline_f64(&baseline, "avg_tps");
    let previous_avg_reasoning_ratio = baseline_f64(&baseline, "avg_reasoning_ratio");
    let alpha = if previous_turns < 5.0 {
        1.0 / (previous_turns + 1.0)
    } else {
        0.15
    };
    let turns = previous_turns + 1.0;
    let avg_ttft_ms = match turn.ttft_ms {
        Some(ttft_ms) if turns == 1.0 => ttft_ms as f64,
        Some(ttft_ms) => previous_avg_ttft_ms * (1.0 - alpha) + ttft_ms as f64 * alpha,
        None => previous_avg_ttft_ms,
    };
    let avg_tps = if tps > 0.0 {
        if previous_avg_tps == 0.0 {
            tps
        } else {
            previous_avg_tps * (1.0 - alpha) + tps * alpha
        }
    } else {
        previous_avg_tps
    };
    let avg_reasoning_ratio = if turn.output_tokens > 0 {
        previous_avg_reasoning_ratio * (1.0 - alpha) + reasoning_ratio * alpha
    } else {
        previous_avg_reasoning_ratio
    };
    let empty_replies =
        baseline_f64(&baseline, "empty_replies") + if turn.empty_reply { 1.0 } else { 0.0 };
    let has_error = turn.error.as_deref().is_some_and(|error| !error.is_empty());
    let errors = baseline_f64(&baseline, "errors") + if has_error { 1.0 } else { 0.0 };
    let last_reported_model = match reported_model {
        Some(model) => Value::String(model.to_owned()),
        None => baseline
            .get("last_reported_model")
            .cloned()
            .unwrap_or(Value::Null),
    };
    let last_updated_ms = if turn.timestamp_ms != 0 {
        turn.timestamp_ms
    } else {
        now_ms()
    };

    baseline.insert("turns".to_owned(), js_number(turns));
    baseline.insert("avg_ttft_ms".to_owned(), js_number(avg_ttft_ms));
    baseline.insert("avg_tps".to_owned(), js_number(avg_tps));
    baseline.insert(
        "avg_reasoning_ratio".to_owned(),
        js_number(avg_reasoning_ratio),
    );
    baseline.insert("empty_replies".to_owned(), js_number(empty_replies));
    baseline.insert("errors".to_owned(), js_number(errors));
    baseline.insert("last_reported_model".to_owned(), last_reported_model);
    baseline.insert(
        "last_updated_ms".to_owned(),
        js_number(last_updated_ms as f64),
    );
    baseline
}

fn default_baseline(turn: &TurnTelemetry) -> Map<String, Value> {
    let mut baseline = Map::new();
    baseline.insert(
        "provider_id".to_owned(),
        Value::String(turn.provider_id.clone()),
    );
    baseline.insert(
        "model_id".to_owned(),
        Value::String(turn.upstream_model_id.clone()),
    );
    for field in [
        "turns",
        "avg_ttft_ms",
        "avg_tps",
        "avg_reasoning_ratio",
        "empty_replies",
        "errors",
        "last_updated_ms",
    ] {
        baseline.insert(field.to_owned(), js_number(0.0));
    }
    baseline.insert("last_reported_model".to_owned(), Value::Null);
    baseline
}

fn baseline_f64(baseline: &Map<String, Value>, field: &str) -> f64 {
    baseline.get(field).and_then(Value::as_f64).unwrap_or(0.0)
}

fn default_fingerprint_db() -> Value {
    json!({ "baselines": {}, "evidence": [], "pending_salts": {} })
}

fn acquire_fingerprint_db_lock(data_dir: &Path) -> Option<std::fs::File> {
    if ensure_owner_only_dir(data_dir).is_err() {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_dir.join(MODEL_FINGERPRINT_DB_LOCK))
        .ok()?;
    let _ = set_owner_only_mode_on(&file);
    file.lock_exclusive().ok()?;
    Some(file)
}

fn load_fingerprint_db(path: &Path) -> Result<Value, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(default_fingerprint_db());
        }
        Err(error) => return Err(error.to_string()),
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err("fingerprint db root is not a JSON object".to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

fn save_fingerprint_db(path: &Path, db: &Value) {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Err(error) = ensure_owner_only_dir(parent) {
        tracing::debug!(error = %error, "failed to prepare model-fingerprint data dir");
        return;
    }
    let bytes = match serde_json::to_vec_pretty(db) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::debug!(error = %error, "failed to serialize fingerprint db");
            return;
        }
    };
    if let Err(error) = write_owner_only(path, &bytes) {
        tracing::debug!(error = %error, "failed to persist fingerprint db");
    }
}

fn strict_model_match(settings: &BTreeMap<String, Value>) -> bool {
    !matches!(settings.get("strict_model_match"), Some(Value::Bool(false)))
}

fn coerce_ttl_secs(settings: &BTreeMap<String, Value>) -> f64 {
    let Some(raw) = settings.get("health_ttl_secs") else {
        return DEFAULT_HEALTH_TTL_SECS;
    };
    let truthy = !matches!(raw, Value::Null | Value::Bool(false))
        && raw.as_f64() != Some(0.0)
        && raw.as_str() != Some("");
    if !truthy {
        return DEFAULT_HEALTH_TTL_SECS;
    }
    match raw {
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::Bool(true) => 1.0,
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                0.0
            } else {
                trimmed.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        _ => f64::NAN,
    }
}

fn normalize_family_token(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

fn family_mismatch(requested: &str, reported: Option<&str>) -> bool {
    let Some(reported) = reported else {
        return false;
    };
    if requested.is_empty() || reported.is_empty() {
        return false;
    }
    let requested = normalize_family_token(requested);
    let reported = normalize_family_token(reported);
    if requested.is_empty() || reported.is_empty() {
        return false;
    }
    if reported.contains(&requested) || requested.contains(&reported) {
        return false;
    }
    let requested_family = MODEL_FINGERPRINT_FAMILIES
        .iter()
        .find(|family| requested.contains(**family));
    let reported_family = MODEL_FINGERPRINT_FAMILIES
        .iter()
        .find(|family| reported.contains(**family));
    matches!(
        (requested_family, reported_family),
        (Some(left), Some(right)) if left != right
    )
}

/// Emit a JSON number the way `JSON.stringify` does: integral doubles print
/// without a fraction, non-finite values become `null`.
fn js_number(value: f64) -> Value {
    if !value.is_finite() {
        return Value::Null;
    }
    if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER {
        return Value::from(value as i64);
    }
    Value::from(value)
}

/// Reproduce `Number.prototype.toFixed`, including its round-half-toward-
/// positive-infinity tie-breaking, so signal strings match byte for byte.
fn js_to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let scale = 10f64.powi(digits as i32);
    let scaled = value * scale;
    let rounded = if scaled.fract().abs() == 0.5 {
        scaled.ceil()
    } else {
        scaled.round()
    };
    format!("{:.*}", digits, rounded / scale)
}

async fn ingest_observer_health(
    root: &Path,
    health_store: &Arc<HealthStore>,
    plugin_id: &str,
    value: serde_json::Value,
) {
    let Some(raw_updates) = value.get("health_updates").cloned() else {
        return;
    };
    let Ok(mut updates) = serde_json::from_value::<Vec<HealthRecord>>(raw_updates) else {
        return;
    };
    if updates.is_empty() {
        return;
    }
    for item in &mut updates {
        item.plugin_id = plugin_id.to_owned();
    }
    let root_clone = root.to_path_buf();
    let store_clone = Arc::clone(health_store);
    let _ = tokio::task::spawn_blocking(move || {
        store_clone.persist_and_apply(&root_clone, &updates);
    })
    .await;
}
