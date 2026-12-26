use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, ensure};
use base64::Engine;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::platform::{ensure_owner_only_dir, write_owner_only};
use crate::plugin::{
    HealthRecord, HealthStatus, MANIFEST_FILE_NAME, PluginManifest, TurnTelemetry,
    validate_plugin_id,
};

const STATE_FILE: &str = "state.json";
const STATE_LOCK_FILE: &str = "state.lock";
const PIPELINE_GENERATION_FILE: &str = "generation";
const HEALTH_FILE: &str = "health.json";
const HEALTH_GENERATION_FILE: &str = "health.generation";
const TELEMETRY_FILE: &str = "telemetry.json";
const PROBE_BUDGET_FILE: &str = "probe_budget.json";
const PROBE_BUDGET_LOCK_FILE: &str = "probe_budget.lock";
const HTTP_TOOLS_BUDGET_FILE: &str = "http_tools_budget.json";
const HTTP_TOOLS_BUDGET_LOCK_FILE: &str = "http_tools_budget.lock";
const SECRETS_KEY_FILE: &str = "secrets.key";
const REDACTION_KEY_FILE: &str = "redaction.key";
const SECRETS_ENCRYPTION: &str = "aes-256-gcm";
const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 12;
const MAX_HEALTH_RECORDS: usize = 256;
const MAX_RECENT_TTFT: usize = 32;
/// Hard cap on one serialized auth session written through `host.auth.set`.
pub const MAX_AUTH_SESSION_BYTES: usize = 128 * 1024;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PluginRegistryState {
    #[serde(default)]
    pub plugins: BTreeMap<String, InstalledPluginRecord>,
    #[serde(default, skip_serializing_if = "super::tools::WebRoutes::is_empty")]
    pub web_routes: super::tools::WebRoutes,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct InstalledPluginRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<crate::plugin::negotiation::Activation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<InstalledPlanReceipt>,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "super::tools::HttpAccess::is_off")]
    pub tools_http_access: super::tools::HttpAccess,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_http_daily_calls: Option<u32>,
    pub source: String,
    pub installed_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixin_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixin_agent_id: Option<String>,
    #[serde(default)]
    pub settings: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct InstalledPlanReceipt {
    pub namespace: String,
    /// Versioned separately: an old and a staged installation can share metric
    /// history without exposing an uncommitted state migration to readers.
    #[serde(default)]
    pub(crate) state_generation: String,
    pub(crate) source_identity: String,
    pub(crate) source: String,
    pub(crate) bundle_digest: String,
    pub(crate) plan_digest: String,
    pub(crate) activation_digest: String,
    pub(crate) authorization: Value,
    pub(crate) scopes: BTreeMap<String, Value>,
}

