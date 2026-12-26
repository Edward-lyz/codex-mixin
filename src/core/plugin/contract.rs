use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::manifest::{PluginKind, PluginManifest, PluginRuntimeKind};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct QuotaWindowRow {
    pub quota_id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    /// Unix seconds on the plugin wire, RFC 3339 on the CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, flatten)]
    pub details: QuotaWindowDetails,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct QuotaWindowDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<QuotaKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outlasts: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_out_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_out: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<QuotaWindowSessions>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaKind {
    Subscription,
    Plan,
    Balance,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct QuotaWindowSessions {
    pub used: u64,
    pub limit: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    #[default]
    Healthy,
    Degraded,
    SuspectedSubstitution,
    RateLimited,
    Error,
}

impl HealthStatus {
    pub fn should_deprioritize(self) -> bool {
        matches!(
            self,
            Self::Degraded | Self::SuspectedSubstitution | Self::RateLimited | Self::Error
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::SuspectedSubstitution => "suspected_substitution",
            Self::RateLimited => "rate_limited",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HealthRecord {
    pub plugin_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub status: HealthStatus,
    pub confidence: f64,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<String>,
    pub updated_at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TurnTelemetry {
    pub timestamp_ms: u64,
    pub provider_id: String,
    pub catalog_slug: String,
    pub upstream_model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_model: Option<String>,
    pub ttft_ms: Option<u64>,
    pub total_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub output_text_bytes: usize,
    pub reasoning_bytes: usize,
    pub empty_reply: bool,
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PreparedUpstreamRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_patch: Option<Value>,
    #[serde(default = "default_auth_ttl_secs")]
    pub cache_ttl_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_ref: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RenderedAgentPatches {
    #[serde(default)]
    pub files: Vec<super::manifest::AgentFilePatchSpec>,
    #[serde(default)]
    pub launch_env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModelWireEndpoint {
    #[serde(deserialize_with = "super::manifest::deserialize_plugin_protocol")]
    pub protocol: crate::provider::ProviderProtocol,
    pub api_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PluginModelEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire: Option<ModelWireEndpoint>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_thinking: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_image: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_function_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_search: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_web_search: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_tiers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_was: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cost: BTreeMap<String, f64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UiTone {
    Neutral,
    Success,
    Warning,
    Danger,
    Primary,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UiStatCard {
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sublabel: Option<String>,
    #[serde(default = "default_neutral_tone")]
    pub tone: UiTone,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UiProgressItem {
    pub label: String,
    pub value_text: String,
    /// Progress fraction clamped to `0.0..=1.0`.
    pub ratio: f32,
    #[serde(default = "default_primary_tone")]
    pub tone: UiTone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UiBadge {
    pub label: String,
    #[serde(default = "default_neutral_tone")]
    pub tone: UiTone,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UiKeyValue {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiBlock {
    Notice {
        title: String,
        message: String,
        #[serde(default = "default_neutral_tone")]
        tone: UiTone,
    },
    SummaryCards {
        cards: Vec<UiStatCard>,
    },
    ProgressList {
        title: String,
        items: Vec<UiProgressItem>,
    },
    Table {
        title: String,
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    KeyValues {
        title: String,
        items: Vec<UiKeyValue>,
    },
    Badges {
        title: String,
        items: Vec<UiBadge>,
    },
    Text {
        title: Option<String>,
        body: String,
    },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct UiView {
    pub plugin_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub badges: Vec<UiBadge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<UiBlock>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ActionExecutionResult {
    pub plugin_id: String,
    pub action_id: String,
    pub ok: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<UiView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health_updates: Vec<HealthRecord>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MarketArtifact {
    pub version: String,
    pub download_url: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MarketUpgrade {
    pub requires: Vec<String>,
    #[serde(flatten)]
    pub artifact: MarketArtifact,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MarketEntry {
    #[serde(
        default,
        skip_deserializing,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub negotiated_only: bool,
    /// Additive, opt-in artifact. Older hosts continue to select the original v1 fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negotiated: Option<MarketArtifact>,
    /// Selected before planning when the host understands all new fields.
    /// This affects discovery only, never the user's grants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability_upgrade: Option<MarketUpgrade>,
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_zh: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    pub kinds: Vec<PluginKind>,
    pub runtime: PluginRuntimeKind,
    pub download_url: String,
    pub sha256: String,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MarketIndex {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    pub plugins: Vec<MarketEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub negotiated_plugins: Vec<MarketEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct InstalledPluginSummary {
    #[serde(default)]
    pub plugin_api: Option<super::negotiation::Api>,
    #[serde(default)]
    pub compatibility: String,
    #[serde(default)]
    pub activation_stage: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unavailable_optional: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<super::negotiation::Activation>,
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_zh: Option<String>,
    pub enabled: bool,
    pub source: String,
    pub installed_at_ms: u64,
    pub kinds: Vec<PluginKind>,
    pub runtime: PluginRuntimeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixin_provider_id: Option<String>,
    pub manifest: PluginManifest,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PluginToast {
    pub id: String,
    pub plugin_id: String,
    pub title: String,
    pub message: String,
    pub variant: String,
}

/// Suggested manual action for a disabled installation whose entire package
/// directory is gone. The receipt is verified only when the user runs update.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingPluginAction {
    Update,
    ReviewSource,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NativePluginStatus {
    #[serde(default)]
    pub toasts: Vec<PluginToast>,
    #[serde(default)]
    pub plugin_platform: Value,
    #[serde(default)]
    pub dropped_observer_events: u64,
    pub market_url: String,
    pub node_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_version: Option<String>,
    pub plugins: Vec<InstalledPluginSummary>,
    /// Keyed by installation ID. Missing packages have no manifest to summarize.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub missing_disabled_plugins: BTreeMap<String, MissingPluginAction>,
    pub health: Vec<HealthRecord>,
    /// Plug-in self-reported model load, tags and extra usage keyed by plug-in
    /// id. Only enabled plug-ins with current activations are listed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugin_reports: BTreeMap<String, PluginReportSummary>,
}

/// Self-reported model hints and usage for one active plug-in. These values
/// come from the plug-in and are separate from gateway observed telemetry.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PluginReportSummary {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub loads: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
    pub usage: PluginReportUsage,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, PluginAccountReport>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PluginAccountReport {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub loads: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
    pub usage: PluginReportUsage,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PluginReportUsage {
    #[serde(default)]
    pub calls: u64,
    #[serde(default)]
    pub errors: u64,
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
    #[serde(default)]
    pub ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, PluginReportModelUsage>,
}

impl PluginReportUsage {
    pub fn is_empty(&self) -> bool {
        self.calls == 0
            && self.errors == 0
            && self.input == 0
            && self.output == 0
            && self.cache_read == 0
            && self.cache_write == 0
            && self.ms == 0
            && self.models.is_empty()
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PluginReportModelUsage {
    pub calls: u64,
    pub errors: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PluginConfigView {
    pub plugin_id: String,
    pub values: BTreeMap<String, Value>,
    /// Keys of stored secrets (values are never returned to CLI/UI callers).
    pub configured_secrets: Vec<String>,
}

fn default_auth_ttl_secs() -> u64 {
    300
}

fn default_neutral_tone() -> UiTone {
    UiTone::Neutral
}

fn default_primary_tone() -> UiTone {
    UiTone::Primary
}
