use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::ensure;
use reqwest::header::HeaderName;
use serde::{Deserialize, Serialize};

use super::oauth_binding::{OAuthBindingState, OAuthCredentialSource, ProviderOAuthBinding};

pub const CONFIG_VERSION: u32 = 4;
pub const MANUAL_MODEL_CONTEXT_WINDOW: u64 = 128_000;
pub(crate) const AUTO_REVIEW_MODEL_ID: &str = "codex-auto-review";

pub(crate) fn is_official_model_slug(model: &str) -> bool {
    model
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("gpt-"))
        || model.eq_ignore_ascii_case(AUTO_REVIEW_MODEL_ID)
}
pub fn is_native_plugin_provider(provider: &ProviderDefinition) -> bool {
    provider
        .native_plugin_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty())
}

pub fn is_auto_review_model_id(model_id: &str) -> bool {
    matches!(
        model_id.trim().to_ascii_lowercase().as_str(),
        AUTO_REVIEW_MODEL_ID | "auto" | "auto-baidu-oneapi"
    )
}

pub use crate::protocol::ProviderProtocol;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuthHeader {
    AuthorizationBearer,
    XApiKey,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BaiduAuthBridge {
    #[default]
    #[serde(alias = "ducx_app_server")]
    Disabled,
    DucxLoopback,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ProviderAuthConfig {
    pub header: ProviderAuthHeader,
    pub api_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aws_sigv4: Option<AwsSigV4AuthConfig>,
}

impl ProviderAuthConfig {
    pub fn is_configured(&self) -> bool {
        !self.api_key.trim().is_empty()
            || self
                .aws_sigv4
                .as_ref()
                .is_some_and(AwsSigV4AuthConfig::is_configured)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AwsSigV4AuthConfig {
    pub access_key_id: String,
    pub secret_access_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,
    pub region: String,
    pub service: String,
}

impl AwsSigV4AuthConfig {
    pub fn is_configured(&self) -> bool {
        !self.access_key_id.trim().is_empty()
            && !self.secret_access_key.trim().is_empty()
            && !self.region.trim().is_empty()
            && !self.service.trim().is_empty()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderModelSource {
    OpenAiCompatible {
        path: String,
    },
    BaiduOneApi,
    AwsBedrock,
    // Read the transient development tag, but keep writes compatible with released CLIs.
    #[serde(alias = "antigravity")]
    Static,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderQuotaParser {
    #[default]
    Generic,
    BaiduOneApi,
    OpenRouter,
    #[serde(rename = "deepseek")]
    DeepSeek,
    #[serde(rename = "opencode_go")]
    OpenCodeGo,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct ProviderRequestPolicy {
    /// Per-model sampling exclusions advertised by the plugin. Unknown means
    /// preserve client values, so old providers keep their wire behavior.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub plugin_no_sampling: std::collections::BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plugin_model_endpoints: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_affinity_header: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_id_headers: Vec<String>,
    #[serde(default)]
    pub mcp_bridge_for_fable: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom_headers_from_env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baidu_auth_bridge: Option<BaiduAuthBridge>,
    #[serde(
        default,
        alias = "ducc_executable",
        skip_serializing_if = "Option::is_none"
    )]
    pub ducx_executable: Option<PathBuf>,
    /// Dedicated Baidu data-report binary, independent of the auth core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_report_executable: Option<PathBuf>,
    /// Client token captured from a managed data-report warmup and reused by
    /// the Mixin reporter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_report_client_token: Option<String>,
    /// Report Baidu AI code-usage events through Mixin-managed hooks.
    #[serde(default)]
    pub baidu_code_report: bool,
}

impl ProviderRequestPolicy {
    pub fn effective_baidu_auth_bridge(&self) -> BaiduAuthBridge {
        self.baidu_auth_bridge.unwrap_or_default()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct ProviderModel {
    pub id: String,
    /// The remote gateway's selected endpoint and rates. Local origins are
    /// projected on read, never persisted as a second source of pricing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Box<super::ModelOrigin>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub manually_added: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratio: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ProviderProtocol>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_image: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_thinking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_web_search: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_tool_search: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_function_tools: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capability_probe_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities_probed_at_ms: Option<u64>,
}

/// How a provider's `selected_models` list is interpreted.
///
/// [`Self::All`] carries the pre-provider "unrestricted" default-account
/// setting: every model the account's live directory offers. It is never
/// materialized into `selected_models`, so changing the directory or the model
/// order does not rewrite the stored selection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSelectionMode {
    /// `selected_models` lists the models this provider serves.
    #[default]
    Selected,
    /// Every model of the provider's catalog is selected; the list stays empty.
    All,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ProviderDefinition {
    pub id: String,
    pub display_name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub auxiliary_model_upstream: bool,
    /// Upstream model that answers Codex guardian auto review while this
    /// provider owns the auxiliary upstream. Empty keeps auto review on the
    /// official model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_review_model: Option<String>,
    /// Selected model for Codex requests explicitly marked thread_title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_thread_title_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub website_url: Option<String>,
    pub api_path: String,
    pub model_source: ProviderModelSource,
    pub auth: ProviderAuthConfig,
    /// Credential file and account this instance is bound to. `None` keeps the
    /// preset's legacy credential lookup (AGY/Kiro/Claude Code discovery).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<ProviderOAuthBinding>,
    /// How [`Self::selected_models`] is interpreted.
    #[serde(default)]
    pub model_selection: ModelSelectionMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_beta: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_auth_cookie: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_currency: Option<String>,
    #[serde(default)]
    pub quota_parser: ProviderQuotaParser,
    #[serde(default)]
    pub request_policy: ProviderRequestPolicy,
    #[serde(default)]
    pub selected_models: Vec<String>,
    #[serde(default)]
    pub model_order: super::ModelOrder,
    #[serde(default)]
    pub new_models: Vec<String>,
    #[serde(default)]
    pub cached_models: Vec<ProviderModel>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_context_overrides: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_refreshed_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_refresh_error: Option<String>,
    /// Set when Mixin found this account in a supported local login instead of
    /// the user adding it. Holds a fingerprint of the account identity so a
    /// switched account invalidates the cached model directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovered_credential: Option<String>,
    /// Background model-list refresh chosen for this provider. `None` keeps
    /// the gateway default of refreshing on every cycle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_refresh: Option<ModelRefreshPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_warmup: Option<CacheWarmupPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_warmup: Option<QuotaWarmupPolicy>,
    /// Installed Mixin native plugin ID (e.g. `workbuddy-proxy`) that owns this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_plugin_id: Option<String>,
}

/// Whether the gateway refreshes a provider's model list in the background,
/// and how long it waits after a successful refresh. Manual
/// `provider discover` runs are not affected.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ModelRefreshPolicy {
    pub enabled: bool,
    pub interval_seconds: u64,
}

pub const CACHE_WARMUP_DEFAULT_INTERVAL_SECONDS: u64 = 240;
pub const CACHE_WARMUP_DEFAULT_MAX_DURATION_SECONDS: u64 = 1200;
pub const CACHE_WARMUP_MIN_INTERVAL_SECONDS: u64 = 30;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct CacheWarmupPolicy {
    pub enabled: bool,
    pub interval_seconds: u64,
    pub max_duration_seconds: u64,
}

impl Default for CacheWarmupPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_seconds: CACHE_WARMUP_DEFAULT_INTERVAL_SECONDS,
            max_duration_seconds: CACHE_WARMUP_DEFAULT_MAX_DURATION_SECONDS,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct QuotaWarmupPolicy {
    pub enabled: bool,
    pub local_times: Vec<String>,
    pub model: Option<String>,
}

/// Shortest background refresh interval a provider may request.
pub const MIN_MODEL_REFRESH_INTERVAL_SECONDS: u64 = 30;
/// Keep metadata-only directory revalidation on the same cycle as discovery.
pub const PROVIDER_MODEL_REFRESH_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(15 * 60);

impl ProviderDefinition {
    /// Discovery scheduling and the standalone report hook read these from
    /// storage. Neither changes how the gateway executes a request.
    pub fn clear_non_serving_metadata(&mut self) {
        self.models_refreshed_at_ms = None;
        self.request_policy.data_report_client_token = None;
    }

    pub(crate) fn same_serving_definition(&self, other: &Self) -> bool {
        let mut first = self.clone();
        let mut second = other.clone();
        first.clear_non_serving_metadata();
        second.clear_non_serving_metadata();
        first == second
    }

    /// OAuth credential file Mixin owns and may delete with this instance.
    ///
    /// A bound main or external Codex login always returns `None`: removing the
    /// provider must never delete the legacy default login.
    pub fn owned_oauth_path(&self) -> Option<std::path::PathBuf> {
        let preset = super::ProviderPreset::parse(self.preset_id.as_deref()?).ok()?;
        match preset {
            super::ProviderPreset::OpenAi => match self.oauth.as_ref() {
                Some(binding) => binding
                    .source
                    .is_mixin_owned()
                    .then(|| binding.path(&self.id)),
                // Instances from before bindings kept their login in the
                // per-instance account file; that file stays Mixin's to remove.
                None => Some(crate::platform::oauth::account_oauth_path(&self.id)),
            },
            super::ProviderPreset::Agy
            | super::ProviderPreset::Kiro
            | super::ProviderPreset::ChatGptApi
            | super::ProviderPreset::GeminiCli
            | super::ProviderPreset::Copilot => Some(if self.id == preset.as_str() {
                crate::platform::oauth::oauth_path(preset.as_str())
            } else {
                crate::platform::oauth::account_oauth_path(&self.id)
            }),
            _ => None,
        }
    }

    /// Credential file this instance reads for login, inference, discovery and
    /// quota. A stored binding decides the source; otherwise the preset's
    /// legacy path applies.
    pub fn oauth_credential_path(&self) -> Option<std::path::PathBuf> {
        if let Some(binding) = &self.oauth {
            return Some(binding.path(&self.id));
        }
        let owned = self.owned_oauth_path()?;
        match (self.id.as_str(), self.preset_id.as_deref()) {
            ("gemini-cli", Some("gemini-cli")) if !owned.exists() => {
                return Some(crate::platform::oauth::gemini_cli_oauth_path());
            }
            ("copilot", Some("copilot")) if !owned.exists() => {
                if let Some((path, _)) = super::auth::copilot::discover_local_copilot_token() {
                    return Some(path);
                }
            }
            _ => {}
        }
        Some(owned)
    }

    /// Whether this instance backs the migrated default account.
    pub fn is_default_account_binding(&self) -> bool {
        self.oauth
            .as_ref()
            .is_some_and(ProviderOAuthBinding::is_default_account)
    }

    /// Read-only credential health of a bound instance. `None` for providers
    /// that do not use an OAuth binding.
    pub fn oauth_binding_state(&self) -> Option<OAuthBindingState> {
        self.oauth.as_ref().map(|binding| binding.state(&self.id))
    }

    /// Models this provider currently serves. [`ModelSelectionMode::All`]
    /// projects the live directory instead of storing a list.
    pub fn effective_selected_models(&self) -> Vec<String> {
        if self.model_selection == ModelSelectionMode::Selected {
            return self.selected_models.clone();
        }
        let mut models = self
            .cached_models
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>();
        models.sort_by(|left, right| super::compare_model_ids(left, right));
        self.model_order.apply(&mut models);
        models
    }

    /// Whether this provider serves `model_id` under its selection mode.
    pub fn selects_model(&self, model_id: &str) -> bool {
        match self.model_selection {
            ModelSelectionMode::Selected => self
                .selected_models
                .iter()
                .any(|selected| selected == model_id),
            ModelSelectionMode::All => self.cached_models.iter().any(|model| model.id == model_id),
        }
    }

    /// Drop the cached account directory after the bound credential changed.
    pub fn invalidate_account_catalog(&mut self) {
        self.cached_models.clear();
        self.new_models.clear();
        self.models_refreshed_at_ms = None;
        self.models_refresh_error = Some(super::local_oauth::PENDING_REFRESH.to_owned());
    }

    pub fn is_legacy_oauth_instance(&self) -> bool {
        self.preset_id
            .as_deref()
            .and_then(|id| super::ProviderPreset::parse(id).ok())
            .is_some_and(|preset| {
                matches!(
                    preset,
                    super::ProviderPreset::Agy
                        | super::ProviderPreset::Kiro
                        | super::ProviderPreset::ChatGptApi
                        | super::ProviderPreset::GeminiCli
                        | super::ProviderPreset::Copilot
                ) && self.id == preset.as_str()
            })
    }

    pub fn apply_model_order(&mut self) {
        self.cached_models
            .sort_by(|left, right| super::compare_model_ids(&left.id, &right.id));
        self.model_order.apply(&mut self.selected_models);
    }

    /// Whether this provider's model catalog declares real per-model
    /// capabilities. Capability and web-search probes are paid completions,
    /// so such providers are never probed.
    pub fn declares_model_capabilities(&self) -> bool {
        is_native_plugin_provider(self)
            || self.model_source == ProviderModelSource::BaiduOneApi
            || crate::provider::spec_for(self.preset_id.as_deref()).declares_model_capabilities
    }

    pub fn cache_warmup_policy(&self) -> Option<CacheWarmupPolicy> {
        self.cache_warmup
    }

    pub fn quota_warmup_policy(&self) -> Option<&QuotaWarmupPolicy> {
        self.quota_warmup
            .as_ref()
            .filter(|_| matches!(self.preset_id.as_deref(), Some("openai" | "agy")))
    }

    fn validate_warmup(&self) -> anyhow::Result<()> {
        if let Some(policy) = self.cache_warmup {
            ensure!(
                policy.interval_seconds >= CACHE_WARMUP_MIN_INTERVAL_SECONDS
                    && policy.max_duration_seconds >= policy.interval_seconds,
                "provider {} cache warmup needs an interval of at least {} seconds and a duration at least as long as the interval",
                self.id,
                CACHE_WARMUP_MIN_INTERVAL_SECONDS
            );
        }
        if let Some(policy) = &self.quota_warmup {
            ensure!(
                self.quota_warmup_policy().is_some(),
                "provider {} supports quota warmup only with OpenAI or AGY",
                self.id
            );
            let mut seen = HashSet::new();
            for time in &policy.local_times {
                let parsed = chrono::NaiveTime::parse_from_str(time, "%H:%M")?;
                ensure!(
                    parsed.format("%H:%M").to_string() == *time && seen.insert(time),
                    "provider {} quota warmup times must be unique HH:MM values",
                    self.id
                );
            }
            ensure!(
                !policy.enabled
                    || (!policy.local_times.is_empty()
                        && policy.model.as_deref().is_some_and(|model| {
                            !model.trim().is_empty() && self.selects_model(model)
                        })),
                "provider {} quota warmup needs a local time and a selected upstream model",
                self.id
            );
        }
        Ok(())
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        validate_provider_id(&self.id)?;
        self.validate_warmup()?;
        if let Some(binding) = &self.oauth {
            let preset = self.preset_id.as_deref();
            match binding.source {
                OAuthCredentialSource::Main | OAuthCredentialSource::ExternalCodex => {
                    ensure!(
                        preset == Some("openai"),
                        "provider {} can bind a main or external Codex login only to the openai preset",
                        self.id
                    );
                }
                OAuthCredentialSource::Account => {
                    ensure!(
                        matches!(preset, Some("openai" | "agy" | "kiro" | "claude-code")),
                        "provider {} cannot bind an OAuth account for preset {preset:?}",
                        self.id
                    );
                }
            }
        }
        if self.model_selection == ModelSelectionMode::All {
            ensure!(
                self.selected_models.is_empty(),
                "provider {} selects every model, so it cannot list selected models",
                self.id
            );
        }
        ensure!(
            !self.display_name.trim().is_empty(),
            "provider {} display name must not be empty",
            self.id
        );
        validate_base_url(self)?;
        if self.is_remote_mixin() {
            super::remote::validate(self)?;
        }
        for (model, context_window) in &self.model_context_overrides {
            ensure!(
                *context_window > 0,
                "provider {} model {model} context override must be greater than zero",
                self.id
            );
        }
        validate_path(&self.id, "API", &self.api_path)?;
        if let ProviderModelSource::OpenAiCompatible { path } = &self.model_source {
            validate_path(&self.id, "models", path)?;
        }
        validate_request_policy_headers(&self.id, &self.request_policy)?;
        for (header, variable) in &self.request_policy.custom_headers_from_env {
            let parsed_header = HeaderName::from_bytes(header.as_bytes());
            ensure!(
                parsed_header.is_ok(),
                "provider {} has invalid custom header name {header}",
                self.id,
            );
            let header = parsed_header.expect("header checked above");
            ensure!(
                !is_forbidden_custom_header(&header),
                "provider {} cannot configure custom header {header}",
                self.id,
            );
            ensure!(
                is_valid_env_variable_name(variable),
                "provider {} has invalid environment variable name {variable} for custom header {header}",
                self.id,
            );
        }
        if self.request_policy.baidu_auth_bridge.is_some()
            || self.request_policy.ducx_executable.is_some()
            || self.request_policy.data_report_executable.is_some()
            || self.request_policy.data_report_client_token.is_some()
            || self.request_policy.baidu_code_report
        {
            ensure!(
                self.model_source == ProviderModelSource::BaiduOneApi,
                "provider {} can configure a Baidu authentication bridge only for Baidu OneAPI",
                self.id
            );
        }
        if let Some(executable) = &self.request_policy.ducx_executable {
            ensure!(
                executable.is_absolute(),
                "provider {} DUCX executable path must be absolute",
                self.id
            );
            let expected_layout = match self.request_policy.effective_baidu_auth_bridge() {
                BaiduAuthBridge::DucxLoopback => Some((".baidu-cx", "baidu-cx")),
                BaiduAuthBridge::Disabled => None,
            };
            if let Some((root_name, install_name)) = expected_layout {
                let install = executable.parent().and_then(Path::parent);
                let root = install.and_then(Path::parent);
                ensure!(
                    install
                        .and_then(Path::file_name)
                        .and_then(|name| name.to_str())
                        == Some(install_name)
                        && root
                            .and_then(Path::file_name)
                            .and_then(|name| name.to_str())
                            == Some(root_name),
                    "provider {} {:?} executable path does not match the managed {root_name}/{install_name}/bin layout",
                    self.id,
                    self.request_policy.effective_baidu_auth_bridge()
                );
            }
        }
        if let Some(executable) = &self.request_policy.data_report_executable {
            ensure!(
                executable.is_absolute(),
                "provider {} data-report executable path must be absolute",
                self.id
            );
        }
        if self.quota_parser == ProviderQuotaParser::BaiduOneApi && self.quota_url.is_some() {
            ensure!(
                self.quota_username
                    .as_deref()
                    .is_some_and(|username| !username.trim().is_empty()),
                "provider {} requires a quota username for Baidu OneAPI quota",
                self.id
            );
        }
        if self.quota_parser == ProviderQuotaParser::OpenCodeGo {
            let workspace_id = self
                .quota_workspace_id
                .as_deref()
                .map(str::trim)
                .unwrap_or_default();
            let auth_cookie = self
                .quota_auth_cookie
                .as_deref()
                .map(str::trim)
                .unwrap_or_default();
            ensure!(
                (workspace_id.is_empty() && auth_cookie.is_empty())
                    || (!workspace_id.is_empty() && !auth_cookie.is_empty()),
                "provider {} requires both quota workspace ID and auth cookie for OpenCode Go quota",
                self.id
            );
        }
        // OAuth credentials have a separate lifecycle from the provider
        // definition. A login can be missing while a draft awaits sign-in or
        // a configured provider awaits reauthorization.
        let oauth_login = self
            .preset_id
            .as_deref()
            .and_then(|id| super::ProviderPreset::parse(id).ok())
            .is_some_and(super::ProviderPreset::supports_oauth_login);
        if self.enabled && !oauth_login {
            ensure!(
                self.has_configured_credentials(),
                "enabled provider {} must configure credentials",
                self.id
            );
        }
        if let Some(aws) = &self.auth.aws_sigv4 {
            ensure!(
                self.auth.api_key.trim().is_empty(),
                "provider {} cannot configure both an API key and AWS SigV4 credentials",
                self.id
            );
            ensure!(
                aws.is_configured(),
                "provider {} must configure AWS access key ID, secret access key, region, and service",
                self.id
            );
            ensure!(
                self.preset_id.as_deref() == Some("aws-bedrock")
                    && self.protocol == ProviderProtocol::AnthropicMessages,
                "provider {} can use AWS SigV4 only with the aws-bedrock Anthropic preset",
                self.id
            );
        }
        ensure_unique_model_ids(&self.id, "selected", &self.selected_models)?;
        ensure_unique_model_ids(&self.id, "new", &self.new_models)?;
        let cached_ids = self
            .cached_models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>();
        ensure_unique_model_ids(&self.id, "cached", &cached_ids)?;
        for model in &self.cached_models {
            if let Some(max_output_tokens) = model.max_output_tokens {
                ensure!(
                    max_output_tokens > 0,
                    "provider {} model {} output limit must be greater than zero",
                    self.id,
                    model.id
                );
            }
        }
        let cached_ids = cached_ids.into_iter().collect::<HashSet<_>>();
        for model_id in &self.new_models {
            ensure!(
                cached_ids.contains(model_id.as_str()),
                "provider {} marks unavailable model {model_id} as new",
                self.id
            );
        }
        let selection_scope = if self.model_selection == ModelSelectionMode::All {
            self.cached_models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>()
        } else {
            self.selected_models
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        };
        if let Some(auto_review_model) = self.auto_review_model.as_deref().map(str::trim) {
            ensure!(
                !auto_review_model.is_empty(),
                "provider {} auto review model must not be empty",
                self.id
            );
            ensure!(
                selection_scope
                    .iter()
                    .any(|selected| selected.eq_ignore_ascii_case(auto_review_model)),
                "provider {} auto review model {auto_review_model} is not one of its selected models",
                self.id
            );
        }
        if let Some(model) = self.codex_thread_title_model.as_deref() {
            ensure!(
                !model.trim().is_empty() && selection_scope.contains(&model),
                "provider {} thread title model {model} is not one of its selected models",
                self.id
            );
        }
        Ok(())
    }

    pub fn has_configured_credentials(&self) -> bool {
        if is_native_plugin_provider(self) || self.auth.is_configured() {
            return true;
        }
        match self.preset_id.as_deref() {
            Some("openai" | "agy" | "kiro") => true,
            Some("claude-code") => {
                crate::platform::oauth::claude_code_isolated_login_exists(&self.id)
                    || (self.id == "claude-code"
                        && super::local_oauth::inspect(
                            super::ProviderPreset::ClaudeCode,
                            &super::local_oauth::Locations::current(),
                        )
                        .is_some())
            }
            Some("chatgpt-api") => self
                .oauth_credential_path()
                .is_some_and(|path| super::auth::chatgpt_api::local_oauth_ready(&path)),
            Some("gemini-cli") => self
                .oauth_credential_path()
                .is_some_and(|path| super::auth::gemini_cli::local_oauth_ready(&path)),
            Some("copilot") => self
                .oauth_credential_path()
                .is_some_and(|path| super::auth::copilot::local_oauth_ready(&path)),
            _ => false,
        }
    }

    /// Drop an auto review model the provider no longer offers, so an upstream
    /// model list change cannot invalidate the stored provider.
    pub fn prune_stale_auto_review_model(&mut self) {
        let Some(auto_review_model) = self.auto_review_model.as_deref().map(str::trim) else {
            return;
        };
        if !self
            .effective_selected_models()
            .iter()
            .any(|selected| selected.eq_ignore_ascii_case(auto_review_model))
        {
            self.auto_review_model = None;
        }
    }

    pub fn readiness(&self) -> ProviderReadiness {
        self.readiness_with_binding().0
    }

    /// Give provider lists the exact login observation used for readiness.
    /// A second lookup could see a different account after a concurrent switch.
    pub fn readiness_with_binding(&self) -> (ProviderReadiness, Option<OAuthBindingState>) {
        let available_models = self
            .cached_models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<HashSet<_>>();
        let selected_models = self.effective_selected_models();
        let unavailable_selected_model_count = selected_models
            .iter()
            .filter(|model| !available_models.contains(model.as_str()))
            .count();
        let routable_model_count = selected_models
            .len()
            .saturating_sub(unavailable_selected_model_count);
        let mut issues = Vec::new();
        let binding = self.oauth_binding_state();
        if !self.has_configured_credentials() {
            issues.push("credentials_missing".to_owned());
        } else if let Some(OAuthBindingState::ReauthRequired(issue)) = &binding {
            issues.push(issue.as_str().to_owned());
        }
        if routable_model_count == 0 {
            issues.push("no_routable_models".to_owned());
        }
        if unavailable_selected_model_count > 0 {
            issues.push("selected_models_unavailable".to_owned());
        }
        if self.models_refresh_error.is_some() {
            issues.push("model_refresh_failed".to_owned());
        }
        let status = if !self.enabled {
            ProviderReadinessStatus::Disabled
        } else if issues.is_empty() {
            ProviderReadinessStatus::Healthy
        } else {
            ProviderReadinessStatus::Degraded
        };
        let readiness = ProviderReadiness {
            status,
            routable_model_count,
            selected_model_count: selected_models.len(),
            available_model_count: self.cached_models.len(),
            unavailable_selected_model_count,
            models_refreshed_at_ms: self.models_refreshed_at_ms,
            last_model_refresh_error: self.models_refresh_error.clone(),
            issues,
        };
        (readiness, binding)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderReadinessStatus {
    Healthy,
    Degraded,
    Disabled,
}

impl ProviderReadinessStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Disabled => "disabled",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProviderReadiness {
    pub status: ProviderReadinessStatus,
    pub routable_model_count: usize,
    pub selected_model_count: usize,
    pub available_model_count: usize,
    pub unavailable_selected_model_count: usize,
    pub models_refreshed_at_ms: Option<u64>,
    pub last_model_refresh_error: Option<String>,
    pub issues: Vec<String>,
}

pub(crate) fn validate_provider_id(id: &str) -> anyhow::Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= 64,
        "provider id must contain between 1 and 64 characters"
    );
    ensure!(
        !matches!(id, "official" | "mixin"),
        "provider id {id} is reserved"
    );
    ensure!(
        id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        }),
        "provider id {id} may only contain lowercase letters, numbers, '.', '_' and '-'"
    );
    ensure!(
        id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            && id.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric),
        "provider id {id} must start and end with a letter or number"
    );
    Ok(())
}

fn validate_path(provider_id: &str, label: &str, path: &str) -> anyhow::Result<()> {
    ensure!(
        path.starts_with('/') && !path.starts_with("//"),
        "provider {provider_id} {label} path must start with one '/'"
    );
    ensure!(
        !path.contains('?') && !path.contains('#'),
        "provider {provider_id} {label} path must not contain query parameters or fragments"
    );
    Ok(())
}

fn validate_base_url(provider: &ProviderDefinition) -> anyhow::Result<()> {
    let provider_id = &provider.id;
    let url = reqwest::Url::parse(&provider.base_url)
        .map_err(|error| anyhow::anyhow!("provider {provider_id} has invalid base URL: {error}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "provider {provider_id} base URL must use http or https"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "provider {provider_id} base URL must not contain credentials, query parameters, or fragments"
    );
    if provider.preset_id.as_deref() == Some("openai") {
        let spec = super::spec_for(Some("openai"));
        // The subprocess gateway fixtures use an HTTP loopback backend.
        let local_fixture = cfg!(debug_assertions)
            && url.scheme() == "http"
            && url.host().is_some_and(|host| match host {
                url::Host::Ipv4(address) => address.is_loopback(),
                url::Host::Ipv6(address) => address.is_loopback(),
                url::Host::Domain(host) => host == "localhost",
            });
        ensure!(
            local_fixture
                || (url.as_str().trim_end_matches('/') == spec.base_url
                    && provider.api_path == spec.api_path
                    && provider.protocol == spec.protocol),
            "provider {provider_id} must use the Codex Responses endpoint with ChatGPT OAuth"
        );
    }
    Ok(())
}

fn validate_request_policy_headers(
    provider_id: &str,
    policy: &ProviderRequestPolicy,
) -> anyhow::Result<()> {
    if let Some(header) = &policy.session_affinity_header {
        validate_policy_header(provider_id, "session affinity", header)?;
    }
    ensure!(
        policy.request_id_headers.len() <= 8,
        "provider {provider_id} configures too many request_id_headers"
    );
    let mut seen_policy_headers = HashSet::new();
    if let Some(affinity) = &policy.session_affinity_header {
        seen_policy_headers.insert(affinity.to_ascii_lowercase());
    }
    for header in &policy.request_id_headers {
        validate_policy_header(provider_id, "request id", header)?;
        ensure!(
            seen_policy_headers.insert(header.to_ascii_lowercase()),
            "provider {provider_id} has duplicate or conflicting request id header {header}"
        );
    }
    Ok(())
}

fn validate_policy_header(provider_id: &str, label: &str, header: &str) -> anyhow::Result<()> {
    ensure!(
        is_valid_header_name(header),
        "provider {provider_id} has invalid {label} header {header}"
    );
    let parsed = HeaderName::from_bytes(header.as_bytes()).map_err(|_| {
        anyhow::anyhow!("provider {provider_id} has invalid {label} header {header}")
    })?;
    ensure!(
        !is_forbidden_custom_header(&parsed),
        "provider {provider_id} cannot configure {label} header {header}"
    );
    Ok(())
}

fn is_valid_header_name(header: &str) -> bool {
    !header.is_empty()
        && header.len() <= 64
        && header.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn is_forbidden_custom_header(name: &HeaderName) -> bool {
    name.as_str().starts_with("proxy-")
        || matches!(
            name.as_str(),
            "authorization"
                | "proxy-authorization"
                | "host"
                | "cookie"
                | "comate_custom_header"
                | "connection"
                | "content-length"
                | "keep-alive"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "x-api-key"
                | "x-goog-api-key"
                | "x-codex-mixin-client-key"
        )
}

fn is_valid_env_variable_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}

fn ensure_unique_model_ids<T: AsRef<str>>(
    provider_id: &str,
    label: &str,
    model_ids: &[T],
) -> anyhow::Result<()> {
    let mut seen = HashSet::with_capacity(model_ids.len());
    for model_id in model_ids {
        let model_id = model_id.as_ref();
        ensure!(
            !model_id.trim().is_empty(),
            "provider {provider_id} contains an empty {label} model id"
        );
        ensure!(
            seen.insert(model_id),
            "provider {provider_id} contains duplicate {label} model {model_id}"
        );
    }
    Ok(())
}

const fn default_true() -> bool {
    true
}

const fn is_false(value: &bool) -> bool {
    !*value
}