pub(crate) fn bundle_digest(dir: &Path) -> anyhow::Result<String> {
    use ring::digest::{Context as Digest, SHA256};

    // Match the package's file count and size limits; bound empty directory traversal too.
    const MAX_FILES: usize = 512;
    const MAX_ENTRIES: usize = 4096;
    const MAX_BYTES: u64 = 32 * 1024 * 1024;

    ensure!(
        fs::symlink_metadata(dir)?.is_dir(),
        "invalid plugin directory"
    );
    let mut entries = BTreeMap::new();
    let mut total_bytes = 0;
    let mut files = 0;
    for entry in walkdir::WalkDir::new(dir).follow_links(false).min_depth(1) {
        let entry = entry?;
        ensure!(
            entries.len() < MAX_ENTRIES,
            "plugin has too many directory entries"
        );
        let rel = entry.path().strip_prefix(dir)?;
        let file_type = entry.file_type();
        let digest = if file_type.is_file() {
            files += 1;
            ensure!(files <= MAX_FILES, "plugin has too many files");
            let mut ctx = Digest::new(&SHA256);
            let mut file = fs::File::open(entry.path())?.take(MAX_BYTES - total_bytes + 1);
            let mut chunk = [0_u8; 8192];
            loop {
                let bytes = file.read(&mut chunk)?;
                if bytes == 0 {
                    break;
                }
                total_bytes += bytes as u64;
                ensure!(
                    total_bytes <= MAX_BYTES,
                    "plugin exceeds maximum unpacked size"
                );
                ctx.update(&chunk[..bytes]);
            }
            Some(ctx.finish())
        } else {
            ensure!(
                file_type.is_dir(),
                "invalid entry in installed plugin bundle"
            );
            None
        };
        entries.insert(rel.as_os_str().to_owned(), digest);
    }
    let mut tree = Digest::new(&SHA256);
    for (rel, digest) in entries {
        tree.update(rel.as_encoded_bytes());
        // NUL cannot appear in a filesystem path; the fixed-size file hash is unambiguous.
        tree.update(&[0, u8::from(digest.is_some())]);
        if let Some(digest) = digest {
            tree.update(digest.as_ref());
        }
    }
    Ok(tree
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub(crate) fn validate_plan_receipt(
    dir: &Path,
    manifest: &PluginManifest,
    record: &InstalledPluginRecord,
) -> anyhow::Result<()> {
    let Some(receipt) = &record.plan else {
        ensure!(
            manifest.extensions.is_empty()
                && record
                    .activation
                    .as_ref()
                    .is_none_or(|a| !a.accepted.contains("extensions.plan@1")),
            "missing approved extension plan"
        );
        return Ok(());
    };
    ensure!(
        receipt.source == record.source
            && !receipt.namespace.is_empty()
            && receipt.scopes.len() == manifest.extensions.len()
            && manifest
                .extensions
                .iter()
                .all(|e| receipt.scopes.contains_key(&e.id))
            && receipt.activation_digest
                == super::sha256_hex(&serde_json::to_vec(&record.activation)?)
            && receipt.bundle_digest == bundle_digest(dir)?,
        "installed plugin plan receipt is stale"
    );
    Ok(())
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TelemetryStore {
    #[serde(default)]
    pub targets: BTreeMap<String, TargetTelemetryStats>,
    #[serde(default)]
    pub total_masked: u64,
    #[serde(default)]
    pub total_restored: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TargetTelemetryStats {
    pub provider_id: String,
    pub model_id: String,
    pub requests: u64,
    pub errors: u64,
    pub empty_replies: u64,
    pub consecutive_failures: u32,
    pub ttft_sum_ms: u64,
    pub ttft_samples: u64,
    pub total_ms_sum: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub last_updated_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reported_model: Option<String>,
    #[serde(default)]
    pub recent_ttft_ms: VecDeque<u64>,
}

impl TargetTelemetryStats {
    pub fn avg_ttft_ms(&self) -> Option<u64> {
        self.ttft_sum_ms.checked_div(self.ttft_samples)
    }

    pub fn p95_ttft_ms(&self) -> Option<u64> {
        if self.recent_ttft_ms.is_empty() {
            return None;
        }
        let mut sorted: Vec<u64> = self.recent_ttft_ms.iter().copied().collect();
        sorted.sort_unstable();
        let idx = ((sorted.len() * 95) / 100).min(sorted.len() - 1);
        Some(sorted[idx])
    }

    pub fn avg_tpot_tok_per_sec(&self) -> Option<f64> {
        if self.output_tokens == 0 || self.total_ms_sum == 0 {
            return None;
        }
        Some((self.output_tokens as f64 * 1000.0) / (self.total_ms_sum as f64))
    }

    pub fn cache_hit_ratio(&self) -> Option<f64> {
        let denom = self.input_tokens + self.cached_tokens;
        if denom == 0 {
            return None;
        }
        Some(self.cached_tokens as f64 / denom as f64)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct ProbeBudgetState {
    day: String,
    #[serde(default)]
    counts: BTreeMap<String, u32>,
}

#[derive(Deserialize, Serialize)]
struct EncryptedSecretBox {
    encryption: String,
    nonce: String,
    ciphertext: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    expires_at_ms: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    account_epochs: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct LoadedPlugin {
    pub manifest: PluginManifest,
    pub record: InstalledPluginRecord,
    pub dir: PathBuf,
    pub data_dir: PathBuf,
}

impl LoadedPlugin {
    pub fn activation(&self) -> anyhow::Result<&crate::plugin::negotiation::Activation> {
        self.record
            .activation
            .as_ref()
            .filter(|_| self.manifest.schema_version == 2)
            .context("v2 plugin is not activated")
    }
    pub fn allows(&self, capability: &str) -> bool {
        self.manifest.schema_version == 1
            || self
                .activation()
                .is_ok_and(|a| a.accepted.contains(capability))
    }
    pub fn credential_key(&self, purpose: &str) -> anyhow::Result<String> {
        crate::plugin::negotiation::credential_key(
            &self.manifest,
            purpose,
            &effective_settings(&self.manifest, &self.record.settings),
        )
    }
    pub fn credential_keys(
        &self,
        method: &str,
    ) -> anyhow::Result<std::collections::BTreeSet<String>> {
        self.activation()?
            .credentials
            .get(method)
            .into_iter()
            .flatten()
            .map(|key| self.credential_key(key))
            .collect()
    }
    /// Hold this guard across a local side effect; never across an RPC or network request.
    pub fn effect_guard(&self, root: &Path) -> anyhow::Result<Option<fs::File>> {
        if self.manifest.schema_version == 1 {
            return Ok(None);
        }
        let lock = lock_state(root)?;
        self.check_current(root)?;
        Ok(Some(lock))
    }
    pub fn check_current(&self, root: &Path) -> anyhow::Result<()> {
        if self.manifest.schema_version == 1 {
            return Ok(());
        }
        let expected = self.activation()?;
        let current = load_state(root)?.plugins.remove(&self.manifest.id);
        anyhow::ensure!(
            current.is_some_and(|r| r.enabled
                && r.activation.as_ref() == Some(expected)
                && r.tools_http_access == self.record.tools_http_access
                && r.tools_http_daily_calls == self.record.tools_http_daily_calls
                && r.plan == self.record.plan),
            "stale_activation: plugin was removed, changed, or disabled"
        );
        Ok(())
    }
}
/// Bounded host events only. Never log plug-in stdout, stderr, settings, URLs or credentials.
#[derive(Deserialize, Serialize)]
pub struct LifecycleEvent {
    pub timestamp_ms: u64,
    pub stage: String,
    /// Set only for `host.log@1` events: level, whitelisted diagnostic code and the
    /// parent handler method. Never caller-supplied free text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
}
pub fn lifecycle_events(root: &Path, id: &str) -> anyhow::Result<Vec<LifecycleEvent>> {
    validate_plugin_id(id)?;
    let path = root.join("events").join(format!("{id}.json"));
    match fs::read(path) {
        Ok(b) => Ok(serde_json::from_slice(&b)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}
fn append_lifecycle(root: &Path, id: &str, event: LifecycleEvent) -> anyhow::Result<()> {
    validate_plugin_id(id)?;
    let path = root.join("events").join(format!("{id}.json"));
    ensure_owner_only_dir(&root.join("events"))?;
    let _guard = crate::platform::oauth::lock_oauth(&path)?;
    let mut events = lifecycle_events(root, id)?;
    events.push(event);
    if events.len() > 32 {
        events.drain(..events.len() - 32);
    }
    write_owner_only(&path, &serde_json::to_vec(&events)?)
}
pub fn record_lifecycle(root: &Path, id: &str, stage: &'static str) -> anyhow::Result<()> {
    append_lifecycle(
        root,
        id,
        LifecycleEvent {
            timestamp_ms: now_ms(),
            stage: stage.into(),
            level: None,
            code: None,
            method: None,
        },
    )
}
/// Bounded per-install diagnostic event emitted through `host.log@1`. Only host-controlled
/// metadata (level, whitelisted code, parent handler method) is stored; never caller text.
pub(super) fn record_plugin_log(
    root: &Path,
    id: &str,
    level: &str,
    code: &str,
    method: &str,
) -> anyhow::Result<()> {
    append_lifecycle(
        root,
        id,
        LifecycleEvent {
            timestamp_ms: now_ms(),
            stage: "plugin_log".into(),
            level: Some(level.into()),
            code: Some(code.into()),
            method: Some(method.into()),
        },
    )
}
pub fn observer_drops(root: &Path) -> anyhow::Result<u64> {
    match fs::read(root.join("observer-drops.json")) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e.into()),
    }
}
pub fn add_observer_drops(root: &Path, delta: u64) -> anyhow::Result<()> {
    let path = root.join("observer-drops.json");
    let _lock = crate::platform::oauth::lock_oauth(&path)?;
    write_owner_only(
        &path,
        &serde_json::to_vec(&observer_drops(root)?.saturating_add(delta))?,
    )
}
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub fn root() -> anyhow::Result<PathBuf> {
    let config = std::path::absolute(crate::config::stored_config_path())?;
    Ok(config
        .parent()
        .context("Mixin config path has no parent")?
        .join("native-plugins"))
}

pub fn installed_dir(root: &Path, id: &str) -> anyhow::Result<PathBuf> {
    validate_plugin_id(id)?;
    Ok(root.join("installed").join(id))
}

pub fn data_dir(root: &Path, id: &str) -> anyhow::Result<PathBuf> {
    validate_plugin_id(id)?;
    Ok(root.join("data").join(id))
}

pub(crate) fn installation_data_dir(
    root: &Path,
    manifest: &PluginManifest,
    record: &InstalledPluginRecord,
) -> anyhow::Result<PathBuf> {
    if !manifest.extensions.is_empty() {
        let receipt = record
            .plan
            .as_ref()
            .context("missing installation receipt")?;
        return Ok(root
            .join("extension-data")
            .join(super::sha256_hex(receipt.namespace.as_bytes())));
    }
    data_dir(root, &manifest.id)
}

pub fn lock_state(root: &Path) -> anyhow::Result<fs::File> {
    ensure_owner_only_dir(root)?;
    let lock_path = root.join(STATE_LOCK_FILE);
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open plugin registry lock {}", lock_path.display()))?;
    let _ = crate::platform::set_owner_only_mode(&lock_path);
    crate::platform::lock_exclusive(&lock_file).context("acquire plugin registry lock")?;
    Ok(lock_file)
}

pub fn load_state(root: &Path) -> anyhow::Result<PluginRegistryState> {
    let path = root.join(STATE_FILE);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PluginRegistryState::default());
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))
}

pub fn save_state(root: &Path, state: &PluginRegistryState) -> anyhow::Result<()> {
    commit_registry(root, state)?;
    touch_pipeline_generation(root)
}

/// A failed reload notification must not roll back the package after publishing
/// a registry pointer to the new package and its state generation.
pub(crate) fn commit_registry(root: &Path, state: &PluginRegistryState) -> anyhow::Result<()> {
    ensure_owner_only_dir(root)?;
    let bytes = serde_json::to_vec_pretty(state)?;
    write_owner_only(&root.join(STATE_FILE), &bytes)
}

pub fn mutate_state<T>(
    root: &Path,
    mutation: impl FnOnce(&mut PluginRegistryState) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let _lock = lock_state(root)?;
    let mut state = load_state(root)?;
    let result = mutation(&mut state)?;
    save_state(root, &state)?;
    Ok(result)
}

pub fn touch_pipeline_generation(root: &Path) -> anyhow::Result<()> {
    ensure_owner_only_dir(root)?;
    let token = crate::gateway_access::generate_gateway_api_key()?;
    write_owner_only(&root.join(PIPELINE_GENERATION_FILE), token.as_bytes())
}

pub fn read_pipeline_generation(root: &Path) -> Option<String> {
    fs::read_to_string(root.join(PIPELINE_GENERATION_FILE))
        .ok()
        .map(|s| s.trim().to_owned())
}

pub fn touch_health_generation(root: &Path) -> anyhow::Result<()> {
    ensure_owner_only_dir(root)?;
    let token = crate::gateway_access::generate_gateway_api_key()?;
    write_owner_only(&root.join(HEALTH_GENERATION_FILE), token.as_bytes())
}

pub fn read_health_generation(root: &Path) -> Option<String> {
    fs::read_to_string(root.join(HEALTH_GENERATION_FILE))
        .ok()
        .map(|s| s.trim().to_owned())
}

/// Check a standalone manifest against the current host before preparing a package.
pub fn load_manifest(plugin_dir: &Path) -> anyhow::Result<PluginManifest> {
    let manifest = read_package_manifest(plugin_dir)?;
    crate::plugin::negotiation::check_host_requirements(&manifest)?;
    Ok(manifest)
}

// Installed packages retain their recorded API. Staged packages negotiate against
// the actual grants later, when an offer can distinguish a missing permission.
pub(super) fn read_package_manifest(plugin_dir: &Path) -> anyhow::Result<PluginManifest> {
    let path = plugin_dir.join(MANIFEST_FILE_NAME);
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("read plugin manifest {}", path.display()))?;
    let mut raw: Value = serde_json::from_str(&raw)
        .with_context(|| format!("parse plugin manifest {}", path.display()))?;
    // Extension names were unknown and ignored by schema 1. Do not reinterpret legacy data.
    if raw["schema_version"] == 1
        && let Some(obj) = raw.as_object_mut()
    {
        if let Some(d) = obj.get_mut("declarative").and_then(Value::as_object_mut) {
            d.remove("setting_bindings");
        }
        if let Some(provider) = obj
            .get_mut("capabilities")
            .and_then(|v| v.get_mut("provider"))
            .and_then(Value::as_object_mut)
        {
            provider.remove("credential_purpose");
        }
        for name in ["plugin_api", "requires", "optional"] {
            obj.remove(name);
        }
        if let Some(p) = obj.get_mut("permissions").and_then(Value::as_object_mut) {
            p.remove("upstream_origins");
            p.remove("auth_origins");
            p.remove("credentials");
        }
        if let Some(actions) = obj
            .get_mut("ui")
            .and_then(|v| v.get_mut("actions"))
            .and_then(Value::as_array_mut)
        {
            for a in actions.iter_mut().filter_map(Value::as_object_mut) {
                a.remove("binding");
                a.remove("input_schema");
            }
        }
    }
    let manifest: PluginManifest = serde_json::from_value(raw)
        .with_context(|| format!("parse plugin manifest {}", path.display()))?;
    manifest.validate()?;
    Ok(manifest)
}

pub fn load_installed_plugins(root: &Path) -> anyhow::Result<Vec<LoadedPlugin>> {
    load_installed_plugins_with_missing(root, |_, _| {})
}

pub(crate) fn load_installed_plugins_with_missing(
    root: &Path,
    mut missing_disabled: impl FnMut(String, &InstalledPluginRecord),
) -> anyhow::Result<Vec<LoadedPlugin>> {
    let state = load_state(root)?;
    let mut loaded = Vec::with_capacity(state.plugins.len());
    for (id, record) in state.plugins {
        let dir = installed_dir(root, &id)?;
        let legacy_policy = record
            .activation
            .as_ref()
            .is_some_and(|a| a.accepted.contains("declarative.rules@1"));
        let required = record.enabled
            && (record.plan.is_some()
                || legacy_policy
                || record.activation.as_ref().is_some_and(|a| {
                    a.accepted.contains("extensions.plan@1")
                        || a.accepted.contains("privacy.detect@1")
                }));
        if !dir.join(MANIFEST_FILE_NAME).is_file() {
            if required
                && record.plan.is_some()
                && dir
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                anyhow::bail!(
                    "mandatory plugin policy {id} is missing. Restore the approved package with `plugin update {id}`"
                );
            }
            ensure!(!required, "mandatory plugin policy {id} is missing");
            if !record.enabled
                && dir
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                missing_disabled(id, &record);
            }
            continue;
        }
        match read_package_manifest(&dir) {
            Ok(manifest)
                if manifest.id == id
                    && (!(record.enabled && legacy_policy)
                        || manifest.schema_version == 2 && manifest.declarative.is_some()) =>
            {
                if validate_registry_plan(&dir, &manifest, &record)? {
                    let data_dir = installation_data_dir(root, &manifest, &record)?;
                    loaded.push(LoadedPlugin {
                        manifest,
                        record,
                        dir,
                        data_dir,
                    });
                }
            }
            Ok(manifest) => {
                ensure!(!required, "mandatory plugin policy {id} has changed");
                tracing::warn!(
                    expected = %id,
                    actual = %manifest.id,
                    "skipping native plugin with mismatched manifest id"
                );
            }
            Err(error) if required => {
                return Err(error)
                    .with_context(|| format!("mandatory plugin policy {id} is invalid"));
            }
            Err(error) => {
                tracing::warn!(
                    plugin_id = %id,
                    error = %format!("{error:#}"),
                    "skipping native plugin with invalid manifest"
                );
            }
        }
    }
    Ok(loaded)
}

// An invalid approval is blocking only while the installation is enabled.
fn validate_registry_plan(
    dir: &Path,
    manifest: &PluginManifest,
    record: &InstalledPluginRecord,
) -> anyhow::Result<bool> {
    match validate_plan_receipt(dir, manifest, record) {
        Ok(()) => Ok(true),
        Err(error) if record.enabled => {
            Err(error).with_context(|| format!("invalid approved plugin plan for {}", manifest.id))
        }
        Err(error) => {
            tracing::warn!(
                plugin_id = %manifest.id,
                error = %format!("{error:#}"),
                "skipping disabled plugin with invalid plan"
            );
            Ok(false)
        }
    }
}

pub fn load_plugin(root: &Path, id: &str) -> anyhow::Result<LoadedPlugin> {
    validate_plugin_id(id)?;
    let state = load_state(root)?;
    let record = state
        .plugins
        .get(id)
        .cloned()
        .with_context(|| format!("native plugin `{id}` is not installed"))?;
    let dir = installed_dir(root, id)?;
    let manifest = read_package_manifest(&dir)?;
    ensure!(
        manifest.id == id,
        "plugin manifest id `{}` does not match `{id}`",
        manifest.id
    );
    validate_plan_receipt(&dir, &manifest, &record)?;
    let data_dir = installation_data_dir(root, &manifest, &record)?;
    Ok(LoadedPlugin {
        manifest,
        record,
        dir,
        data_dir,
    })
}

pub fn effective_settings(
    manifest: &PluginManifest,
    stored: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut merged = BTreeMap::new();
    for field in &manifest.settings_schema {
        if field.kind == crate::plugin::SettingFieldKind::Secret {
            continue;
        }
        if let Some(value) = stored.get(&field.key) {
            merged.insert(field.key.clone(), value.clone());
        } else if let Some(default) = &field.default {
            merged.insert(field.key.clone(), default.clone());
        }
    }
    for (key, value) in stored {
        merged.entry(key.clone()).or_insert_with(|| value.clone());
    }
    merged
}

pub fn load_plugin_secrets(root: &Path, id: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let mut values = load_secret_values(root, id)?;
    values.retain(|key, _| !key.starts_with('@'));
    Ok(values)
}

fn load_secret_values(root: &Path, id: &str) -> anyhow::Result<BTreeMap<String, String>> {
    validate_plugin_id(id)?;
    let path = root.join("secrets").join(format!("{id}.json"));
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let boxed: EncryptedSecretBox =
        serde_json::from_str(&raw).context("parse encrypted plugin secrets")?;
    ensure!(
        boxed.encryption == SECRETS_ENCRYPTION,
        "unsupported plugin secret encryption: {}",
        boxed.encryption
    );
    let key_bytes = ensure_key_file(&root.join(SECRETS_KEY_FILE))?;
    let nonce_bytes = base64::engine::general_purpose::STANDARD
        .decode(boxed.nonce.as_bytes())
        .context("decode plugin secret nonce")?;
    ensure!(
        nonce_bytes.len() == NONCE_BYTES,
        "invalid secret nonce size"
    );
    let mut ciphertext = base64::engine::general_purpose::STANDARD
        .decode(boxed.ciphertext.as_bytes())
        .context("decode plugin secret ciphertext")?;
    let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
        .map_err(|_| anyhow!("construct plugin secret key"))?;
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(&nonce_bytes)
        .map_err(|_| anyhow!("construct secret nonce"))?;
    let plaintext = key
        .open_in_place(nonce, Aad::from(id.as_bytes()), &mut ciphertext)
        .map_err(|_| anyhow!("decrypt plugin secrets for `{id}`"))?;
    serde_json::from_slice(plaintext).context("parse decrypted plugin secrets")
}

fn read_secret_box(root: &Path, id: &str) -> anyhow::Result<Option<EncryptedSecretBox>> {
    validate_plugin_id(id)?;
    let path = root.join("secrets").join(format!("{id}.json"));
    match fs::read(path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).context("invalid credential store")?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
/// The encryption nonce already changes on *every* atomic namespace write. It is an
/// opaque revision, not derived from the plaintext. Namespace-wide conflicts are conservative.
#[derive(Clone)]
pub struct CredentialSnapshot {
    pub revision: Option<String>,
    pub expires_at_ms: Option<u64>,
    pub(crate) account_epoch: Option<String>,
}
pub fn credential_snapshot(root: &Path, id: &str, key: &str) -> anyhow::Result<CredentialSnapshot> {
    let boxed = read_secret_box(root, id)?;
    Ok(CredentialSnapshot {
        revision: boxed.as_ref().map(|b| b.nonce.clone()),
        expires_at_ms: boxed
            .as_ref()
            .and_then(|b| b.expires_at_ms.get(key).copied()),
        account_epoch: boxed.and_then(|b| b.account_epochs.get(key).cloned()),
    })
}
// The slot epoch survives rotation and extension updates. An explicit sign-in or
// manual credential replacement starts a new epoch without disclosing identity.
pub(crate) fn checkin_account_ref(id: &str, key: &str, snapshot: &CredentialSnapshot) -> String {
    slot_account_ref(id, key, snapshot.account_epoch.as_deref())
}

fn slot_account_ref(id: &str, key: &str, epoch: Option<&str>) -> String {
    let epoch = epoch.unwrap_or("legacy");
    let digest = super::sha256_hex(format!("mixin.checkin\0{id}\0{key}\0{epoch}").as_bytes());
    format!("acct_{}", &digest[..32])
}

pub(crate) fn account_report_scope(
    root: &Path,
    plugin: &LoadedPlugin,
) -> anyhow::Result<(Option<String>, Vec<String>)> {
    if !plugin.allows("host.reports.accounts@1") {
        return Ok((None, Vec::new()));
    }
    let id = &plugin.manifest.id;
    let primary = plugin
        .manifest
        .capabilities
        .provider
        .as_ref()
        .and_then(|provider| provider.credential_purpose.as_deref())
        .map(|purpose| plugin.credential_key(purpose))
        .transpose()?;
    let path = root.join("secrets").join(format!("{id}.json"));
    let _lock = crate::platform::oauth::lock_oauth(&path)?;
    let values = load_secret_values(root, id)?;
    let epochs = read_secret_box(root, id)?
        .map(|boxed| boxed.account_epochs)
        .unwrap_or_default();
    let mut refs = Vec::new();
    let mut active = None;
    for slot in plugin.credential_keys("host.reports.accounts")? {
        let archive_prefix = format!("@profile/{slot}/");
        for (key, value) in values
            .iter()
            .filter(|(key, _)| *key == &slot || key.starts_with(&archive_prefix))
        {
            if value.trim().is_empty() {
                continue;
            }
            let account = slot_account_ref(id, &slot, epochs.get(key).map(String::as_str));
            if key == &slot && (active.is_none() || primary.as_ref() == Some(&slot)) {
                active = Some(account.clone());
            }
            refs.push(account);
        }
    }
    refs.sort_unstable();
    refs.dedup();
    ensure!(
        refs.len() <= MAX_REPORT_ACCOUNTS,
        "report account scope exceeds 64 profiles"
    );
    Ok((active, refs))
}

pub(crate) struct SeatCredential {
    pub key: String,
    pub value: String,
    pub snapshot: CredentialSnapshot,
}

fn pool_slots(
    plugin: &LoadedPlugin,
    method: &str,
) -> anyhow::Result<std::collections::BTreeSet<String>> {
    plugin.activation()?.permits("provider.account_pool@1")?;
    let allowed = plugin.credential_keys("provider.account_pool")?;
    Ok(plugin
        .credential_keys(method)?
        .intersection(&allowed)
        .cloned()
        .collect())
}

fn seat_slot<'a>(keys: &'a std::collections::BTreeSet<String>, stored: &str) -> Option<&'a str> {
    let slot = stored
        .strip_prefix("@profile/")
        .and_then(|rest| rest.split_once('/'))
        .map(|(slot, _)| slot)
        .unwrap_or(stored);
    keys.get(slot).map(String::as_str)
}

