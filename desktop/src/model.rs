//! Typed views of the CLI JSON contract. Fields the shell does not use are
//! ignored; required fields fail decoding so unknown states never render as
//! "off" or "zero".

#[path = "../../shared/quota_sample.rs"]
mod quota_sample;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Deserialize;

#[derive(Clone, Default, Deserialize)]
pub struct ShareSnapshot {
    pub devices: Vec<ShareDevice>,
    pub sharing: ShareState,
}

#[derive(Clone, Default, Deserialize)]
pub struct ShareState {
    pub direct: Vec<String>,
    pub lan_ips: Vec<String>,
    pub relay: Option<String>,
    pub target: Option<String>,
    pub connected: bool,
}

#[derive(Clone, Deserialize)]
pub struct ShareDevice {
    pub id: String,
    pub name: String,
    pub paired_at: Option<i64>,
    pub invitation_id: Option<String>,
    #[serde(flatten)]
    pub invitation: InvitationDetails,
    pub limits: ShareLimits,
    pub meters: Vec<ShareMeter>,
}

#[derive(Clone, Deserialize)]
pub struct ShareLimits {
    pub max_concurrent: Option<u32>,
}

#[derive(Clone, Deserialize)]
pub struct ShareMeter {
    pub used: f64,
    pub limit: f64,
    pub unit: String,
    pub provider_id: Option<String>,
    pub label: Option<String>,
    pub sample_status: Option<String>,
    pub last_allocation: Option<QuotaAllocation>,
}

#[derive(Clone, Deserialize)]
pub struct QuotaAllocation {
    pub delta: f64,
    pub points: f64,
    pub requests: u64,
    pub total_requests: u64,
    pub usd: Option<f64>,
    pub total_usd: Option<f64>,
}

#[derive(Clone, Deserialize)]
pub struct ShareModel {
    pub id: String,
    pub display_name: Option<String>,
    pub owned_by: Option<String>,
    pub origin: Option<ModelOrigin>,
}

#[derive(Deserialize)]
pub struct Invitation {
    pub link: String,
    pub id: String,
    #[serde(flatten)]
    pub details: InvitationDetails,
}

