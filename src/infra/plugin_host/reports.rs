//! Bounded, owner-only storage for Mixin 1.1 plug-in self-reported model load,
//! model tags and extra usage. These numbers are plug-in reported and stay
//! separate from gateway observed telemetry.
//!
//! Lifetime of the data is bounded to one activation:
//! - `install_revision` and `grant_revision` must match the current activation;
//!   a mismatch discards the file contents on the next write and hides them
//!   from `plugin status`, and disabling/uninstalling removes the file.
//! - Loads expire per model after `LOAD_TTL_MS`.
//! - Tags persist until cleared with `null`, revoked, or the plug-in is
//!   disabled or reinstalled.
//! - Usage keeps a dedup ledger of at most `MAX_USAGE_EVENTS` distinct event
//!   ids for the activation. The ledger never evicts entries: once it is full,
//!   new event ids fail with `rate_limited: usage event ledger is full` until
//!   the activation changes (disable/re-enable, reinstalling, or a new grant),
//!   while retries of already-recorded ids still return `duplicate: true`.
//!   Rolling eviction is intentionally omitted because forgetting an id would
//!   let a late retry be counted as a second call.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::now_ms;
use super::store::LoadedPlugin;
use crate::platform::{ensure_owner_only_dir, write_owner_only};
use crate::plugin::contract::{
    PluginAccountReport, PluginReportModelUsage, PluginReportSummary, PluginReportUsage,
};
use crate::plugin::validate_plugin_id;

pub(crate) const CAP_LOAD: &str = "host.models.load@1";
pub(crate) const CAP_TAG: &str = "host.models.tag@1";
pub(crate) const CAP_USAGE: &str = "host.usage.report@1";

/// Sub-directory of the plug-in state root holding one report file per plug-in.
const REPORT_DIR: &str = "reports";
/// A reported load value is a short-lived hint: it expires five minutes after
/// the plug-in last reported it.
const LOAD_TTL_MS: u64 = 5 * 60 * 1000;
/// Upper bound of models tracked per section (loads, tags, usage models) so a
/// plug-in cannot grow its report file without bound.
const MAX_REPORTED_MODELS: usize = 128;
/// Tags are short display labels; longer text is rejected instead of truncated.
const MAX_TAG_BYTES: usize = 64;
/// Event identifiers are opaque correlation keys; cap them to bound disk usage.
const MAX_EVENT_ID_BYTES: usize = 128;
const MAX_EVENT_KIND_BYTES: usize = 32;
const MAX_ACTIVATION_ID_BYTES: usize = 128;
/// Dedup ledger bound. Full ledger rejects new events (rate_limited) rather
/// than evicting old ids, because evicting would let a retry be counted twice.
const MAX_USAGE_EVENTS: usize = 512;
/// Request budget per plug-in and minute; bounds file rewrites and meter noise.
const MAX_REPORT_REQUESTS_PER_MINUTE: u32 = 120;
const RATE_WINDOW_MS: u64 = 60_000;
/// Per-call token ceiling (1e12) rejects absurd counters before aggregation.
const MAX_USAGE_TOKENS_PER_CALL: u64 = 1_000_000_000_000;
/// Per-call duration ceiling (24 h) rejects absurd counters before aggregation.
const MAX_USAGE_MS_PER_CALL: u64 = 24 * 60 * 60 * 1000;

