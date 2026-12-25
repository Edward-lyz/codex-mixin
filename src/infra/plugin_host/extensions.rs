//! Private, bounded storage for one approved installation. File names do not
//! depend on plugin-supplied keys. Callers hold effect_guard across writes.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{LoadedPlugin, effective_settings, now_ms};
use crate::platform::{ensure_owner_only_dir, write_owner_only};
use crate::plugin::extensions::{Effect, Registration};
use crate::plugin::{PluginManifest, UiBlock, UiSlot, UiStatCard, UiTone, UiView};

// One bounded document per installation; arbitrary large datasets stay in the
// trusted runtime's own data directory, not the gateway's control-plane store.
const MAX_STATE_BYTES: usize = 64 * 1024;
const MAX_PATTERNS: usize = 128;

/// No ambient provider headers, plugin credentials or redirect follow-ups.
/// The same byte ceiling as private state keeps a snapshot within the RPC budget.
pub(crate) async fn service_snapshot(
    root: &Path,
    plugin: &LoadedPlugin,
    url: &str,
) -> anyhow::Result<Value> {
    let origin = crate::plugin::negotiation::origin(url, false)?;
    plugin.activation()?.permits("service.read@1")?;
    ensure!(
        plugin.activation()?.upstream_origins.contains(&origin),
        "unapproved service origin"
    );
    let (root, p) = (root.to_path_buf(), plugin.clone());
    tokio::task::spawn_blocking(move || p.check_current(&root)).await??;
    let response = crate::platform::proxy::auto_proxy(reqwest::Client::builder())
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()?
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(response.status().is_success(), "service read failed");
    let bytes =
        super::market::read_bounded_response(response, MAX_STATE_BYTES, "service snapshot").await?;
    serde_json::from_slice(&bytes).context("invalid JSON service snapshot")
}

pub(crate) fn validate_settings(
    m: &PluginManifest,
    stored: &BTreeMap<String, Value>,
) -> anyhow::Result<()> {
    if m.requires
        .iter()
        .chain(&m.optional)
        .any(|cap| cap == "privacy.detect@1")
    {
        privacy_provider_scope(m, stored)?;
    }
    if m.extensions.is_empty() {
        return Ok(());
    }
    let Some(d) = &m.declarative else {
        return Ok(());
    };
    let settings = effective_settings(m, stored);
    for (role, key) in &d.setting_bindings {
        let Some(v) = settings.get(key) else { continue };
        match role.as_str() {
            "custom_patterns" | "providers_include" | "providers_exclude" => {
                let patterns = v.as_array().context("invalid list setting")?;
                ensure!(patterns.len() <= MAX_PATTERNS, "too many entries");
                for value in patterns {
                    let s = value.as_str().context("invalid list item")?.trim();
                    ensure!(!s.is_empty() && s.len() <= 4096, "invalid list item size");
                    if role == "custom_patterns" {
                        ensure!(
                            regex::Regex::new(s).is_ok(),
                            "invalid custom redaction pattern"
                        );
                    }
                }
            }
            "failure_threshold" => ensure!(
                v.as_u64().is_some_and(|n| (1..=50).contains(&n)),
                "invalid failure threshold"
            ),
            "slow_ttft_ms" => ensure!(
                v.as_u64().is_some_and(|n| n >= 500),
                "invalid TTFT threshold"
            ),
            _ => ensure!(v.is_boolean(), "expected a boolean setting"),
        }
    }
    Ok(())
}