pub(crate) fn provider_account_seats(
    root: &Path,
    plugin: &LoadedPlugin,
    method: &str,
) -> anyhow::Result<Vec<Value>> {
    let id = &plugin.manifest.id;
    let keys = pool_slots(plugin, method)?;
    let path = root.join("secrets").join(format!("{id}.json"));
    let _lock = crate::platform::oauth::lock_oauth(&path)?;
    let values = load_secret_values(root, id)?;
    let boxed = read_secret_box(root, id)?;
    let renewable = if plugin.allows("auth.refresh@1") {
        plugin.credential_keys("auth.refresh")?
    } else {
        Default::default()
    };
    let now = now_ms();
    let mut seats = Vec::new();
    for (stored, value) in &values {
        let Some(slot) = seat_slot(&keys, stored).filter(|_| !value.trim().is_empty()) else {
            continue;
        };
        let epoch = boxed
            .as_ref()
            .and_then(|data| data.account_epochs.get(stored))
            .map(String::as_str);
        let expires = boxed
            .as_ref()
            .and_then(|data| data.expires_at_ms.get(stored))
            .copied();
        let enabled = expires.is_none_or(|expires_at| expires_at > now) || renewable.contains(slot);
        seats.push(
            serde_json::json!({"account_ref":slot_account_ref(id, slot, epoch),
            "selected": stored == slot, "expires_at_ms": expires, "enabled": enabled}),
        );
    }
    Ok(seats)
}