fn fail(code: &'static str, message: &'static str) -> anyhow::Error {
    anyhow!("{code}: {message}")
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct LoadEntry {
    percent: f64,
    updated_at_ms: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct UsageCounts {
    #[serde(default)]
    calls: u64,
    #[serde(default)]
    errors: u64,
    #[serde(default)]
    input: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    cache_read: u64,
    #[serde(default)]
    cache_write: u64,
    #[serde(default)]
    ms: u64,
}

impl UsageCounts {
    fn record(&mut self, call: &Call, error: bool) {
        self.calls = self.calls.saturating_add(1);
        if error {
            self.errors = self.errors.saturating_add(1);
        }
        self.input = self.input.saturating_add(call.input);
        self.output = self.output.saturating_add(call.output);
        self.cache_read = self.cache_read.saturating_add(call.cache_read);
        self.cache_write = self.cache_write.saturating_add(call.cache_write);
        self.ms = self.ms.saturating_add(call.ms);
    }

    fn is_empty(&self) -> bool {
        self.calls == 0
            && self.errors == 0
            && self.input == 0
            && self.output == 0
            && self.cache_read == 0
            && self.cache_write == 0
            && self.ms == 0
    }

    fn summary(&self) -> PluginReportUsage {
        PluginReportUsage {
            calls: self.calls,
            errors: self.errors,
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            ms: self.ms,
            models: BTreeMap::new(),
        }
    }

    fn model_summary(&self) -> PluginReportModelUsage {
        PluginReportModelUsage {
            calls: self.calls,
            errors: self.errors,
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            ms: self.ms,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct UsageState {
    #[serde(default)]
    totals: UsageCounts,
    #[serde(default)]
    models: BTreeMap<String, UsageCounts>,
    /// `eventId -> sha256` of the normalized call; the ledger is never trimmed
    /// silently, see `MAX_USAGE_EVENTS`.
    #[serde(default)]
    events: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct RateWindow {
    #[serde(default)]
    start_ms: u64,
    #[serde(default)]
    count: u32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct ReportStore {
    #[serde(default)]
    install_revision: String,
    #[serde(default)]
    grant_revision: String,
    #[serde(flatten)]
    provider: ReportData,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    accounts: BTreeMap<String, ReportData>,
    #[serde(default)]
    rate: RateWindow,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct ReportData {
    #[serde(default)]
    loads: BTreeMap<String, LoadEntry>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
    #[serde(default)]
    usage: UsageState,
}

impl ReportStore {
    fn bound(install_revision: &str, grant_revision: &str) -> Self {
        Self {
            install_revision: install_revision.to_owned(),
            grant_revision: grant_revision.to_owned(),
            ..Self::default()
        }
    }
}

impl ReportData {
    fn prune_loads(&mut self, now: u64) {
        self.loads
            .retain(|_, entry| entry.updated_at_ms.saturating_add(LOAD_TTL_MS) > now);
    }

    fn summary(
        &self,
        now: u64,
        allow_load: bool,
        allow_tag: bool,
        allow_usage: bool,
    ) -> PluginAccountReport {
        let loads = if allow_load {
            self.loads
                .iter()
                .filter(|(_, entry)| entry.updated_at_ms.saturating_add(LOAD_TTL_MS) > now)
                .map(|(model, entry)| (model.clone(), entry.percent))
                .collect()
        } else {
            BTreeMap::new()
        };
        let tags = if allow_tag {
            self.tags.clone()
        } else {
            BTreeMap::new()
        };
        let usage = if allow_usage && !self.usage.totals.is_empty() {
            let mut usage = self.usage.totals.summary();
            usage.models = self
                .usage
                .models
                .iter()
                .map(|(model, counts)| (model.clone(), counts.model_summary()))
                .collect();
            usage
        } else {
            PluginReportUsage::default()
        };
        PluginAccountReport { loads, tags, usage }
    }
}

/// Parsed, validated plug-in call used for dedup fingerprints.
struct Call {
    event_id: String,
    kind: String,
    model: String,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    ms: u64,
    /// Canonical external status (`""` for absent); see `parse_status`.
    status: String,
    error: bool,
}

#[derive(Serialize)]
struct CallFingerprint<'a> {
    event_id: &'a str,
    kind: &'a str,
    model: &'a str,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    ms: u64,
    status: &'a str,
}

impl Call {
    fn fingerprint(&self) -> anyhow::Result<String> {
        let bytes = serde_json::to_vec(&CallFingerprint {
            event_id: &self.event_id,
            kind: &self.kind,
            model: &self.model,
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            ms: self.ms,
            status: &self.status,
        })
        .context("serialize call fingerprint")?;
        Ok(super::sha256_hex(&bytes))
    }
}

enum Action {
    Load(Vec<(String, Option<f64>)>),
    Tag(Vec<(String, Option<String>)>),
    Usage(Call),
}

impl Action {
    fn capability(&self) -> &'static str {
        match self {
            Self::Load(_) => CAP_LOAD,
            Self::Tag(_) => CAP_TAG,
            Self::Usage(_) => CAP_USAGE,
        }
    }
}

fn report_path(root: &Path, plugin_id: &str) -> anyhow::Result<PathBuf> {
    validate_plugin_id(plugin_id)?;
    Ok(root.join(REPORT_DIR).join(format!("{plugin_id}.json")))
}

fn read_store(path: &Path) -> anyhow::Result<Option<ReportStore>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("read plugin report"),
    };
    let store: ReportStore = serde_json::from_slice(&bytes).context("parse plugin report")?;
    Ok(Some(store))
}

fn write_store(root: &Path, plugin_id: &str, store: &ReportStore) -> anyhow::Result<()> {
    let dir = root.join(REPORT_DIR);
    ensure_owner_only_dir(&dir)?;
    let path = report_path(root, plugin_id)?;
    let bytes = serde_json::to_vec_pretty(store).context("serialize plugin report")?;
    write_owner_only(&path, &bytes)
}

fn valid_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

fn invalid(message: &'static str) -> anyhow::Error {
    fail("invalid_input", message)
}

fn parse_u64(value: Option<&Value>, max: u64) -> anyhow::Result<u64> {
    match value {
        None => Ok(0),
        Some(value) => value
            .as_u64()
            .filter(|number| *number <= max)
            .ok_or_else(|| invalid("numeric call counter is out of range")),
    }
}

fn parse_status(value: Option<&Value>) -> anyhow::Result<(String, bool)> {
    match value {
        None => Ok((String::new(), false)),
        Some(Value::Number(number)) => {
            let code = number
                .as_u64()
                .filter(|code| *code <= 65535)
                .ok_or_else(|| invalid("call status code is out of range"))?;
            Ok((format!("code:{code}"), code >= 400))
        }
        Some(Value::String(text)) => match text.as_str() {
            "ok" => Ok(("text:ok".to_owned(), false)),
            "error" => Ok(("text:error".to_owned(), true)),
            "cancelled" => Ok(("text:cancelled".to_owned(), false)),
            _ => Err(invalid("call status text is not supported")),
        },
        Some(_) => Err(invalid("call status must be a number or text")),
    }
}

fn parse_tag(value: &Value) -> anyhow::Result<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => {
            if text.len() > MAX_TAG_BYTES || text.chars().any(char::is_control) {
                return Err(invalid("tag text is invalid"));
            }
            Ok(Some(text.clone()))
        }
        _ => Err(invalid("tag must be text or null")),
    }
}

fn parse_load(value: &Value) -> anyhow::Result<Option<f64>> {
    match value {
        Value::Null => Ok(None),
        Value::Number(number) => {
            let percent = number
                .as_f64()
                .filter(|percent| percent.is_finite() && *percent >= 0.0)
                .ok_or_else(|| invalid("load must be a non-negative finite number"))?;
            Ok(Some(percent))
        }
        _ => Err(invalid("load must be a number or null")),
    }
}

fn parse_call(value: &Value) -> anyhow::Result<Call> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid("call must be an object"))?;
    const CALL_KEYS: &[&str] = &[
        "eventId",
        "kind",
        "model",
        "input",
        "output",
        "cacheRead",
        "cacheWrite",
        "ms",
        "status",
    ];
    if object.keys().any(|key| !CALL_KEYS.contains(&key.as_str())) {
        return Err(invalid("call contains an unsupported field"));
    }
    let event_id = object
        .get("eventId")
        .and_then(Value::as_str)
        .filter(|text| valid_text(text, MAX_EVENT_ID_BYTES))
        .ok_or_else(|| invalid("call eventId is invalid"))?
        .to_owned();
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .filter(|text| {
            valid_text(text, MAX_EVENT_KIND_BYTES)
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        })
        .ok_or_else(|| invalid("call kind is invalid"))?
        .to_owned();
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| invalid("call model is required"))?
        .to_owned();
    let input = parse_u64(object.get("input"), MAX_USAGE_TOKENS_PER_CALL)?;
    let output = parse_u64(object.get("output"), MAX_USAGE_TOKENS_PER_CALL)?;
    let cache_read = parse_u64(object.get("cacheRead"), MAX_USAGE_TOKENS_PER_CALL)?;
    let cache_write = parse_u64(object.get("cacheWrite"), MAX_USAGE_TOKENS_PER_CALL)?;
    let ms = parse_u64(object.get("ms"), MAX_USAGE_MS_PER_CALL)?;
    let (status, error) = parse_status(object.get("status"))?;
    Ok(Call {
        event_id,
        kind,
        model,
        input,
        output,
        cache_read,
        cache_write,
        ms,
        status,
        error,
    })
}

