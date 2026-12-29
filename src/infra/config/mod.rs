use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};

use crate::error::ErrorReason;
use crate::provider::{CONFIG_VERSION, DefaultOpenAiAccount, ProviderDefinition, ProviderRegistry};

mod context;
mod cors;
mod failover;
mod fusion;
pub(crate) mod sharing;
pub use context::{
    ContextSettings, DEFAULT_GROWTH_THRESHOLD_TOKENS, DEFAULT_MAX_INTERNAL_ROUNDS,
    DEFAULT_MAX_TIER, DEFAULT_PRESSURE_RATIO, DEFAULT_PROTECTED_MESSAGES, DEFAULT_PROTECTED_TOKENS,
    DEFAULT_URGENT_RATIO,
};
pub(crate) use cors::{valid_cors_origin, validate_cors_origins};
pub use failover::{
    FailoverActivity, FailoverRoute, FailoverSwitch, MAX_FAILOVER_FALLBACKS,
    validate_failover_model_references, validate_failover_routes,
};
pub(crate) use failover::{
    load_failover_activity, resolve_failover_target, save_failover_activity,
};
pub use fusion::{
    CriticToolsConfig, FUSION_MODEL_PREFIX, FUSION_POLICY_VERSION, FusionDecisionRule,
    FusionEffort, FusionMode, FusionModelRole, FusionPolicy, FusionProfile, FusionTimeRoute,
    FusionWorkflowPattern, LEGACY_FUSION_MODEL_PREFIX, OFFICIAL_MODEL_PREFIX,
    VALID_FUSION_REASONING_EFFORTS, validate_fusion_model_references, validate_fusion_profiles,
};
pub(crate) mod devices;
mod migration;
mod storage;
#[allow(unused_imports)] // Consumed by the provider control plane.
pub(crate) use storage::{
    CommitStepError, PendingOAuthWrite, load_stored_config_from_path_unlocked,
    mutate_stored_config_and_then, mutate_stored_config_with_credential,
    mutate_stored_config_with_credential_and_then,
};
pub use storage::{
    ensure_compaction_secret, ensure_gateway_api_key, ensure_gateway_client_key,
    ensure_gateway_client_key_at_path, export_stored_config, gateway_client_key_exists,
    gateway_client_key_exists_at_path, import_stored_config, load_stored_config,
    load_stored_config_from_path, load_stored_config_read_only, lock_state_for_write,
    mutate_stored_config, mutate_stored_config_at_path, reconcile_stored_codex_primary,
    revoke_gateway_client_key, revoke_gateway_client_key_at_path, save_stored_config,
    save_stored_config_to_path, stored_config_path,
};

pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 16_384;

pub(crate) fn validate_official_model_selection(
    provider: &ProviderDefinition,
    model: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        provider.model_selection == crate::provider::ModelSelectionMode::All
            || model.eq_ignore_ascii_case(crate::provider::AUTO_REVIEW_MODEL_ID)
            || provider
                .selected_models
                .iter()
                .any(|selected| selected.eq_ignore_ascii_case(model)),
        "official model is not selected: {model}"
    );
    Ok(())
}

pub(crate) fn stored_default_openai_provider(
    config: &StoredGatewayConfig,
) -> Option<&ProviderDefinition> {
    let id = config.default_openai_account.as_ref()?.instance_id()?;
    config.providers.iter().find(|provider| {
        provider.id == id
            && provider.preset_id.as_deref()
                == Some(crate::provider::ProviderPreset::OpenAi.as_str())
    })
}

/// Default listener: loopback only on port 8317, falling back to a free port
/// in 8000-9000 when it is taken. Binding wider generates a gateway API key
/// that public peers must send.
pub const DEFAULT_GATEWAY_BIND: &str = "127.0.0.1:8317";

/// Address clients should dial for a gateway listening on `bind`.
///
/// The unspecified address (`0.0.0.0` / `::`) is valid for listening but not
/// a portable destination, so clients on this host use loopback instead.
pub fn client_address(bind: SocketAddr) -> SocketAddr {
    match bind.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bind.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), bind.port())
        }
        _ => bind,
    }
}

pub use crate::protocol::ThinkingMode;