pub(crate) fn resolve_seat(
    root: &Path,
    plugin: &LoadedPlugin,
    method: &str,
    account: &str,
) -> anyhow::Result<SeatCredential> {
    ensure!(
        account.len() == 37
            && account
                .strip_prefix("acct_")
                .is_some_and(|id| id.bytes().all(|byte| byte.is_ascii_hexdigit())),
        "invalid account seat"
    );
    let id = &plugin.manifest.id;
    let keys = pool_slots(plugin, method)?;
    let path = root.join("secrets").join(format!("{id}.json"));
    let _lock = crate::platform::oauth::lock_oauth(&path)?;
    let values = load_secret_values(root, id)?;
    let boxed = read_secret_box(root, id)?;
    let (stored, key, value) = find_seat(id, &keys, &values, boxed.as_ref(), account)?;
    let snapshot = CredentialSnapshot {
        revision: boxed.as_ref().map(|box_| box_.nonce.clone()),
        expires_at_ms: boxed
            .as_ref()
            .and_then(|data| data.expires_at_ms.get(stored))
            .copied(),
        account_epoch: boxed
            .as_ref()
            .and_then(|data| data.account_epochs.get(stored))
            .cloned(),
    };
    Ok(SeatCredential {
        key: key.to_owned(),
        value: value.to_owned(),
        snapshot,
    })
}