/// Models synced into the provider owned by this plug-in in the current
/// configuration: cached models intersected with the current selection.
fn synced_models(plugin: &LoadedPlugin) -> anyhow::Result<BTreeSet<String>> {
    let config = crate::config::load_stored_config_read_only()
        .map_err(|_| fail("unavailable", "plugin configuration is unavailable"))?
        .ok_or_else(|| fail("permission_denied", "plugin has no registered provider"))?;
    let provider = config
        .providers
        .iter()
        .find(|provider| provider.native_plugin_id.as_deref() == Some(plugin.manifest.id.as_str()))
        .ok_or_else(|| fail("permission_denied", "plugin has no registered provider"))?;
    let cached = provider
        .cached_models
        .iter()
        .map(|model| model.id.as_str())
        .collect::<BTreeSet<_>>();
    let models = provider
        .effective_selected_models()
        .into_iter()
        .filter(|model| cached.contains(model.as_str()))
        .collect::<BTreeSet<_>>();
    if models.is_empty() {
        return Err(fail("permission_denied", "plugin has no synced models"));
    }
    Ok(models)
}

fn parse_action(
    method: &str,
    params: &Value,
    plugin: &LoadedPlugin,
    models: &BTreeSet<String>,
) -> anyhow::Result<Action> {
    let object = params
        .as_object()
        .ok_or_else(|| invalid("params must be an object"))?;
    let method_key = match method {
        "host.models.load" => "loads",
        "host.models.tag" => "tags",
        "host.usage.report" => "call",
        _ => return Err(invalid("unknown report method")),
    };
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "activation_id" | "call_id" | "provider" | "account"
        ) && key != method_key
    }) {
        return Err(invalid("params contain an unsupported field"));
    }
    let activation_ok = object
        .get("activation_id")
        .and_then(Value::as_str)
        .is_some_and(|text| valid_text(text, MAX_ACTIVATION_ID_BYTES));
    if !activation_ok {
        return Err(invalid("activation_id is required"));
    }
    if let Some(call_id) = object.get("call_id") {
        let valid = call_id
            .as_str()
            .is_some_and(|text| valid_text(text, MAX_ACTIVATION_ID_BYTES));
        if !valid {
            return Err(invalid("call_id is invalid"));
        }
    }
    let provider = object
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("provider is required"))?;
    let expected = plugin
        .manifest
        .capabilities
        .provider
        .as_ref()
        .ok_or_else(|| fail("permission_denied", "plugin has no provider capability"))?;
    if provider != expected.provider_id {
        return Err(fail(
            "permission_denied",
            "provider does not match this plugin",
        ));
    }

    let payload = object
        .get(method_key)
        .ok_or_else(|| invalid("method payload is missing"))?;
    match method {
        "host.models.load" => {
            let entries = payload
                .as_object()
                .ok_or_else(|| invalid("loads must be an object"))?;
            let mut loads = Vec::with_capacity(entries.len());
            for (model, value) in entries {
                ensure_model(model, models)?;
                loads.push((model.clone(), parse_load(value)?));
            }
            Ok(Action::Load(loads))
        }
        "host.models.tag" => {
            let entries = payload
                .as_object()
                .ok_or_else(|| invalid("tags must be an object"))?;
            let mut tags = Vec::with_capacity(entries.len());
            for (model, value) in entries {
                ensure_model(model, models)?;
                tags.push((model.clone(), parse_tag(value)?));
            }
            Ok(Action::Tag(tags))
        }
        _ => {
            let call = parse_call(payload)?;
            ensure_model(&call.model, models)?;
            Ok(Action::Usage(call))
        }
    }
}