#[derive(Clone, Debug, PartialEq)]
pub struct GatewayConfig {
    pub bind: SocketAddr,
    pub providers: Vec<ProviderDefinition>,
    /// Instance that holds the legacy default ChatGPT account.
    ///
    /// Kept out of `providers` on purpose: PR 1 must not register the migrated
    /// account's models as public routes or catalog entries yet. `None` means
    /// the account was never onboarded or was removed.
    pub default_openai_provider: Option<ProviderDefinition>,
    /// Credential path for the default account, resolved at build time from the
    /// instance binding. Outbound code uses this instead of guessing from the
    /// inbound compatibility path (`codex_auth_path`).
    pub default_openai_auth_path: Option<PathBuf>,
    pub official_responses_url: String,
    pub official_ech_proxy: bool,
    pub official_ech_fallback_reason: Option<String>,
    pub provider_ech: BTreeMap<String, EchSettings>,
    pub codex_auth_path: PathBuf,
    pub gateway_api_key: Option<String>,
    pub gateway_api_keys: Vec<crate::gateway_access::GatewayApiKey>,
    pub cors_allowed_origins: Vec<String>,
    pub gateway_client_keys: crate::gateway_access::GatewayClientKeys,
    pub accept_codex_oauth: bool,
    pub official_selected_models: Option<Vec<String>>,
    pub default_max_tokens: u64,
    pub default_context_window: u64,
    pub request_timeout: Duration,
    pub thinking_mode: ThinkingMode,
    pub enable_web_search_tool: bool,
    pub web_search_tool_type: String,
    pub web_search_max_uses: Option<u64>,
    pub fusion_profiles: Vec<FusionProfile>,
    pub failover_routes: Vec<FailoverRoute>,
    pub context: ContextSettings,
}

impl GatewayConfig {
    /// Share one constant-time comparison for the inbound gate and the
    /// public key label. Never project the bearer itself into plugin input.
    pub(crate) fn gateway_key_identity(&self, actual: &str) -> Option<(&str, &str)> {
        use subtle::ConstantTimeEq;
        let matches_key = |expected: &str| bool::from(actual.as_bytes().ct_eq(expected.as_bytes()));
        if self.gateway_api_key.as_deref().is_some_and(matches_key) {
            return Some(("gateway", "gateway"));
        }
        self.gateway_api_keys
            .iter()
            .find(|entry| matches_key(&entry.key))
            .map(|entry| (entry.id.as_str(), entry.name.as_str()))
    }

    /// The provider instance that holds the legacy default ChatGPT account.
    ///
    /// Outbound callers use this instead of guessing from the preset or from
    /// whichever provider happens to carry credentials.
    pub fn default_openai_provider(&self) -> Option<&ProviderDefinition> {
        self.default_openai_provider.as_ref()
    }

    pub fn from_stored_config() -> anyhow::Result<Self> {
        Self::from_config_snapshot(load_stored_config()?)
    }

    pub(crate) fn from_config_snapshot(
        snapshot: Option<StoredGatewayConfig>,
    ) -> anyhow::Result<Self> {
        let stored_config = match snapshot {
            Some(config) => config,
            None => {
                anyhow::ensure!(
                    crate::provider::official_auth_available(&default_codex_auth_path())?
                        || !crate::provider::local_oauth::discover(&[])?.is_empty(),
                    ErrorReason::SetupRequired.error(
                        "provider configuration is missing; run providers add --preset openai or add another provider",
                    )
                );
                initial_stored_config()?
            }
        };
        Self::from_stored_config_value(stored_config)
    }

    /// Fetch the stored gateway key for a client, validating its shape.
    pub fn require_client_key(
        &self,
        client: crate::gateway_access::GatewayClient,
    ) -> anyhow::Result<String> {
        let name = client.display_name().to_owned();
        let key = self
            .gateway_client_keys
            .get(client)
            .ok_or_else(|| anyhow!("{name} client key is missing"))?;
        anyhow::ensure!(
            !key.trim().is_empty(),
            "{name} client key must not be empty"
        );
        anyhow::ensure!(key == key.trim(), "{name} client key has whitespace");
        Ok(key.to_owned())
    }