fn find_seat<'a>(
    id: &str,
    keys: &'a std::collections::BTreeSet<String>,
    values: &'a BTreeMap<String, String>,
    boxed: Option<&EncryptedSecretBox>,
    account: &str,
) -> anyhow::Result<(&'a str, &'a str, &'a str)> {
    values
        .iter()
        .filter_map(|(stored, value)| {
            let key = seat_slot(keys, stored)?;
            let epoch = boxed
                .and_then(|data| data.account_epochs.get(stored))
                .map(String::as_str);
            (!value.trim().is_empty() && slot_account_ref(id, key, epoch) == account).then_some((
                stored.as_str(),
                key,
                value.as_str(),
            ))
        })
        .next()
        .context("permission_denied: account seat is unavailable")
}

pub(crate) fn commit_seat_refresh(
    root: &Path,
    plugin: &LoadedPlugin,
    account: &str,
    expected: &SeatCredential,
    response: &Value,
    deadline: u64,
) -> anyhow::Result<()> {
    let (next, expiry) = parse_credential_update(&expected.key, &expected.snapshot, response)?;
    let _state = plugin.effect_guard(root)?;
    let id = &plugin.manifest.id;
    let path = root.join("secrets").join(format!("{id}.json"));
    let _lock = crate::platform::oauth::lock_oauth(&path)?;
    let mut values = load_secret_values(root, id)?;
    let boxed = read_secret_box(root, id)?;
    let keys = pool_slots(plugin, "auth.refresh")?;
    let (stored, _, current) = find_seat(id, &keys, &values, boxed.as_ref(), account)?;
    let now = now_ms();
    ensure!(
        now < deadline && expiry.is_none_or(|expiry| now < expiry),
        "expired seat refresh"
    );
    ensure!(
        current == expected.value,
        "conflict: account seat changed during refresh"
    );
    let stored = stored.to_owned();
    let (mut expires, epochs) = boxed
        .map(|data| (data.expires_at_ms, data.account_epochs))
        .unwrap_or_default();
    values.insert(stored.clone(), next.to_owned());
    if let Some(expiry) = expiry {
        expires.insert(stored, expiry);
    } else {
        expires.remove(&stored);
    }
    save_plugin_secrets(root, id, &values, expires, epochs)
}
pub fn commit_credential(
    root: &Path,
    plugin: &LoadedPlugin,
    key: &str,
    method: &str,
    snapshot: &CredentialSnapshot,
    result: Value,
    deadline: u64,
) -> anyhow::Result<()> {
    ensure!(
        plugin.credential_keys(method)?.contains(key),
        "permission_denied: undeclared credential write"
    );
    let (value, expiry) = parse_credential_update(key, snapshot, &result)?;
    let _state = lock_state(root)?;
    plugin.check_current(root)?;
    let id = &plugin.manifest.id;
    let path = root.join("secrets").join(format!("{id}.json"));
    let _secret = crate::platform::oauth::lock_oauth(&path)?;
    let boxed = read_secret_box(root, id)?;
    ensure!(
        boxed.as_ref().map(|b| &b.nonce) == snapshot.revision.as_ref(),
        "conflict: credential changed during authorization"
    );
    let now = now_ms();
    ensure!(
        now < deadline && expiry.is_none_or(|v| v > now),
        "expired credential transaction"
    );
    let mut values = load_secret_values(root, id)?;
    values.insert(key.into(), value.into());
    let (mut expires, mut epochs) = boxed
        .map(|b| (b.expires_at_ms, b.account_epochs))
        .unwrap_or_default();
    if matches!(method, "auth.complete" | "auth.callback") {
        epochs.insert(key.into(), uuid::Uuid::new_v4().to_string());
    }
    if let Some(ts) = expiry {
        expires.insert(key.into(), ts);
    } else {
        expires.remove(key);
    }
    save_plugin_secrets(root, id, &values, expires, epochs)
}

pub(crate) fn parse_credential_update<'a>(
    key: &str,
    snapshot: &CredentialSnapshot,
    result: &'a Value,
) -> anyhow::Result<(&'a str, Option<u64>)> {
    let update = &result["credential_update"];
    ensure!(
        update["key"].as_str() == Some(key)
            && update.get("expected_revision") == Some(&serde_json::json!(snapshot.revision)),
        "conflict: credential transaction does not match"
    );
    let value = update["value"]
        .as_str()
        .filter(|v| !v.is_empty() && v.len() <= 128 * 1024)
        .context("invalid credential update")?;
    let expiry = match update.get("expires_at_ms") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().context("invalid credential expiry")?),
    };
    Ok((value, expiry))
}

/// Non-blocking exclusive lock shared with `auth.refresh` for the same
/// `auth-transactions/<plugin>.<key>` transaction file. Returns `None` while another
/// host call or process holds it so reverse callers can report a retryable conflict.
pub fn try_lock_auth_transaction(
    root: &Path,
    id: &str,
    key: &str,
) -> anyhow::Result<Option<fs::File>> {
    validate_plugin_id(id)?;
    ensure!(
        !key.is_empty() && key.len() <= 128,
        "invalid credential key"
    );
    let path = root
        .join("auth-transactions")
        .join(format!("{id}.{key}"))
        .with_extension("lock");
    try_lock_plugin_file(&path)
}

/// Check-in owns its own lease, so a billing request cannot delay auth refresh
/// on the inference path. Credential epochs still guard result persistence.
pub(crate) fn try_lock_checkin(root: &Path, id: &str) -> anyhow::Result<Option<fs::File>> {
    validate_plugin_id(id)?;
    let path = root.join("account-checkins").join(format!("{id}.lock"));
    try_lock_plugin_file(&path)
}

fn try_lock_plugin_file(path: &Path) -> anyhow::Result<Option<fs::File>> {
    use fs2::FileExt;
    let parent = path
        .parent()
        .context("plugin lock has no parent directory")?;
    fs::create_dir_all(parent)?;
    crate::platform::restrict_owner_only_dir(parent)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    crate::platform::set_owner_only_mode_on(&file)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error).context("lock plugin transaction"),
    }
}

/// Pairs the owning call's liveness check with the gate its cancellation path takes.
/// The write holds `gate` only around the final liveness check and persistence, never
/// while waiting for the state or secret file locks.
pub struct CredentialCommit<'a, F> {
    pub active: F,
    pub gate: &'a std::sync::Mutex<()>,
}