#[derive(Clone, Deserialize)]
pub struct InvitationDetails {
    pub expires_at: Option<i64>,
    pub max_devices: Option<u32>,
    pub paired_devices: Option<u32>,
    pub remaining_devices: Option<u32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Autostart {
    pub enabled: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GatewayActivity {
    pub active_requests: u64,
    pub idle_seconds: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServiceStatus {
    pub configured: bool,
    pub gateway: Option<String>,
    pub endpoint: Option<String>,
    pub gateway_version: Option<String>,
    pub config_revision: Option<u64>,
    pub activity: Option<GatewayActivity>,
    #[serde(default)]
    pub gateway_update_pending: bool,
    pub gateway_bind_pending: Option<String>,
    pub provider_readiness: Option<String>,
    pub error: Option<String>,
    pub official_ech: Option<EchStatus>,
    #[serde(default)]
    providers: ServiceProviders,
}

impl ServiceStatus {
    pub fn is_running(&self) -> bool {
        self.gateway.as_deref() == Some("running")
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.gateway.as_deref() == Some("stopped")
    }

    pub(crate) fn is_idle_for_update(&self) -> bool {
        const IDLE_SECONDS: u64 = 30 * 60;
        self.is_running()
            && self.activity.as_ref().is_some_and(|activity| {
                activity.active_requests == 0
                    && activity
                        .idle_seconds
                        .is_some_and(|idle| idle >= IDLE_SECONDS)
            })
    }

    pub fn degraded_providers(&self) -> usize {
        match &self.providers {
            ServiceProviders::List(providers) => providers
                .iter()
                .filter(|provider| provider.enabled && provider.readiness.status == "degraded")
                .count(),
            ServiceProviders::Summary { degraded, .. } => *degraded,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum ServiceProviders {
    List(Vec<ServiceProvider>),
    Summary {
        #[serde(rename = "total")]
        _total: usize,
        #[serde(rename = "healthy")]
        _healthy: usize,
        degraded: usize,
        #[serde(rename = "disabled")]
        _disabled: usize,
    },
}

impl Default for ServiceProviders {
    fn default() -> Self {
        Self::List(Vec::new())
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServiceProvider {
    pub enabled: bool,
    pub readiness: ServiceReadiness,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServiceReadiness {
    pub status: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct EchStatus {
    pub enabled: bool,
    pub fallback_reason: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ProviderList {
    pub providers: Vec<Provider>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Provider {
    pub id: String,
    pub display_name: String,
    pub kind: String,
    pub enabled: bool,
    pub readiness: String,
    pub icon: String,
    pub protocol: String,
    pub selected_models: Vec<String>,
    // Retained editors share the immutable catalog, not their selection drafts.
    pub cached_models: Arc<[ProviderModel]>,
    pub preset_id: Option<String>,
    #[serde(default)]
    pub remote_limited: bool,
    #[serde(default)]
    pub remote_relay: bool,
    pub base_url: Option<String>,
    pub website_url: Option<String>,
    pub api_path: Option<String>,
    #[serde(default)]
    pub api_key_configured: bool,
    pub model_order: Option<String>,
    #[serde(default)]
    pub model_context_overrides: BTreeMap<String, u64>,
    pub models_refreshed_at_ms: Option<i64>,
    pub last_model_refresh_error: Option<String>,
    #[serde(default)]
    pub unavailable_selected_models: Vec<String>,
    pub model_refresh: Option<ModelRefresh>,
    pub cache_warmup: Option<CacheWarmup>,
    pub quota_warmup: Option<QuotaWarmup>,
    pub quota_username: Option<String>,
    pub quota_workspace_id: Option<String>,
    pub aws_region: Option<String>,
    pub baidu_auth_bridge: Option<String>,
    #[serde(default)]
    pub baidu_code_report: bool,
    pub auto_review_model: Option<String>,
    pub codex_thread_title_model: Option<String>,
    #[serde(default)]
    pub plugin_managed: bool,
    pub native_plugin_id: Option<String>,
    /// Preset the instance really uses; the published `official` row projects
    /// the default ChatGPT account, whose preset is always `openai`.
    pub preset: Option<String>,
    /// Real instance ID behind the published `official` row.
    pub instance_id: Option<String>,
    pub model_selection: Option<String>,
    pub oauth_binding_source: Option<String>,
    pub binding_state: Option<String>,
    /// Whether this OpenAI provider currently matches the active Codex login.
    #[serde(default)]
    pub codex_primary_account: bool,
    /// Actions the backend supports for this row. Empty from older CLIs.
    #[serde(default)]
    pub available_actions: Vec<String>,
    /// Detected account subscription plan (e.g. Free, Plus, Go, Pro, Max, Ultra).
    #[serde(default)]
    pub plan: Option<String>,
}

impl Provider {
    pub fn is_official(&self) -> bool {
        self.kind == "official"
    }

    /// Whether the backend advertises `action` for this row.
    ///
    /// Older CLIs send no action list at all, so the previous split stays in
    /// effect: the `official` row was read-only and every configured row could
    /// be managed.
    pub fn supports_action(&self, action: &str) -> bool {
        if self.available_actions.is_empty() {
            return !self.is_official() || action == "refresh_catalog";
        }
        self.available_actions
            .iter()
            .any(|available| available == action)
    }

    pub fn is_healthy(&self) -> bool {
        self.enabled && self.readiness == "healthy"
    }
}

/// Background model-list refresh policy for one provider.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ModelRefresh {
    pub enabled: bool,
    pub interval_seconds: u64,
}

/// Background prompt-cache keepalive policy for one provider.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct CacheWarmup {
    pub enabled: bool,
    #[serde(default)]
    pub interval_seconds: Option<u64>,
    #[serde(default)]
    pub max_duration_seconds: Option<u64>,
}

impl Default for CacheWarmup {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_seconds: Some(240),
            max_duration_seconds: Some(1_200),
        }
    }
}

/// Scheduled allowance-window warmup for an OpenAI or AGY provider.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct QuotaWarmup {
    pub enabled: bool,
    #[serde(default)]
    pub local_times: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ProviderModel {
    pub id: String,
    pub origin: Option<ModelOrigin>,
    pub display_name: Option<String>,
    pub context_window: Option<u64>,
    pub source_context_window: Option<u64>,
    pub supports_image: Option<bool>,
    pub supports_function_tools: Option<bool>,
    pub supports_thinking: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ModelOrigin {
    #[serde(default)]
    pub model_id: String,
    pub provider_id: String,
    pub provider_display_name: String,
    pub route_kind: Option<String>,
    pub price_usd_per_million: Option<PriceCard>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct PriceCard {
    pub base: Rates,
    pub tiers: Vec<(u64, Rates)>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Rates {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Interface {
    pub paths: InterfacePaths,
    #[serde(default)]
    pub capabilities: InterfaceCapabilities,
    pub provider_catalog: ProviderCatalog,
    #[serde(default)]
    pub local_usage_agents: Vec<LocalUsageAgent>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct InterfaceCapabilities {
    #[serde(default)]
    pub config_relocation: bool,
    #[serde(default)]
    pub remote_invite_options: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct LocalUsageAgent {
    pub id: String,
    pub client: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct InterfacePaths {
    pub state: String,
    pub gateway_log: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ProviderCatalog {
    pub default_preset: String,
    pub default_aws_region: String,
    pub oauth_timeout_seconds: u64,
    pub presets: Vec<ProviderPreset>,
    #[serde(default)]
    pub protocols: Vec<ProtocolOption>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ProviderPreset {
    #[serde(default)]
    pub existing_only: bool,
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub icon: String,
    pub auth_mode: String,
    pub api_key_required: bool,
    pub custom_endpoint: bool,
    pub quota_credentials_required: bool,
    pub quota_username_required: bool,
    #[serde(default)]
    pub browser_oauth: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ProtocolOption {
    pub id: String,
    pub display_name: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct QuotaEntry {
    pub model_prefixes: Option<Vec<String>>,
    pub provider_id: Option<String>,
    pub provider_display_name: Option<String>,
    pub remote_window_label: Option<String>,
    pub fetched_at: Option<String>,
    pub quota_id: Option<String>,
    pub label: String,
    pub error: Option<String>,
    pub limit: Option<f64>,
    pub used: Option<f64>,
    pub remaining: Option<f64>,
    pub(crate) monthly_usage: Option<f64>,
    pub(crate) sessions: Option<QuotaSessions>,
    pub(crate) credits: Option<bool>,
    pub(crate) free: Option<bool>,
    balance: Option<f64>,
    kind: Option<String>,
    pub unit: Option<String>,
    pub currency: Option<String>,
    pub reset_at: Option<String>,
    pub window_seconds: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct QuotaSessions {
    pub(crate) used: u64,
    pub(crate) limit: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum QuotaRole {
    Balance,
    Remaining,
    RemainingPercent,
    Used,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct QuotaReading {
    pub(crate) role: QuotaRole,
    pub(crate) value: f64,
}

impl QuotaEntry {
    pub(crate) fn display_label(&self) -> String {
        if self.currency.is_none()
            && !self.is_percent_window()
            && let Some(unit) = self
                .unit
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            && !self.label.eq_ignore_ascii_case(unit)
        {
            return format!("{} ({unit})", self.label);
        }
        self.label.clone()
    }

    pub(crate) fn wallet_balance(&self) -> Option<f64> {
        if self.kind.as_deref() == Some("balance") || self.quota_id.as_deref() == Some("balance") {
            self.balance.or(self.remaining)
        } else {
            self.balance
        }
    }

    // Plugins can omit an allowance and still receive their wallet amount in
    // both fields from the CLI. Only a distinct remaining value is unambiguous.
    pub(crate) fn allowance_remaining(&self) -> Option<f64> {
        self.remaining
            .filter(|amount| Some(*amount) != self.wallet_balance())
    }

    /// One primary reading for both the card and its pinned tray value.
    pub(crate) fn reading(&self) -> Option<QuotaReading> {
        if self.error.is_some() {
            return None;
        }
        let (role, value) = if let Some(balance) = self.wallet_balance() {
            (QuotaRole::Balance, balance)
        } else if self.is_percent_window() {
            (
                QuotaRole::RemainingPercent,
                self.remaining_fraction()? * 100.0,
            )
        } else if let Some(left) = self.remaining {
            (QuotaRole::Remaining, left)
        } else if let Some(limit) = self.limit.filter(|limit| *limit > 0.0) {
            (QuotaRole::Remaining, (limit - self.used?).max(0.0))
        } else {
            (QuotaRole::Used, self.used?)
        };
        Some(QuotaReading { role, value })
    }

    /// Remaining fraction in `0..=1` when the quota has a known limit.
    pub fn remaining_fraction(&self) -> Option<f64> {
        if self.error.is_some() {
            return None;
        }
        let limit = self
            .limit
            .or_else(|| self.is_percent_window().then_some(100.0))
            .filter(|limit| *limit > 0.0)?;
        let remaining = self
            .allowance_remaining()
            .or_else(|| self.monthly_usage.or(self.used).map(|used| limit - used))?;
        Some((remaining / limit).clamp(0.0, 1.0))
    }

    /// Window duration in seconds, preferring the CLI field and falling back to
    /// well-known window ids/labels for older gateways.
    pub fn inferred_window_seconds(&self) -> Option<u64> {
        crate::quota_window::infer_seconds(
            self.window_seconds,
            self.quota_id.as_deref(),
            &self.label,
        )
    }

    /// Remaining fraction `0..=1` of the current reset window, used to place
    /// the pace tick mark on the remaining-quota progress bar.
    pub fn remaining_pace_fraction(&self) -> Option<f64> {
        if self.error.is_some() {
            return None;
        }
        let window_secs = self.inferred_window_seconds()? as f64;
        let reset = self
            .reset_at
            .as_deref()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())?;
        let remaining_secs =
            (reset.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds() as f64;
        if remaining_secs < 0.0 || remaining_secs > window_secs {
            return None;
        }
        Some((remaining_secs / window_secs).clamp(0.0, 1.0))
    }

    pub fn is_percent_window(&self) -> bool {
        self.unit.as_deref() == Some("percent")
    }

    pub(crate) fn can_sample(&self, now: i64) -> bool {
        self.error.is_none()
            && quota_sample::measurement(
                self.used,
                self.limit,
                self.reset_at.as_deref(),
                self.window_seconds,
                self.kind.as_deref(),
                now,
            )
            .is_ok()
    }

    pub fn is_warning(&self) -> bool {
        if self.error.is_some() {
            return true;
        }
        let Some(remaining) = self.remaining_fraction() else {
            return false;
        };
        if remaining <= 0.20 {
            return true;
        }
        self.remaining_pace_fraction()
            .is_some_and(|pace| remaining + 0.15 < pace && remaining <= 0.75)
    }

    /// Remaining time until reset formatted compactly (`2h`, `3d 3h`, `45m`, `<1m`).
    pub fn reset_countdown(&self) -> Option<String> {
        let reset = self
            .reset_at
            .as_deref()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())?;
        let seconds = (reset.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds();
        if seconds < 0 {
            return None;
        }
        if seconds < 60 {
            return Some("<1m".to_owned());
        }
        let minutes = seconds / 60;
        if minutes < 60 {
            return Some(format!("{minutes}m"));
        }
        let hours = minutes / 60;
        let rem_minutes = minutes % 60;
        if hours < 24 {
            if rem_minutes >= 5 && hours < 12 {
                return Some(format!("{hours}h {rem_minutes}m"));
            }
            return Some(format!("{hours}h"));
        }
        let days = hours / 24;
        let rem_hours = hours % 24;
        if rem_hours > 0 {
            Some(format!("{days}d {rem_hours}h"))
        } else {
            Some(format!("{days}d"))
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct UsageSeriesBucket {
    pub bucket_start_ms: i64,
    pub provider_id: Option<String>,
    #[serde(default)]
    pub requests: u64,
    #[serde(default)]
    pub errors: u64,
    #[serde(default)]
    pub cached_requests: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
    #[serde(default)]
    pub unpriced_request_count: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub estimated_cost_usd: f64,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BenchmarkStatus {
    pub snapshot: Option<BenchmarkSnapshot>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct BenchmarkSnapshot {
    pub run_id: String,
    pub status: String,
    #[serde(default)]
    pub total_models: usize,
    #[serde(default)]
    pub results: Vec<BenchmarkResult>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct BenchmarkResult {
    pub provider_id: String,
    pub upstream_model: String,
    pub status: String,
    pub ttft_ms: Option<f64>,
    pub tps: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativePluginStatus {
    pub market_url: String,
    pub node_available: bool,
    #[serde(default)]
    pub plugins: Vec<NativePluginSummary>,
    #[serde(default)]
    pub health: Vec<NativeHealthRecord>,
    #[serde(default)]
    pub toasts: Vec<NativePluginToast>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NativePluginToast {
    pub id: String,
    pub plugin_id: String,
    pub title: String,
    pub message: String,
    pub variant: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativePluginSummary {
    pub id: String,
    pub name: String,
    pub version: String,
    pub installed_at_ms: u64,
    #[serde(default)]
    pub unavailable_optional: BTreeMap<String, String>,
    pub description: String,
    pub description_zh: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub kinds: Vec<String>,
    pub runtime: String,
    pub mixin_provider_id: Option<String>,
    pub manifest: NativePluginManifest,
    pub activation: Option<NativePluginActivation>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativePluginActivation {
    #[serde(default)]
    pub accepted: Vec<String>,
    #[serde(default)]
    pub offered: Vec<String>,
    #[serde(default)]
    pub upstream_origins: Vec<String>,
    #[serde(default)]
    pub auth_origins: Vec<String>,
    #[serde(default)]
    pub credentials: BTreeMap<String, Vec<String>>,
}

impl NativePluginSummary {
    pub fn allows(&self, grant: &str) -> bool {
        self.activation
            .as_ref()
            .is_some_and(|a| a.accepted.iter().any(|item| item == grant))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeAccountProfiles {
    #[serde(default)]
    pub profiles: Vec<NativeAccountProfile>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NativeAccountProfile {
    pub name: String,
    pub selected: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeAccountActions {
    #[serde(default)]
    pub actions: Vec<NativeAccountAction>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NativeAccountAction {
    pub id: String,
    pub label: String,
    pub confirm: Option<String>,
    pub confirmation: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeVendorCli {
    pub installed: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeCheckins {
    pub schedule: Option<NativeCheckinSchedule>,
    #[serde(default)]
    pub accounts: Vec<NativeCheckinAccount>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NativeCheckinSchedule {
    pub time: String,
    pub timezone: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NativeCheckinAccount {
    pub slot: String,
    pub enabled: bool,
    pub outcome: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativePluginManifest {
    pub author: Option<String>,
    pub homepage: Option<String>,
    #[serde(default)]
    pub settings_schema: Vec<NativeSettingField>,
    #[serde(default)]
    pub ui: NativeUiSpec,
    #[serde(default)]
    pub capabilities: NativeCapabilities,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeCapabilities {
    pub probe: Option<NativeProbeCap>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeProbeCap {
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeSettingField {
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub options: Vec<NativeSettingOption>,
    pub key: String,
    pub label: String,
    pub description: Option<String>,
    pub kind: String,
    pub placeholder: Option<String>,
    #[serde(default)]
    pub default: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct NativeSettingOption {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeUiSpec {
    #[serde(default)]
    pub slots: Vec<String>,
    #[serde(default)]
    pub actions: Vec<NativeUiAction>,
    pub page: Option<NativeUiPage>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NativeUiPage {
    pub title: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeUiAction {
    pub input_schema: Option<serde_json::Value>,
    pub description: Option<String>,
    #[serde(default)]
    pub dangerous: bool,
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub requires_target_model: bool,
}

#[derive(Debug, Deserialize)]
pub struct NativePluginPlan {
    pub id: String,
    pub version: String,
    pub source: String,
    pub artifact: serde_json::Value,
    pub plan_digest: String,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub optional: Vec<String>,
    #[serde(default)]
    pub permissions: NativePlanPermissions,
    #[serde(default)]
    pub required_upstream_origins: Vec<String>,
    #[serde(default)]
    pub recommended_grants: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub added: Vec<NativePlanScope>,
    #[serde(default)]
    pub retained: Vec<NativePlanScope>,
    #[serde(default)]
    pub removed: Vec<NativePlanScope>,
}

#[derive(Debug, Default, serde::Serialize, Deserialize)]
pub struct NativePlanPermissions {
    #[serde(default)]
    pub upstream_origins: Vec<String>,
    #[serde(default)]
    pub auth_origins: Vec<String>,
    #[serde(default)]
    pub credentials: std::collections::BTreeMap<String, Vec<String>>,
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, serde::Serialize, Deserialize)]
pub struct NativePlanScope {
    pub scope_id: String,
    pub required: bool,
    #[serde(flatten)]
    pub details: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeMarketEntry {
    pub negotiated: Option<NativeMarketArtifact>,
    pub author: Option<String>,
    pub homepage: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    pub installed_version: Option<String>,
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub description_zh: Option<String>,
    #[serde(default)]
    pub kinds: Vec<String>,
    pub runtime: String,
    #[serde(default)]
    pub installed: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NativeMarketArtifact {
    pub version: String,
}

impl NativeMarketEntry {
    pub(crate) fn candidate_version(&self) -> &str {
        self.negotiated
            .as_ref()
            .map_or(self.version.as_str(), |artifact| artifact.version.as_str())
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeHealthRecord {
    pub updated_at_ms: u64,
    pub plugin_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub status: String,
    pub summary: String,
    pub fingerprint_score: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativePluginConfigView {
    #[serde(default)]
    pub values: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub configured_secrets: Vec<String>,
}

#[derive(Deserialize)]
pub struct NativeActionResult {
    pub ok: bool,
    pub message: String,
    pub view: Option<NativeUiView>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeUiView {
    #[serde(default)]
    pub badges: Vec<NativeUiBadge>,
    #[serde(default)]
    pub blocks: Vec<NativeUiBlock>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeUiBadge {
    pub label: String,
    #[serde(default)]
    pub tone: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeUiStatCard {
    pub label: String,
    pub value: String,
    pub sublabel: Option<String>,
    #[serde(default)]
    pub tone: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeUiProgressItem {
    pub label: String,
    pub value_text: String,
    #[serde(default)]
    pub ratio: f32,
    #[serde(default)]
    pub tone: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NativeUiKeyValue {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NativeUiBlock {
    Notice {
        title: String,
        message: String,
        #[serde(default)]
        tone: String,
    },
    SummaryCards {
        #[serde(default)]
        cards: Vec<NativeUiStatCard>,
    },
    ProgressList {
        title: String,
        #[serde(default)]
        items: Vec<NativeUiProgressItem>,
    },
    Table {
        title: String,
        #[serde(default)]
        columns: Vec<String>,
        #[serde(default)]
        rows: Vec<Vec<String>>,
    },
    KeyValues {
        title: String,
        #[serde(default)]
        items: Vec<NativeUiKeyValue>,
    },
    Badges {
        title: String,
        #[serde(default)]
        items: Vec<NativeUiBadge>,
    },
    Text {
        title: Option<String>,
        body: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn percent_entry(
        quota_id: Option<&str>,
        label: &str,
        used: Option<f64>,
        remaining: Option<f64>,
        window_seconds: Option<u64>,
        reset_in_secs: Option<i64>,
    ) -> QuotaEntry {
        QuotaEntry {
            quota_id: quota_id.map(str::to_owned),
            label: label.to_owned(),
            remaining,
            used,
            limit: Some(100.0),
            unit: Some("percent".to_owned()),
            currency: None,
            reset_at: reset_in_secs
                .map(|secs| (chrono::Utc::now() + chrono::Duration::seconds(secs)).to_rfc3339()),
            window_seconds,
            error: None,
            ..Default::default()
        }
    }

    #[test]
    fn quota_remaining_fraction_and_warning_semantics() {
        let ok = percent_entry(Some("5h"), "5h", Some(37.0), Some(63.0), Some(18_000), None);
        assert!((ok.remaining_fraction().unwrap() - 0.63).abs() < 1e-4);
        assert!(!ok.is_warning());

        let warn = percent_entry(Some("week"), "Week", None, Some(15.0), None, None);
        assert!((warn.remaining_fraction().unwrap() - 0.15).abs() < 1e-4);
        assert!(warn.is_warning());

        // Derived from `used` when `remaining` is omitted.
        let from_used = percent_entry(Some("5h"), "5h", Some(85.0), None, Some(18_000), None);
        assert!((from_used.remaining_fraction().unwrap() - 0.15).abs() < 1e-4);
        assert!(from_used.is_warning());
    }

    #[test]
    fn quota_pace_fraction_uses_explicit_or_inferred_window() {
        // Explicit 5h window with 2.5h remaining => ~50% time remaining.
        let five_h = percent_entry(
            Some("5h"),
            "5h",
            Some(37.0),
            Some(63.0),
            Some(18_000),
            Some(9_000),
        );
        let pace = five_h
            .remaining_pace_fraction()
            .expect("pace should be computed");
        assert!((pace - 0.5).abs() < 0.02, "unexpected pace: {pace}");

        // Inferred weekly window from label with 3.5d remaining => ~50% time remaining.
        let weekly = percent_entry(None, "Weekly", Some(45.0), Some(55.0), None, Some(302_400));
        assert_eq!(weekly.inferred_window_seconds(), Some(604_800));
        let week_pace = weekly.remaining_pace_fraction().expect("weekly pace");
        assert!(
            (week_pace - 0.5).abs() < 0.02,
            "unexpected week pace: {week_pace}"
        );
    }
}