    fn from_stored_config_value(mut stored_config: StoredGatewayConfig) -> anyhow::Result<Self> {
        ensure_config_version(stored_config.config_version)?;
        validate_cors_origins(&stored_config.cors_allowed_origins)?;
        // Local AGY/Kiro logins join the runtime view without being saved.
        stored_config.providers =
            crate::provider::local_oauth::runtime_providers(stored_config.providers)?;
        stored_config.apply_model_order();
        let default_openai_provider_id = stored_config
            .default_openai_account
            .as_ref()
            .and_then(DefaultOpenAiAccount::instance_id)
            .map(str::to_owned);
        let mut default_openai_provider = None;
        if let Some(provider_id) = default_openai_provider_id {
            let index = stored_config.providers.iter().position(|provider| {
                provider.id == provider_id
                    && provider.preset_id.as_deref()
                        == Some(crate::provider::ProviderPreset::OpenAi.as_str())
            });
            if let Some(index) = index {
                if stored_config.providers[index].is_default_account_binding() {
                    default_openai_provider = Some(stored_config.providers.remove(index));
                } else {
                    // A named Mixin-owned OpenAI account passively marked as the
                    // active Codex primary keeps its suffixed routes in
                    // `providers` while also serving bare official models.
                    default_openai_provider = Some(stored_config.providers[index].clone());
                }
            }
        }
        let default_openai_auth_path = default_openai_provider.as_ref().and_then(|provider| {
            provider
                .oauth
                .as_ref()
                .map(|binding| binding.path(&provider.id))
        });
        if stored_config.providers.is_empty()
            && default_openai_provider.is_none()
            && !crate::provider::official_auth_available(&default_codex_auth_path())?
        {
            anyhow::bail!(
                "provider configuration is empty; run `codex-mixin provider add --preset <preset> --key <key>`"
            );
        }
        ProviderRegistry::new(stored_config.providers.clone())?;
        let bind = stored_config
            .gateway_bind
            .clone()
            .unwrap_or_else(|| DEFAULT_GATEWAY_BIND.to_owned())
            .parse()
            .context("invalid stored gateway bind")?;
        let mut fusion_profiles = stored_config.fusion_profiles;
        migrate_legacy_fusion_critic_tool_limits(&mut fusion_profiles);
        fusion_profiles.retain(|profile| {
            !stored_config
                .disabled_routes
                .contains(&profile.model_slug())
        });
        let mut failover_routes = stored_config.failover_routes;
        failover_routes
            .retain(|route| !stored_config.disabled_routes.contains(&route.entry_model()));
        let config = Self {
            bind,
            providers: stored_config.providers,
            default_openai_provider,
            default_openai_auth_path,
            official_responses_url: "https://chatgpt.com/backend-api/codex/responses".to_owned(),
            codex_auth_path: default_codex_auth_path(),
            gateway_api_key: stored_config.gateway_api_key,
            gateway_api_keys: stored_config.gateway_api_keys,
            cors_allowed_origins: stored_config.cors_allowed_origins,
            gateway_client_keys: stored_config.gateway_client_keys,
            accept_codex_oauth: true,
            official_ech_fallback_reason: stored_config.official_ech_fallback_reason,
            official_ech_proxy: stored_config.official_ech_proxy,
            provider_ech: stored_config.provider_ech,
            official_selected_models: stored_config.official_selected_models,
            default_max_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            default_context_window: 1_000_000,
            request_timeout: Duration::from_millis(600_000),
            thinking_mode: ThinkingMode::Auto,
            enable_web_search_tool: true,
            web_search_tool_type: "web_search_20250305".to_owned(),
            web_search_max_uses: Some(3),
            fusion_profiles,
            failover_routes,
            context: stored_config.context,
        };
        validate_fusion_profiles(&config.fusion_profiles)?;
        validate_failover_routes(&config.failover_routes)?;
        Ok(config)
    }