fn ensure_model(model: &str, models: &BTreeSet<String>) -> anyhow::Result<()> {
    if models.contains(model) {
        Ok(())
    } else {
        Err(fail(
            "permission_denied",
            "model is outside the plugin scope",
        ))
    }
}

/// Record one host reverse report while the activation is current. Returns the
/// JSON result object expected by the caller. Error strings start with a static
/// code (`invalid_input`, `permission_denied`, `conflict`, `rate_limited`,
/// `unavailable`) and never echo caller input.
pub(crate) fn record(
    root: &Path,
    plugin: &LoadedPlugin,
    method: &str,
    params: &Value,
) -> anyhow::Result<Value> {
    let known = matches!(
        method,
        "host.models.load" | "host.models.tag" | "host.usage.report"
    );
    if !known {
        return Err(invalid("unknown report method"));
    }
    let activation = plugin
        .activation()
        .map_err(|_| fail("permission_denied", "plugin is not activated"))?;
    let capability = match method {
        "host.models.load" => CAP_LOAD,
        "host.models.tag" => CAP_TAG,
        _ => CAP_USAGE,
    };
    if !activation.accepted.contains(capability) {
        return Err(fail(
            "permission_denied",
            "report capability is not granted",
        ));
    }
    let models = synced_models(plugin)?;
    let action = parse_action(method, params, plugin, &models)?;
    if action.capability() != capability {
        return Err(invalid("unknown report method"));
    }

    let _guard = plugin
        .effect_guard(root)
        .map_err(|_| fail("permission_denied", "plugin activation is stale"))?;
    let (_, allowed) = super::store::account_report_scope(root, plugin)
        .map_err(|_| fail("unavailable", "report account scope is unavailable"))?;
    let account = params
        .get("account")
        .map(|value| {
            value
                .as_str()
                .filter(|account| allowed.iter().any(|item| item == account))
                .ok_or_else(|| {
                    fail(
                        "permission_denied",
                        "report account is outside this plugin scope",
                    )
                })
        })
        .transpose()?;
    let now = now_ms();
    let path =
        report_path(root, &plugin.manifest.id).map_err(|_| invalid("plugin id is invalid"))?;
    let mut store = match read_store(&path) {
        Ok(Some(store)) => store,
        Ok(None) => ReportStore::default(),
        Err(_) => return Err(fail("unavailable", "plugin report storage is unreadable")),
    };
    if store.install_revision != activation.install_revision
        || store.grant_revision != activation.grant_revision
    {
        // Stale activation data must never leak into a new install or grant.
        store = ReportStore::bound(&activation.install_revision, &activation.grant_revision);
    }
    store
        .accounts
        .retain(|account, _| allowed.contains(account));
    let reported_events = store.provider.usage.events.len()
        + store
            .accounts
            .values()
            .map(|data| data.usage.events.len())
            .sum::<usize>();
    let data = if let Some(account) = account {
        store.accounts.entry(account.to_owned()).or_default()
    } else {
        &mut store.provider
    };
    data.prune_loads(now);
    if now.saturating_sub(store.rate.start_ms) >= RATE_WINDOW_MS {
        store.rate.start_ms = now;
        store.rate.count = 0;
    }

    let result = match action {
        Action::Load(loads) => {
            if store.rate.count >= MAX_REPORT_REQUESTS_PER_MINUTE {
                return Err(fail("rate_limited", "report request quota exceeded"));
            }
            let accepted = loads.len();
            for (model, percent) in loads {
                match percent {
                    Some(percent) => {
                        data.loads.insert(
                            model,
                            LoadEntry {
                                percent,
                                updated_at_ms: now,
                            },
                        );
                    }
                    None => {
                        data.loads.remove(&model);
                    }
                }
            }
            if data.loads.len() > MAX_REPORTED_MODELS {
                return Err(fail("rate_limited", "reported model limit exceeded"));
            }
            json!({ "accepted": accepted })
        }
        Action::Tag(tags) => {
            if store.rate.count >= MAX_REPORT_REQUESTS_PER_MINUTE {
                return Err(fail("rate_limited", "report request quota exceeded"));
            }
            let accepted = tags.len();
            for (model, tag) in tags {
                match tag {
                    Some(tag) => {
                        data.tags.insert(model, tag);
                    }
                    None => {
                        data.tags.remove(&model);
                    }
                }
            }
            if data.tags.len() > MAX_REPORTED_MODELS {
                return Err(fail("rate_limited", "reported model limit exceeded"));
            }
            json!({ "accepted": accepted })
        }
        Action::Usage(call) => {
            let digest = call
                .fingerprint()
                .map_err(|_| fail("unavailable", "plugin report fingerprint is unavailable"))?;
            if let Some(existing) = data.usage.events.get(&call.event_id) {
                if *existing != digest {
                    return Err(fail(
                        "conflict",
                        "event id was reported with different data",
                    ));
                }
                // Duplicate delivery: acknowledge without touching aggregates,
                // rate budget, or disk.
                return Ok(json!({ "duplicate": true }));
            }
            if store.rate.count >= MAX_REPORT_REQUESTS_PER_MINUTE {
                return Err(fail("rate_limited", "report request quota exceeded"));
            }
            if reported_events >= MAX_USAGE_EVENTS {
                return Err(fail("rate_limited", "usage event ledger is full"));
            }
            let new_model = !data.usage.models.contains_key(&call.model);
            if new_model && data.usage.models.len() >= MAX_REPORTED_MODELS {
                return Err(fail("rate_limited", "reported model limit exceeded"));
            }
            data.usage.events.insert(call.event_id.clone(), digest);
            data.usage.totals.record(&call, call.error);
            data.usage
                .models
                .entry(call.model.clone())
                .or_default()
                .record(&call, call.error);
            json!({ "duplicate": false })
        }
    };
    store.rate.count = store.rate.count.saturating_add(1);
    write_store(root, &plugin.manifest.id, &store)
        .map_err(|_| fail("unavailable", "plugin report storage is unavailable"))?;
    Ok(result)
}