pub(crate) fn privacy_provider_scope(
    manifest: &PluginManifest,
    stored: &BTreeMap<String, Value>,
) -> anyhow::Result<std::collections::BTreeSet<String>> {
    let settings = effective_settings(manifest, stored);
    let Some(raw) = settings.get("providers_include") else {
        return Ok(Default::default());
    };
    let providers = raw
        .as_array()
        .context("privacy model providers_include must be a list")?;
    ensure!(
        providers.len() <= MAX_PATTERNS,
        "too many privacy model providers"
    );
    providers
        .iter()
        .map(|provider| {
            let provider = provider
                .as_str()
                .context("invalid privacy model provider id")?;
            crate::plugin::validate_plugin_id(provider)?;
            Ok(provider.to_owned())
        })
        .collect()
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Ledger {
    pub counters: BTreeMap<String, u64>,
    pub reset_ms: BTreeMap<String, u64>,
    pub finalized: u64,
    pub missing: u64,
    pub updated_ms: u64,
    pub revision: u64,
    pub version: u32,
    pub state: Value,
    pub matched: u64,
}

pub(crate) fn path(root: &Path, plugin: &LoadedPlugin) -> anyhow::Result<PathBuf> {
    let receipt = plugin
        .record
        .plan
        .as_ref()
        .context("missing installation receipt")?;
    let namespace =
        super::sha256_hex(format!("{}:{}", receipt.namespace, receipt.state_generation).as_bytes());
    Ok(root.join("extensions").join(format!("{namespace}.json")))
}

impl Ledger {
    pub(crate) fn version_of(manifest: &PluginManifest) -> Option<u32> {
        manifest.extensions.iter().find_map(|e| match e.kind {
            Registration::State { version } => Some(version),
            _ => None,
        })
    }
    pub fn load(root: &Path, plugin: &LoadedPlugin) -> anyhow::Result<Self> {
        let mut ledger: Self = match std::fs::read(path(root, plugin)?) {
            Ok(raw) => serde_json::from_slice(&raw).context("invalid extension state")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e).context("read extension state"),
        };
        // Removed registrations must not accumulate on successive upgrades.
        let live = |key: &String| {
            plugin
                .manifest
                .extensions
                .iter()
                .any(|e| e.id == *key && matches!(e.kind, Registration::Counter { .. }))
        };
        ledger.counters.retain(|key, _| live(key));
        ledger.reset_ms.retain(|key, _| live(key));
        Ok(ledger)
    }

    pub fn save(&self, root: &Path, plugin: &LoadedPlugin) -> anyhow::Result<()> {
        let dest = path(root, plugin)?;
        ensure_owner_only_dir(dest.parent().context("invalid state path")?)?;
        write_owner_only(&dest, &serde_json::to_vec(self)?)
    }

    pub fn change_state(&mut self, plugin: &LoadedPlugin, update: &Value) -> anyhow::Result<()> {
        let version = Self::version_of(&plugin.manifest).context("no registered state")?;
        plugin.activation()?.permits("state.own@1")?;
        ensure!(
            update["expected_revision"].as_u64() == Some(self.revision),
            "stale extension state"
        );
        let value = update.get("value").context("missing state value")?;
        ensure!(
            serde_json::to_vec(value)?.len() <= MAX_STATE_BYTES,
            "extension state exceeds quota"
        );
        self.state = value.clone();
        self.version = version;
        self.revision = self
            .revision
            .checked_add(1)
            .context("state revision exhausted")?;
        Ok(())
    }

    pub fn query(&self, plugin: &LoadedPlugin) -> Value {
        let mut values = json!({});
        for ext in &plugin.manifest.extensions {
            match &ext.kind {
                Registration::Counter { .. } => {
                    values[&ext.id] = json!(self.counters.get(&ext.id).copied().unwrap_or(0))
                }
                Registration::Ratio {
                    numerator,
                    denominator,
                } => {
                    let n = self.counters.get(numerator).copied().unwrap_or(0);
                    let d = self.counters.get(denominator).copied().unwrap_or(0);
                    values[&ext.id] = json!((d != 0).then_some(n as f64 / d as f64));
                }
                _ => {}
            }
        }
        json!({"plugin_id":plugin.manifest.id,"values":values,"finalized":self.finalized,"matched":self.matched,"missing_samples":self.missing,"last_persisted_at":self.updated_ms,"read_status":if self.updated_ms==0 {"no_data"} else {"ok"}})
    }

    pub fn view(&self, plugin: &LoadedPlugin, slot: UiSlot, locale: &str) -> Option<UiView> {
        let cards = plugin
            .manifest
            .extensions
            .iter()
            .find_map(|ext| match &ext.kind {
                Registration::View {
                    slot: declared,
                    cards,
                } if *declared == slot => Some(cards),
                _ => None,
            })?;
        let values = self.query(plugin);
        let cards = cards
            .iter()
            .map(|card| {
                let value = &values["values"][&card.value];
                UiStatCard {
                    label: card
                        .translations
                        .get(locale)
                        .or_else(|| {
                            locale
                                .split_once('-')
                                .and_then(|(lang, _)| card.translations.get(lang))
                        })
                        .unwrap_or(&card.label)
                        .clone(),
                    value: match value.as_f64() {
                        None => "-".to_owned(),
                        Some(v) if card.percent => format!("{:.1}%", v * 100.0),
                        _ => value.to_string(),
                    },
                    sublabel: None,
                    tone: UiTone::Primary,
                }
            })
            .collect();
        Some(UiView {
            plugin_id: plugin.manifest.id.clone(),
            title: plugin.manifest.name.clone(),
            subtitle: Some(if locale == "zh-CN" || locale == "zh" {
                plugin
                    .manifest
                    .description_zh
                    .as_ref()
                    .unwrap_or(&plugin.manifest.description)
                    .clone()
            } else {
                plugin.manifest.description.clone()
            }),
            badges: Vec::new(),
            blocks: vec![UiBlock::SummaryCards { cards }],
        })
    }

    pub fn apply(
        root: &Path,
        plugin: &LoadedPlugin,
        effect: Effect,
        targets: &[String],
    ) -> anyhow::Result<()> {
        let _guard = plugin.effect_guard(root)?;
        plugin.activation()?.permits("operation.bind@1")?;
        match effect {
            Effect::ClearHealth => {
                plugin.activation()?.permits("health.suggest@1")?;
                super::clear_plugin_health(root, &plugin.manifest.id)
            }
            Effect::Reset => {
                plugin.activation()?.permits("metrics.own@1")?;
                let mut ledger = Self::load(root, plugin)?;
                let now = now_ms();
                for id in targets {
                    ledger.counters.remove(id);
                    ledger.reset_ms.insert(id.clone(), now);
                }
                ledger.save(root, plugin)
            }
        }
    }
}