    /// Enabled routes as client-visible models. Every client export and the
    /// gateway catalog list routes from here, so names and capabilities stay
    /// identical across clients. Routes always speak OpenAI Responses.
    pub fn route_models(&self) -> Vec<crate::provider::ProviderModel> {
        let fusion = self.fusion_profiles.iter().map(|profile| {
            let description = match profile.mode {
                FusionMode::Orchestration => format!(
                    "Adaptive Fusion ({}): fast {}, {} critic models, judged by {}, root {}",
                    profile.effort.as_str(),
                    profile.fallback_fast_model(),
                    profile.critic_models.len(),
                    profile.judge_model,
                    profile.final_model
                ),
                FusionMode::TimeRotation => format!(
                    "Fusion time rotation: {} scheduled ranges, defaulting to {}",
                    profile.time_routes.len(),
                    profile.final_model
                ),
            };
            let caps = self.fusion_route_capabilities(profile);
            route_model(profile.model_slug(), description, caps)
        });
        let failover = self
            .failover_routes
            .iter()
            .filter(|route| route.id.is_some())
            .map(|route| {
                let description = format!(
                    "Never stuck: {} first, then {} when it fails",
                    route.source,
                    route.fallbacks.join(", ")
                );
                let caps = self.failover_route_capabilities(route);
                route_model(route.entry_model(), description, caps)
            });
        fusion.chain(failover).collect()
    }

    /// Member model references that handle main conversation turns for a
    /// virtual route slug (`auto/<id>` or legacy `mixin/fusion/<id>`).
    pub(crate) fn route_primary_member_models(&self, route_slug: &str) -> Option<Vec<String>> {
        let profile_id = route_slug
            .strip_prefix(FUSION_MODEL_PREFIX)
            .or_else(|| route_slug.strip_prefix(LEGACY_FUSION_MODEL_PREFIX))?;
        if let Some(route) = self
            .failover_routes
            .iter()
            .find(|route| route.id.as_deref() == Some(profile_id))
        {
            let mut members = Vec::with_capacity(1 + route.fallbacks.len());
            members.push(route.source.clone());
            for fallback in &route.fallbacks {
                if !members.iter().any(|existing| existing == fallback) {
                    members.push(fallback.clone());
                }
            }
            return Some(members);
        }
        let profile = self
            .fusion_profiles
            .iter()
            .find(|profile| profile.id == profile_id)?;
        Some(fusion_primary_members(profile))
    }

    pub(crate) fn route_fusion_profile(&self, route_slug: &str) -> Option<&FusionProfile> {
        let profile_id = route_slug
            .strip_prefix(FUSION_MODEL_PREFIX)
            .or_else(|| route_slug.strip_prefix(LEGACY_FUSION_MODEL_PREFIX))?;
        if self
            .failover_routes
            .iter()
            .any(|route| route.id.as_deref() == Some(profile_id))
        {
            return None;
        }
        self.fusion_profiles
            .iter()
            .find(|profile| profile.id == profile_id)
    }

    fn fusion_route_capabilities(&self, profile: &FusionProfile) -> RouteCapabilities {
        let members = fusion_primary_members(profile);
        let member_caps: Vec<RouteCapabilities> = members
            .iter()
            .map(|reference| self.member_capabilities(reference))
            .collect();
        let context_window =
            min_positive(member_caps.iter().filter_map(|caps| caps.context_window));
        let max_output_tokens =
            min_positive(member_caps.iter().filter_map(|caps| caps.max_output_tokens));
        let supports_thinking =
            aggregate_any_member_options(member_caps.iter().map(|caps| caps.supports_thinking));
        let (supports_image, supports_web_search) = match profile.mode {
            FusionMode::Orchestration => {
                // Any member with vision can answer an image turn directly.
                let supports_image = aggregate_any_member_options(
                    profile
                        .referenced_models()
                        .into_iter()
                        .map(|member| self.member_capabilities(member).supports_image),
                );
                (supports_image, Some(false))
            }
            FusionMode::TimeRotation => {
                let supports_image = aggregate_all_member_options(
                    member_caps.iter().map(|caps| caps.supports_image),
                );
                let supports_web_search = aggregate_all_member_options(
                    member_caps.iter().map(|caps| caps.supports_web_search),
                );
                (supports_image, supports_web_search)
            }
        };
        RouteCapabilities {
            context_window,
            max_output_tokens,
            supports_image,
            supports_thinking,
            supports_web_search,
        }
    }

    fn failover_route_capabilities(&self, route: &FailoverRoute) -> RouteCapabilities {
        let source_caps = self.member_capabilities(&route.source);
        let all_caps = std::iter::once(source_caps)
            .chain(
                route
                    .fallbacks
                    .iter()
                    .map(|reference| self.member_capabilities(reference)),
            )
            .collect::<Vec<_>>();
        RouteCapabilities {
            context_window: min_positive(all_caps.iter().filter_map(|caps| caps.context_window)),
            max_output_tokens: min_positive(
                all_caps.iter().filter_map(|caps| caps.max_output_tokens),
            ),
            supports_image: source_caps.supports_image,
            supports_thinking: source_caps.supports_thinking.or(Some(true)),
            supports_web_search: source_caps.supports_web_search,
        }
    }