/// Replaces one granted session value under the caller's held transaction lock. The
/// installation/grant revision and the credential revision captured at lock time must
/// still match; expiry metadata for the key is cleared so a fresh session is not
/// rotated by the host ahead of its own lifetime. `commit` serializes the final
/// liveness check and write with cancellation.
pub fn replace_credential(
    root: &Path,
    plugin: &LoadedPlugin,
    key: &str,
    method: &str,
    expected: &CredentialSnapshot,
    value: String,
    commit: CredentialCommit<'_, impl FnOnce() -> bool>,
) -> anyhow::Result<CredentialSnapshot> {
    ensure!(
        plugin.credential_keys(method)?.contains(key),
        "permission_denied: undeclared credential write"
    );
    ensure!(
        !value.is_empty() && value.len() <= MAX_AUTH_SESSION_BYTES,
        "invalid_input: credential value"
    );
    let _state = lock_state(root)?;
    plugin.check_current(root)?;
    let id = &plugin.manifest.id;
    let path = root.join("secrets").join(format!("{id}.json"));
    let _secret = crate::platform::oauth::lock_oauth(&path)?;
    let boxed = read_secret_box(root, id)?;
    ensure!(
        boxed.as_ref().map(|b| &b.nonce) == expected.revision.as_ref(),
        "conflict: credential changed during transaction"
    );
    let CredentialCommit { active, gate } = commit;
    let _commit = gate
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure!(active(), "expired credential transaction");
    let mut values = load_secret_values(root, id)?;
    let previously_configured = values.insert(key.into(), value).is_some();
    let (mut expires, mut epochs) = boxed
        .map(|b| (b.expires_at_ms, b.account_epochs))
        .unwrap_or_default();
    if !previously_configured {
        epochs.insert(key.into(), uuid::Uuid::new_v4().to_string());
    }
    expires.remove(key);
    save_plugin_secrets(root, id, &values, expires, epochs)?;
    credential_snapshot(root, id, key)
}

/// Removes one granted session value under the caller's held transaction lock with
/// the same revision CAS as [`replace_credential`].
pub fn remove_credential(
    root: &Path,
    plugin: &LoadedPlugin,
    key: &str,
    method: &str,
    expected: &CredentialSnapshot,
    commit: CredentialCommit<'_, impl FnOnce() -> bool>,
) -> anyhow::Result<CredentialSnapshot> {
    ensure!(
        plugin.credential_keys(method)?.contains(key),
        "permission_denied: undeclared credential write"
    );
    let _state = lock_state(root)?;
    plugin.check_current(root)?;
    let id = &plugin.manifest.id;
    let path = root.join("secrets").join(format!("{id}.json"));
    let _secret = crate::platform::oauth::lock_oauth(&path)?;
    let boxed = read_secret_box(root, id)?;
    ensure!(
        boxed.as_ref().map(|b| &b.nonce) == expected.revision.as_ref(),
        "conflict: credential changed during transaction"
    );
    let CredentialCommit { active, gate } = commit;
    let _commit = gate
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure!(active(), "expired credential transaction");
    if let Some(boxed) = boxed {
        let mut values = load_secret_values(root, id)?;
        values.remove(key);
        let mut expires = boxed.expires_at_ms;
        let mut epochs = boxed.account_epochs;
        expires.remove(key);
        epochs.remove(key);
        save_plugin_secrets(root, id, &values, expires, epochs)?;
    }
    credential_snapshot(root, id, key)
}

pub fn update_plugin_secrets(
    root: &Path,
    id: &str,
    update: impl FnOnce(&mut BTreeMap<String, String>) -> bool,
) -> anyhow::Result<BTreeMap<String, String>> {
    validate_plugin_id(id)?;
    let path = root.join("secrets").join(format!("{id}.json"));
    let _lock = crate::platform::oauth::lock_oauth(&path)?;
    let mut secrets = load_secret_values(root, id)?;
    let archived: BTreeMap<_, _> = secrets
        .iter()
        .filter(|(key, _)| key.starts_with('@'))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    secrets.retain(|key, _| !key.starts_with('@'));
    let original = secrets.clone();
    if update(&mut secrets) {
        // A manual change invalidates any expiry information about the old value.
        let (mut expiry, mut epochs) = read_secret_box(root, id)?
            .map(|boxed| (boxed.expires_at_ms, boxed.account_epochs))
            .unwrap_or_default();
        expiry.retain(|key, _| key.starts_with('@') || secrets.get(key) == original.get(key));
        epochs.retain(|key, _| key.starts_with('@') || secrets.contains_key(key));
        for (key, value) in &secrets {
            if original.get(key) != Some(value) {
                epochs.insert(key.clone(), uuid::Uuid::new_v4().to_string());
            }
        }
        let values = secrets
            .iter()
            .chain(archived.iter())
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        save_plugin_secrets(root, id, &values, expiry, epochs)?;
    }
    Ok(secrets)
}

fn save_plugin_secrets(
    root: &Path,
    id: &str,
    secrets: &BTreeMap<String, String>,
    expires_at_ms: BTreeMap<String, u64>,
    account_epochs: BTreeMap<String, String>,
) -> anyhow::Result<()> {
    validate_plugin_id(id)?;
    let secrets_dir = root.join("secrets");
    ensure_owner_only_dir(root)?;
    ensure_owner_only_dir(&secrets_dir)?;
    let path = secrets_dir.join(format!("{id}.json"));
    if secrets.is_empty() {
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    let key_bytes = ensure_key_file(&root.join(SECRETS_KEY_FILE))?;
    let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
        .map_err(|_| anyhow!("construct plugin secret key"))?;
    let key = LessSafeKey::new(unbound);
    let mut nonce_bytes = [0u8; NONCE_BYTES];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| anyhow!("generate plugin secret nonce"))?;
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let mut buf = serde_json::to_vec(secrets)?;
    key.seal_in_place_append_tag(nonce, Aad::from(id.as_bytes()), &mut buf)
        .map_err(|_| anyhow!("encrypt plugin secrets"))?;
    let boxed = EncryptedSecretBox {
        encryption: SECRETS_ENCRYPTION.to_owned(),
        nonce: base64::engine::general_purpose::STANDARD.encode(nonce_bytes),
        ciphertext: base64::engine::general_purpose::STANDARD.encode(&buf),
        expires_at_ms,
        account_epochs,
    };
    write_owner_only(&path, &serde_json::to_vec_pretty(&boxed)?)?;
    touch_pipeline_generation(root)
}

const DEFAULT_ACCOUNT_PROFILE: &str = "default";
const MAX_ACCOUNT_PROFILES: usize = 32;
const MAX_REPORT_ACCOUNTS: usize = 64;

pub(crate) enum AccountChange {
    Import {
        value: String,
        expires_at_ms: Option<u64>,
        expected: Option<CredentialSnapshot>,
    },
    Use,
    Remove,
}

pub(crate) fn query_account_profiles(root: &Path, id: &str, slot: &str) -> anyhow::Result<Value> {
    let path = root.join("secrets").join(format!("{id}.json"));
    let _lock = crate::platform::oauth::lock_oauth(&path)?;
    let values = load_secret_values(root, id)?;
    let active_key = format!("@active/{slot}");
    let archive_prefix = format!("@profile/{slot}/");
    let active = values
        .get(&active_key)
        .map(String::as_str)
        .unwrap_or(DEFAULT_ACCOUNT_PROFILE);
    let (expiry, epochs) = read_secret_box(root, id)?
        .map(|b| (b.expires_at_ms, b.account_epochs))
        .unwrap_or_default();
    let profiles = values
        .keys()
        .filter_map(|key| {
            key.strip_prefix(&archive_prefix)
                .map(|name| (name, key.as_str(), false))
        })
        .chain(values.contains_key(slot).then_some((active, slot, true)))
        .map(|(name, key, selected)| {
            serde_json::json!({"name": name,
            "selected": selected, "expires_at_ms": expiry.get(key),
            "account_ref": slot_account_ref(id, slot, epochs.get(key).map(String::as_str))})
        })
        .collect::<Vec<_>>();
    Ok(serde_json::json!({"plugin_id": id, "slot": slot, "profiles": profiles}))
}