/// Remove the stored report file for a plug-in (uninstall or disable).
pub(crate) fn clear(root: &Path, plugin_id: &str) -> anyhow::Result<()> {
    let path = report_path(root, plugin_id)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

/// Build the `plugin_reports` summary for `plugin status --json`. Only enabled
/// plug-ins with a current activation and matching revisions are shown; loads
/// past their TTL are filtered out.
pub(crate) fn status(
    root: &Path,
    plugins: &[LoadedPlugin],
) -> BTreeMap<String, PluginReportSummary> {
    let now = now_ms();
    let mut reports = BTreeMap::new();
    for plugin in plugins {
        if !plugin.record.enabled {
            continue;
        }
        let Ok(activation) = plugin.activation() else {
            continue;
        };
        let allow_load = activation.accepted.contains(CAP_LOAD);
        let allow_tag = activation.accepted.contains(CAP_TAG);
        let allow_usage = activation.accepted.contains(CAP_USAGE);
        if !(allow_load || allow_tag || allow_usage) {
            continue;
        }
        let Ok(path) = report_path(root, &plugin.manifest.id) else {
            continue;
        };
        let Ok(Some(store)) = read_store(&path) else {
            continue;
        };
        if store.install_revision != activation.install_revision
            || store.grant_revision != activation.grant_revision
        {
            continue;
        }
        let PluginAccountReport { loads, tags, usage } =
            store
                .provider
                .summary(now, allow_load, allow_tag, allow_usage);
        let allowed = super::store::account_report_scope(root, plugin)
            .map(|(_, accounts)| accounts)
            .unwrap_or_default();
        let accounts = store
            .accounts
            .iter()
            .filter(|(account, _)| allowed.contains(account))
            .filter_map(|(account, data)| {
                let summary = data.summary(now, allow_load, allow_tag, allow_usage);
                (!summary.loads.is_empty() || !summary.tags.is_empty() || !summary.usage.is_empty())
                    .then(|| (account.clone(), summary))
            })
            .collect::<BTreeMap<_, _>>();
        if loads.is_empty() && tags.is_empty() && usage.is_empty() && accounts.is_empty() {
            continue;
        }
        reports.insert(
            plugin.manifest.id.clone(),
            PluginReportSummary {
                loads,
                tags,
                usage,
                accounts,
            },
        );
    }
    reports
}