    fn member_capabilities(&self, reference: &str) -> RouteCapabilities {
        if let Some(official_model) = reference.strip_prefix(OFFICIAL_MODEL_PREFIX) {
            let default_provider = self.default_openai_provider();
            let cached = default_provider.and_then(|provider| {
                provider
                    .cached_models
                    .iter()
                    .find(|model| model.id.eq_ignore_ascii_case(official_model))
            });
            let override_window = default_provider
                .and_then(|provider| {
                    provider
                        .model_context_overrides
                        .iter()
                        .find(|(id, _)| id.eq_ignore_ascii_case(official_model))
                        .map(|(_, window)| *window)
                })
                .filter(|window| *window > 0);
            return RouteCapabilities {
                context_window: override_window.or_else(|| {
                    cached
                        .and_then(|model| model.context_window)
                        .filter(|window| *window > 0)
                }),
                max_output_tokens: cached
                    .and_then(|model| model.max_output_tokens)
                    .filter(|tokens| *tokens > 0),
                supports_image: cached.and_then(|model| model.supports_image),
                supports_thinking: cached.and_then(|model| model.supports_thinking),
                supports_web_search: cached.and_then(|model| model.supports_web_search),
            };
        }
        let unflattened = crate::provider::unflatten_model_id(reference);
        let lookup = unflattened.as_deref().unwrap_or(reference);
        let found = self
            .providers
            .iter()
            .filter(|provider| provider.enabled)
            .chain(self.providers.iter().filter(|provider| !provider.enabled))
            .find_map(|provider| {
                provider
                    .cached_models
                    .iter()
                    .find(|model| {
                        crate::provider::catalog_model_slug(&model.id, &provider.id) == lookup
                    })
                    .map(|model| (provider, model))
            });
        let Some((provider, model)) = found else {
            return RouteCapabilities::default();
        };
        let context_window = provider
            .model_context_overrides
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(&model.id))
            .map(|(_, window)| *window)
            .filter(|window| *window > 0)
            .or_else(|| model.context_window.filter(|window| *window > 0));
        RouteCapabilities {
            context_window,
            max_output_tokens: model.max_output_tokens.filter(|tokens| *tokens > 0),
            supports_image: model.supports_image,
            supports_thinking: model.supports_thinking,
            supports_web_search: model.supports_web_search,
        }
    }

    pub fn official_image_generation_url(&self) -> anyhow::Result<String> {
        self.official_codex_url("images/generations")
    }

    pub fn official_image_edit_url(&self) -> anyhow::Result<String> {
        self.official_codex_url("images/edits")
    }

    fn official_codex_url(&self, path: &str) -> anyhow::Result<String> {
        let base = self
            .official_responses_url
            .strip_suffix("/responses")
            .ok_or_else(|| {
                anyhow!(
                    "official responses URL must end with /responses: {}",
                    self.official_responses_url
                )
            })?;
        Ok(format!("{base}/{path}"))
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct RouteCapabilities {
    context_window: Option<u64>,
    max_output_tokens: Option<u64>,
    supports_image: Option<bool>,
    supports_thinking: Option<bool>,
    supports_web_search: Option<bool>,
}

fn fusion_primary_members(profile: &FusionProfile) -> Vec<String> {
    let mut members = Vec::new();
    let mut push_unique = |model: &str| {
        if !model.trim().is_empty() && !members.iter().any(|existing| existing == model) {
            members.push(model.to_owned());
        }
    };
    push_unique(&profile.final_model);
    match profile.mode {
        FusionMode::Orchestration => {
            push_unique(profile.fallback_fast_model());
        }
        FusionMode::TimeRotation => {
            for slot in &profile.time_routes {
                push_unique(&slot.model);
            }
        }
    }
    members
}

fn min_positive(values: impl Iterator<Item = u64>) -> Option<u64> {
    values.filter(|value| *value > 0).min()
}

pub(crate) fn aggregate_all_member_options(
    values: impl IntoIterator<Item = Option<bool>>,
) -> Option<bool> {
    let mut saw_any = false;
    let mut saw_none = false;
    for value in values {
        saw_any = true;
        match value {
            Some(false) => return Some(false),
            Some(true) => {}
            None => saw_none = true,
        }
    }
    (saw_any && !saw_none).then_some(true)
}

pub(crate) fn aggregate_any_member_options(
    values: impl IntoIterator<Item = Option<bool>>,
) -> Option<bool> {
    let mut saw_any = false;
    let mut saw_none = false;
    for value in values {
        saw_any = true;
        match value {
            Some(true) => return Some(true),
            Some(false) => {}
            None => saw_none = true,
        }
    }
    (saw_any && !saw_none).then_some(false)
}

fn route_model(
    id: String,
    description: String,
    caps: RouteCapabilities,
) -> crate::provider::ProviderModel {
    crate::provider::ProviderModel {
        display_name: Some(id.clone()),
        id,
        description: Some(description),
        context_window: caps.context_window,
        max_output_tokens: caps.max_output_tokens,
        protocol: Some(crate::provider::ProviderProtocol::OpenAiResponses),
        supports_image: caps.supports_image,
        supports_thinking: caps.supports_thinking,
        supports_web_search: caps.supports_web_search,
        ..Default::default()
    }
}

fn migrate_legacy_fusion_critic_tool_limits(profiles: &mut [FusionProfile]) {
    for profile in profiles {
        if profile.critic_tools.max_rounds == 4 && profile.critic_tools.max_calls_per_model == 8 {
            profile.critic_tools.max_rounds = 16;
            profile.critic_tools.max_calls_per_model = 64;
        }
    }
}

fn default_codex_auth_path() -> PathBuf {
    crate::platform::oauth::codex_auth_path()
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct EchSettings {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

impl StoredGatewayConfig {
    pub(crate) fn ech_settings(&self, provider_id: Option<&str>) -> EchSettings {
        provider_id
            .and_then(|id| self.provider_ech.get(id))
            .cloned()
            .unwrap_or_else(|| EchSettings {
                enabled: self.official_ech_proxy,
                fallback_reason: self.official_ech_fallback_reason.clone(),
            })
    }

    pub(crate) fn set_ech_settings(&mut self, provider_id: Option<&str>, settings: EchSettings) {
        if let Some(id) = provider_id {
            self.provider_ech.insert(id.to_owned(), settings);
        } else {
            self.official_ech_proxy = settings.enabled;
            self.official_ech_fallback_reason = settings.fallback_reason;
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StoredGatewayConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_ech_fallback_reason: Option<String>,
    #[serde(default)]
    pub official_ech_proxy: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_ech: BTreeMap<String, EchSettings>,
    pub config_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway_bind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gateway_api_keys: Vec<crate::gateway_access::GatewayApiKey>,
    #[serde(default = "cors::default_cors_origins")]
    pub cors_allowed_origins: Vec<String>,
    #[serde(default, skip_serializing_if = "gateway_client_keys_are_empty")]
    pub gateway_client_keys: crate::gateway_access::GatewayClientKeys,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_selected_models: Option<Vec<String>>,
    #[serde(default)]
    pub official_model_order: crate::provider::ModelOrder,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub official_model_contexts: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fusion_profiles: Vec<FusionProfile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failover_routes: Vec<FailoverRoute>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_routes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_order: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_market_url: Option<String>,
    #[serde(default, skip_serializing_if = "ContextSettings::is_default")]
    pub context: ContextSettings,
    /// Which instance holds the legacy default ChatGPT account, and whether
    /// the user removed it.
    ///
    /// Only the instance ID and the removal tombstone live here; the account
    /// ID stays on the instance binding so each fact has one owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_openai_account: Option<DefaultOpenAiAccount>,
    pub providers: Vec<ProviderDefinition>,
}

impl StoredGatewayConfig {
    pub(crate) fn apply_model_order(&mut self) {
        for provider in &mut self.providers {
            provider.apply_model_order();
        }
        if let Some(models) = &mut self.official_selected_models {
            self.official_model_order.apply(models);
        }
    }
}

impl Default for StoredGatewayConfig {
    fn default() -> Self {
        Self {
            config_version: CONFIG_VERSION,
            gateway_bind: None,
            gateway_api_key: None,
            gateway_api_keys: Vec::new(),
            cors_allowed_origins: cors::default_cors_origins(),
            gateway_client_keys: crate::gateway_access::GatewayClientKeys::default(),
            compaction_secret: None,
            official_ech_fallback_reason: None,
            official_ech_proxy: false,
            provider_ech: BTreeMap::new(),
            official_selected_models: None,
            official_model_order: Default::default(),
            official_model_contexts: BTreeMap::new(),
            fusion_profiles: Vec::new(),
            failover_routes: Vec::new(),
            disabled_routes: Vec::new(),
            route_order: Vec::new(),
            plugin_market_url: None,
            context: ContextSettings::default(),
            default_openai_account: None,
            providers: Vec::new(),
        }
    }
}

/// Stored configuration used when the first explicit write creates the file.
///
/// A missing configuration still has to honour a local Codex login: the legacy
/// default account is projected here so the first commit persists it once,
/// instead of re-deriving it from whichever login exists later.
pub(crate) fn initial_stored_config() -> anyhow::Result<StoredGatewayConfig> {
    initial_stored_config_at(&stored_config_path())
}

/// Configuration every read-only consumer shares, including a missing file.
///
/// Control-plane callers must use this instead of projecting a login
/// themselves, so `providers list`, status output and startup probes all see
/// the same instance. Reading never writes: the projection is persisted by the
/// first explicit commit.
pub fn effective_stored_config() -> anyhow::Result<StoredGatewayConfig> {
    // Read paths must not create `{file}.lock`; writers replace the file
    // atomically, so a lock-free read still sees a complete configuration.
    match load_stored_config_read_only()? {
        Some(config) => Ok(config),
        None => initial_stored_config(),
    }
}

pub fn effective_stored_config_at(path: &Path) -> anyhow::Result<StoredGatewayConfig> {
    match storage::load_stored_config_from_path_unlocked(path)? {
        Some(config) => Ok(config),
        None => initial_stored_config_at(path),
    }
}

/// First-write configuration for an explicit configuration path.
///
/// Callers that operate on another path (tests, alternate state directories)
/// must project from that location, never from the process-global one.
pub(crate) fn initial_stored_config_at(path: &Path) -> anyhow::Result<StoredGatewayConfig> {
    let mut config = StoredGatewayConfig::default();
    let _ = apply_default_account_projection(&mut config, path)?;
    Ok(config)
}

/// Reconcile the passive Codex primary ChatGPT account into the stored
/// providers, in memory only.
///
/// Read paths call this so `providers list`, status output and the gateway all
/// observe the same active Codex primary account without writing disk on reads.
pub(crate) fn apply_default_account_projection(
    stored: &mut StoredGatewayConfig,
    config_path: &Path,
) -> anyhow::Result<bool> {
    // Only the configuration in use may consult the Codex CLI login in HOME;
    // an arbitrary configuration file is inspected next to itself.
    let include_external_codex = config_path == stored_config_path();
    crate::provider::reconcile_default_openai_account(
        &mut stored.providers,
        &mut stored.default_openai_account,
        stored.official_selected_models.clone(),
        &stored.official_model_order,
        &stored.official_model_contexts,
        config_path,
        include_external_codex,
    )
}

fn gateway_client_keys_are_empty(keys: &crate::gateway_access::GatewayClientKeys) -> bool {
    keys.codex.is_none()
        && keys.claude.is_none()
        && keys.claude_desktop.is_none()
        && keys.dsh.is_none()
        && keys.opencode.is_none()
        && keys.pi.is_none()
        && keys.frameworks.values().all(Option::is_none)
}

/// Reject a configuration that is not already at the current version.
///
/// This guards values entering the writer and the runtime view, not files on
/// disk: `migration::parse_stored_config` accepts older readable versions and
/// normalizes them to `CONFIG_VERSION` in memory, so anything still carrying an
/// older number here was built in-process at the wrong version rather than read
/// from an older file.
pub fn ensure_config_version(version: u32) -> anyhow::Result<()> {
    if version != CONFIG_VERSION {
        anyhow::bail!(
            "cannot use configuration version {version} at version {CONFIG_VERSION}; reload the configuration so it upgrades"
        );
    }
    Ok(())
}