pub(crate) fn change_account_profile(
    root: &Path,
    plugin: &LoadedPlugin,
    slot: &str,
    name: &str,
    change: AccountChange,
) -> anyhow::Result<()> {
    validate_plugin_id(name)?;
    let _state = plugin.effect_guard(root)?;
    let id = &plugin.manifest.id;
    let path = root.join("secrets").join(format!("{id}.json"));
    let _lock = crate::platform::oauth::lock_oauth(&path)?;
    let mut values = load_secret_values(root, id)?;
    let active_key = format!("@active/{slot}");
    let archive_prefix = format!("@profile/{slot}/");
    let archive_key = format!("{archive_prefix}{name}");
    let active = values
        .get(&active_key)
        .map(String::as_str)
        .unwrap_or(DEFAULT_ACCOUNT_PROFILE)
        .to_owned();
    let boxed = read_secret_box(root, id)?;
    let (mut expiry, mut epochs) = boxed
        .as_ref()
        .map(|b| (b.expires_at_ms.clone(), b.account_epochs.clone()))
        .unwrap_or_default();
    match change {
        AccountChange::Import {
            value,
            expires_at_ms,
            expected,
        } => {
            ensure!(
                expected.is_none_or(
                    |snapshot| boxed.as_ref().map(|b| &b.nonce) == snapshot.revision.as_ref()
                ),
                "conflict: credential changed during import"
            );
            ensure!(
                expires_at_ms.is_none_or(|expiry| expiry > now_ms()),
                "expired imported credential"
            );
            ensure!(
                !value.trim().is_empty() && value.len() <= MAX_AUTH_SESSION_BYTES,
                "invalid credential file contents"
            );
            ensure!(
                !values.contains_key(&archive_key)
                    && !(active == name && values.contains_key(slot)),
                "account profile already exists"
            );
            ensure!(
                values
                    .keys()
                    .filter(|key| key.starts_with(&archive_prefix))
                    .count()
                    < MAX_ACCOUNT_PROFILES - usize::from(values.contains_key(slot)),
                "too many account profiles"
            );
            epochs.insert(archive_key.clone(), uuid::Uuid::new_v4().to_string());
            expiry.extend(expires_at_ms.map(|value| (archive_key.clone(), value)));
            values.insert(archive_key, value);
        }
        AccountChange::Use => {
            if active == name && values.contains_key(slot) {
                return Ok(());
            }
            let next = values
                .remove(&archive_key)
                .context("account profile not found")?;
            let prev = values.insert(slot.into(), next);
            let prev_expiry = expiry.remove(slot);
            let prev_epoch = epochs.remove(slot);
            if let Some(prev) = prev {
                let target = format!("{archive_prefix}{active}");
                ensure!(
                    !values.contains_key(&target),
                    "active account conflicts with a saved profile"
                );
                values.insert(target.clone(), prev);
                expiry.extend(prev_expiry.map(|value| (target.clone(), value)));
                epochs.extend(prev_epoch.map(|value| (target, value)));
            }
            let next_expiry = expiry.remove(&archive_key);
            let next_epoch = epochs.remove(&archive_key);
            expiry.extend(next_expiry.map(|value| (slot.into(), value)));
            epochs.extend(next_epoch.map(|value| (slot.into(), value)));
            values.insert(active_key, name.into());
        }
        AccountChange::Remove => {
            let key = if active == name && values.contains_key(slot) {
                slot
            } else {
                &archive_key
            };
            ensure!(values.remove(key).is_some(), "account profile not found");
            expiry.remove(key);
            epochs.remove(key);
            if key == slot && !values.keys().any(|key| key.starts_with(&archive_prefix)) {
                values.remove(&active_key);
            }
        }
    }
    save_plugin_secrets(root, id, &values, expiry, epochs)
}

pub fn remove_plugin_secrets(root: &Path, id: &str) -> anyhow::Result<()> {
    validate_plugin_id(id)?;
    let path = root.join("secrets").join(format!("{id}.json"));
    let _lock = crate::platform::oauth::lock_oauth(&path)?;
    if path.exists() {
        fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        let _ = touch_pipeline_generation(root);
    }
    Ok(())
}

pub(crate) fn clear_checkin_state(root: &Path, id: &str) -> anyhow::Result<()> {
    validate_plugin_id(id)?;
    for path in [
        super::account_checkins::ledger_path(root, id),
        super::account_checkins::controls_path(root, id),
    ] {
        match fs::remove_file(path) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub fn ensure_redaction_key(root: &Path) -> anyhow::Result<[u8; KEY_BYTES]> {
    ensure_owner_only_dir(root)?;
    ensure_key_file(&root.join(REDACTION_KEY_FILE))
}

fn ensure_key_file(path: &Path) -> anyhow::Result<[u8; KEY_BYTES]> {
    if let Ok(raw) = fs::read_to_string(path) {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(raw.trim().as_bytes())
            .with_context(|| format!("decode key file {}", path.display()))?;
        if decoded.len() == KEY_BYTES {
            let mut key = [0u8; KEY_BYTES];
            key.copy_from_slice(&decoded);
            return Ok(key);
        }
    }
    let mut key = [0u8; KEY_BYTES];
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| anyhow!("generate random plugin key"))?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(key);
    write_owner_only(path, encoded.as_bytes())?;
    Ok(key)
}

pub fn load_health_records(root: &Path) -> anyhow::Result<Vec<HealthRecord>> {
    let path = root.join(HEALTH_FILE);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let mut records: Vec<HealthRecord> =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    let now = now_ms();
    records.retain(|record| record.expires_at_ms == 0 || record.expires_at_ms > now);
    Ok(records)
}

pub fn upsert_health_records(
    root: &Path,
    incoming: &[HealthRecord],
) -> anyhow::Result<Vec<HealthRecord>> {
    if incoming.is_empty() {
        return load_health_records(root);
    }
    let mut records = load_health_records(root).unwrap_or_default();
    for item in incoming {
        if let Some(existing) = records.iter_mut().find(|entry| {
            entry.plugin_id == item.plugin_id
                && entry.provider_id == item.provider_id
                && entry.model_id == item.model_id
        }) {
            *existing = item.clone();
        } else {
            records.push(item.clone());
        }
    }
    records.sort_by_key(|record| std::cmp::Reverse(record.updated_at_ms));
    records.truncate(MAX_HEALTH_RECORDS);
    ensure_owner_only_dir(root)?;
    write_owner_only(
        &root.join(HEALTH_FILE),
        &serde_json::to_vec_pretty(&records)?,
    )?;
    touch_health_generation(root)?;
    Ok(records)
}

pub fn clear_plugin_health(root: &Path, plugin_id: &str) -> anyhow::Result<()> {
    let mut records = load_health_records(root).unwrap_or_default();
    let before = records.len();
    records.retain(|record| record.plugin_id != plugin_id);
    if records.len() != before {
        ensure_owner_only_dir(root)?;
        write_owner_only(
            &root.join(HEALTH_FILE),
            &serde_json::to_vec_pretty(&records)?,
        )?;
        touch_health_generation(root)?;
    }
    Ok(())
}

pub fn load_telemetry(root: &Path) -> anyhow::Result<TelemetryStore> {
    let path = root.join(TELEMETRY_FILE);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TelemetryStore::default());
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))
}

pub fn record_telemetry(
    root: &Path,
    turn: &TurnTelemetry,
    masked_delta: u64,
    restored_delta: u64,
) -> anyhow::Result<TargetTelemetryStats> {
    let mut store = load_telemetry(root)?;
    store.total_masked = store.total_masked.saturating_add(masked_delta);
    store.total_restored = store.total_restored.saturating_add(restored_delta);
    let key = format!("{}/{}", turn.provider_id, turn.upstream_model_id);
    let entry = store
        .targets
        .entry(key)
        .or_insert_with(|| TargetTelemetryStats {
            provider_id: turn.provider_id.clone(),
            model_id: turn.upstream_model_id.clone(),
            ..Default::default()
        });
    entry.requests = entry.requests.saturating_add(1);
    if turn.error.is_some() || turn.http_status.is_some_and(|code| code >= 400) {
        entry.errors = entry.errors.saturating_add(1);
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
    } else {
        entry.consecutive_failures = 0;
    }
    if turn.empty_reply {
        entry.empty_replies = entry.empty_replies.saturating_add(1);
    }
    if let Some(ttft) = turn.ttft_ms {
        entry.ttft_sum_ms = entry.ttft_sum_ms.saturating_add(ttft);
        entry.ttft_samples = entry.ttft_samples.saturating_add(1);
        entry.recent_ttft_ms.push_back(ttft);
        while entry.recent_ttft_ms.len() > MAX_RECENT_TTFT {
            entry.recent_ttft_ms.pop_front();
        }
    }
    entry.total_ms_sum = entry.total_ms_sum.saturating_add(turn.total_ms);
    entry.input_tokens = entry.input_tokens.saturating_add(turn.input_tokens);
    entry.output_tokens = entry.output_tokens.saturating_add(turn.output_tokens);
    entry.cached_tokens = entry.cached_tokens.saturating_add(turn.cached_tokens);
    entry.reasoning_tokens = entry.reasoning_tokens.saturating_add(turn.reasoning_tokens);
    entry.last_updated_ms = turn.timestamp_ms;
    if let Some(reported) = &turn.reported_model {
        entry.last_reported_model = Some(reported.clone());
    }
    let snapshot = entry.clone();
    ensure_owner_only_dir(root)?;
    write_owner_only(
        &root.join(TELEMETRY_FILE),
        &serde_json::to_vec_pretty(&store)?,
    )?;
    Ok(snapshot)
}

pub fn record_redaction_counters(root: &Path, masked: u64, restored: u64) -> anyhow::Result<()> {
    if masked == 0 && restored == 0 {
        return Ok(());
    }
    let mut store = load_telemetry(root).unwrap_or_default();
    store.total_masked = store.total_masked.saturating_add(masked);
    store.total_restored = store.total_restored.saturating_add(restored);
    ensure_owner_only_dir(root)?;
    write_owner_only(
        &root.join(TELEMETRY_FILE),
        &serde_json::to_vec_pretty(&store)?,
    )
}

pub fn consume_probe_budget(
    root: &Path,
    plugin_id: &str,
    max_daily: u32,
) -> anyhow::Result<(u32, u32)> {
    consume_daily_call(
        root,
        plugin_id,
        max_daily,
        PROBE_BUDGET_FILE,
        PROBE_BUDGET_LOCK_FILE,
    )?
    .with_context(|| {
        format!("daily probe budget exhausted for plugin `{plugin_id}` ({max_daily}/{max_daily})")
    })
}

pub(super) fn consume_http_tools_budget(
    root: &Path,
    plugin_id: &str,
    max_daily: u32,
) -> anyhow::Result<bool> {
    Ok(consume_daily_call(
        root,
        plugin_id,
        max_daily,
        HTTP_TOOLS_BUDGET_FILE,
        HTTP_TOOLS_BUDGET_LOCK_FILE,
    )?
    .is_some())
}

fn consume_daily_call(
    root: &Path,
    plugin_id: &str,
    max_daily: u32,
    budget_file: &str,
    budget_lock: &str,
) -> anyhow::Result<Option<(u32, u32)>> {
    ensure_owner_only_dir(root)?;
    let lock_path = root.join(budget_lock);
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open call budget lock {}", lock_path.display()))?;
    let _ = crate::platform::set_owner_only_mode(&lock_path);
    crate::platform::lock_exclusive(&lock_file).context("acquire call budget lock")?;
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let path = root.join(budget_file);
    let mut budget = match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str::<ProbeBudgetState>(&raw)
            .with_context(|| format!("parse probe budget file {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ProbeBudgetState::default(),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read probe budget file {}", path.display()));
        }
    };
    if budget.day != today {
        budget.day = today;
        budget.counts.clear();
    }
    let used = budget.counts.get(plugin_id).copied().unwrap_or(0);
    if used >= max_daily {
        return Ok(None);
    }
    let next = used + 1;
    budget.counts.insert(plugin_id.to_owned(), next);
    write_owner_only(&path, &serde_json::to_vec_pretty(&budget)?)?;
    Ok(Some((next, max_daily)))
}

pub fn probe_budget_usage(root: &Path, plugin_id: &str) -> u32 {
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let path = root.join(PROBE_BUDGET_FILE);
    fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<ProbeBudgetState>(&raw).ok())
        .filter(|state| state.day == today)
        .and_then(|state| state.counts.get(plugin_id).copied())
        .unwrap_or(0)
}

pub fn build_declarative_health_update(
    plugin_id: &str,
    stats: &TargetTelemetryStats,
    consecutive_failures_threshold: u32,
    slow_ttft_ms: u64,
    ttl_secs: u64,
) -> Option<HealthRecord> {
    let now = now_ms();
    let expires = now.saturating_add(ttl_secs.saturating_mul(1000));
    if stats.consecutive_failures >= consecutive_failures_threshold {
        return Some(HealthRecord {
            plugin_id: plugin_id.to_owned(),
            provider_id: stats.provider_id.clone(),
            model_id: stats.model_id.clone(),
            status: HealthStatus::Degraded,
            confidence: 0.9,
            summary: format!(
                "{} consecutive upstream failures",
                stats.consecutive_failures
            ),
            fingerprint_score: None,
            signals: vec![format!(
                "consecutive_failures={}",
                stats.consecutive_failures
            )],
            updated_at_ms: now,
            expires_at_ms: expires,
        });
    }
    if let Some(p95) = stats.p95_ttft_ms()
        && p95 >= slow_ttft_ms
    {
        return Some(HealthRecord {
            plugin_id: plugin_id.to_owned(),
            provider_id: stats.provider_id.clone(),
            model_id: stats.model_id.clone(),
            status: HealthStatus::Degraded,
            confidence: 0.75,
            summary: format!("High TTFT P95 ({p95}ms >= {slow_ttft_ms}ms)"),
            fingerprint_score: None,
            signals: vec![format!("ttft_p95_ms={p95}")],
            updated_at_ms: now,
            expires_at_ms: expires,
        });
    }
    if stats.consecutive_failures == 0 && stats.requests >= 2 {
        return Some(HealthRecord {
            plugin_id: plugin_id.to_owned(),
            provider_id: stats.provider_id.clone(),
            model_id: stats.model_id.clone(),
            status: HealthStatus::Healthy,
            confidence: 0.85,
            summary: "Requests completing normally".to_owned(),
            fingerprint_score: None,
            signals: Vec::new(),
            updated_at_ms: now,
            expires_at_ms: expires,
        });
    }
    None
}
