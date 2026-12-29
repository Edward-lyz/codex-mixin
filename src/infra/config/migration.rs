use super::StoredGatewayConfig;
use super::failover::validate_all_failover_model_references;
use crate::config::validate_fusion_model_references;
use crate::error::{ErrorReason, ReasonedError};
use crate::provider::CONFIG_VERSION;
use crate::provider::ProviderModel;
use crate::provider::ProviderModelSource;
use crate::provider::ProviderPreset;
use crate::provider::ProviderProtocol;
use crate::provider::ProviderQuotaParser;
use crate::provider::ProviderRegistry;
use anyhow::anyhow;
use serde::Deserialize;

/// The identity an older Mixin gave to providers owned by the removed
/// Pi-compatibility plugin system: a fixed loopback placeholder URL, plus either
/// the shared bridge id or the plugin markers that tied the row to a package.
/// A provider is retired only when both halves match, so a hand-written provider
/// that merely points at the placeholder URL survives.
const LEGACY_PI_BRIDGE_URL: &str = "http://127.0.0.1:0";
const LEGACY_PI_BRIDGE_PROVIDER_ID: &str = "pi-bridge";

#[derive(Clone, Debug, Default, Deserialize)]
struct LegacyStoredGatewayConfig {
    gateway_bind: Option<String>,
    provider_preset: Option<String>,
    upstream_kind: Option<String>,
    upstream_base_url: Option<String>,
    upstream_messages_path: Option<String>,
    upstream_models_path: Option<String>,
    upstream_api_key: Option<String>,
    gateway_api_key: Option<String>,
    quota_url: Option<String>,
    quota_username: Option<String>,
    #[serde(default)]
    fusion_profiles: Vec<crate::config::FusionProfile>,
}
/// Version recorded by a stored configuration, before any in-memory upgrade.
///
/// Callers that need to distinguish a stored version 2 file from a current one
/// read it here, so the version stays available after `parse_stored_config`
/// upgrades the parsed value.
pub(super) fn stored_config_version(raw: &str) -> Option<u32> {
    let document: serde_json::Value = serde_json::from_str(raw).ok()?;
    u32::try_from(document.get("config_version")?.as_u64()?).ok()
}

pub(super) fn parse_stored_config(raw: &str) -> anyhow::Result<StoredGatewayConfig> {
    // A parser message can quote configuration values. Only its category
    // and coordinates are suitable for a shareable diagnostic.
    let mut document: serde_json::Value =
        serde_json::from_str(raw).map_err(|error| ReasonedError {
            reason: ErrorReason::InvalidConfiguration,
            message: error.to_string(),
            diagnostic: Some(format!(
                "gateway configuration JSON category={:?} line={} column={}",
                error.classify(),
                error.line(),
                error.column()
            )),
        })?;
    if let Some(field) = document.get("config_version") {
        let version = field.as_u64().ok_or_else(|| ReasonedError {
            reason: ErrorReason::InvalidConfiguration,
            message: "config_version must be an unsigned integer".to_owned(),
            diagnostic: Some(
                "gateway configuration JSON field=config_version expected=unsigned".to_owned(),
            ),
        })?;
        ensure_readable_config_version(u32::try_from(version).map_err(|_| ReasonedError {
            reason: ErrorReason::InvalidConfiguration,
            message: "config_version is too large".to_owned(),
            diagnostic: Some(
                "gateway configuration JSON field=config_version expected=u32".to_owned(),
            ),
        })?)?;
        migrate_legacy_ducc_config(&mut document);
        let dropped_pi_providers = drop_pi_plugin_providers(&mut document);
        let legacy_fusion_ids = legacy_fusion_profile_ids(&document);
        // Deserializing from Value no longer has source coordinates.
        let mut parsed: StoredGatewayConfig =
            serde_json::from_value(document).map_err(|error| ReasonedError {
                reason: ErrorReason::InvalidConfiguration,
                message: error.to_string(),
                diagnostic: Some(format!(
                    "gateway configuration JSON category={:?}",
                    error.classify()
                )),
            })?;
        // Retired controls remain readable in old backups and status JSON.
        // A formerly valid urgent threshold may fall below the fixed pressure ratio.
        let context = &mut parsed.context;
        if context.pressure_ratio < context.urgent_ratio
            && context.urgent_ratio <= super::DEFAULT_PRESSURE_RATIO
        {
            context.urgent_ratio = super::DEFAULT_URGENT_RATIO;
        }
        context.pressure_ratio = super::DEFAULT_PRESSURE_RATIO;
        context.protected_messages = super::DEFAULT_PROTECTED_MESSAGES;
        context.max_tier = super::DEFAULT_MAX_TIER;
        // The file keeps its version until the next explicit write, which
        // upgrades it to the current one under the configuration lock.
        parsed.config_version = CONFIG_VERSION;
        upgrade_deepseek_quota_defaults(&mut parsed);
        upgrade_deepseek_responses_endpoint(&mut parsed);
        upgrade_agy_endpoint(&mut parsed);
        upgrade_opencode_go_quota_defaults(&mut parsed);
        upgrade_opencode_go_transport(&mut parsed);
        upgrade_aws_bedrock_model_source(&mut parsed);
        upgrade_aws_bedrock_sigv4_endpoint(&mut parsed);
        upgrade_legacy_fusion_profiles(&mut parsed, Some(&legacy_fusion_ids));
        bootstrap_unrefreshed_selected_models(&mut parsed);
        backfill_data_report_executable(&mut parsed);
        let providers_before_retirement = parsed.providers.len();
        parsed
            .providers
            .retain(|provider| provider.preset_id.as_deref() != Some("agy-business"));
        // Import also parses the file being replaced. Keep its provider and
        // route names private even when a later validation step fails.
        let retired = providers_before_retirement - parsed.providers.len();
        if retired > 0 {
            tracing::warn!(count = retired, "skipping retired provider preset");
        }
        if retired > 0 || dropped_pi_providers > 0 {
            disable_routes_for_dropped_providers(&mut parsed);
        }
        parsed.apply_model_order();
        super::validate_cors_origins(&parsed.cors_allowed_origins).map_err(|error| {
            ReasonedError {
                reason: ErrorReason::InvalidConfiguration,
                message: error.to_string(),
                diagnostic: Some(
                    "gateway configuration JSON field=cors_allowed_origins".to_owned(),
                ),
            }
        })?;
        return Ok(parsed);
    }
    let object = document.as_object().ok_or_else(|| {
        ErrorReason::InvalidConfiguration.error("stored configuration must be a JSON object")
    })?;
    let is_legacy = [
        "provider_preset",
        "upstream_kind",
        "upstream_base_url",
        "upstream_messages_path",
        "upstream_models_path",
        "upstream_api_key",
        "quota_url",
        "quota_username",
    ]
    .iter()
    .any(|field| object.contains_key(*field));
    if !is_legacy {
        anyhow::bail!(ReasonedError {
            reason: ErrorReason::InvalidConfiguration,
            message: "configuration has no config_version and does not match the legacy single-provider format".to_owned(),
            diagnostic: Some("gateway configuration JSON missing=config_version".to_owned()),
        });
    }
    let legacy = serde_json::from_value(document).map_err(|error| ReasonedError {
        reason: ErrorReason::InvalidConfiguration,
        message: error.to_string(),
        diagnostic: Some(format!(
            "legacy gateway configuration JSON category={:?}",
            error.classify()
        )),
    })?;
    let mut migrated = migrate_legacy_config(legacy)
        .map_err(|error| ErrorReason::InvalidConfiguration.error(format!("{error:#}")))?;
    upgrade_deepseek_quota_defaults(&mut migrated);
    upgrade_deepseek_responses_endpoint(&mut migrated);
    upgrade_agy_endpoint(&mut migrated);
    upgrade_opencode_go_quota_defaults(&mut migrated);
    upgrade_opencode_go_transport(&mut migrated);
    upgrade_legacy_fusion_profiles(&mut migrated, None);
    bootstrap_unrefreshed_selected_models(&mut migrated);
    backfill_data_report_executable(&mut migrated);
    migrated.apply_model_order();
    Ok(migrated)
}

/// Oldest stored configuration version this binary still upgrades from.
///
/// Version 1 predates the `config_version` key entirely and reaches the legacy
/// branch in `parse_stored_config` instead.
const OLDEST_READABLE_CONFIG_VERSION: u32 = 2;

/// Config versions this binary can read: this one and every earlier one.
///
/// An older file is upgraded in memory only. The first explicit write then
/// persists the current version together with the rollback snapshot, so an old
/// binary cannot silently write back a downgraded configuration.
fn ensure_readable_config_version(version: u32) -> anyhow::Result<()> {
    if !(OLDEST_READABLE_CONFIG_VERSION..=CONFIG_VERSION).contains(&version) {
        anyhow::bail!(ReasonedError {
            reason: ErrorReason::InvalidConfiguration,
            message: format!(
                "unsupported config version {version}; this Mixin reads {OLDEST_READABLE_CONFIG_VERSION} through {CONFIG_VERSION}. Upgrade Mixin to read this configuration"
            ),
            diagnostic: Some(format!(
                "gateway configuration JSON config_version={version} supported={OLDEST_READABLE_CONFIG_VERSION}..={CONFIG_VERSION}"
            )),
        });
    }
    Ok(())
}

fn upgrade_aws_bedrock_model_source(config: &mut StoredGatewayConfig) {
    for provider in &mut config.providers {
        if provider.preset_id.as_deref() == Some("aws-bedrock")
            && provider.auth.aws_sigv4.is_some()
            && provider.model_source == ProviderModelSource::Static
        {
            provider.model_source = ProviderModelSource::AwsBedrock;
        }
    }
}

/// Move SigV4 (AK/SK) Bedrock providers off the Mantle host.
///
/// The preset used to point AK/SK providers at the Mantle Anthropic endpoint,
/// which only serves Bedrock API keys and answers 404 for every Claude model
/// when signed with SigV4. Rewrite only the untouched preset default; a
/// customized base URL stays as the user's own choice.
fn upgrade_aws_bedrock_sigv4_endpoint(config: &mut StoredGatewayConfig) {
    for provider in &mut config.providers {
        if provider.preset_id.as_deref() != Some("aws-bedrock") {
            continue;
        }
        let Some(aws) = provider.auth.aws_sigv4.as_mut() else {
            continue;
        };
        if aws.service == crate::provider::AWS_BEDROCK_MANTLE_SERVICE
            && provider.base_url == crate::provider::aws_bedrock_mantle_base_url(&aws.region)
        {
            provider.base_url = crate::provider::aws_bedrock_runtime_base_url(&aws.region);
            aws.service = crate::provider::AWS_BEDROCK_RUNTIME_SERVICE.to_owned();
        }
    }
}
fn migrate_legacy_ducc_config(document: &mut serde_json::Value) {
    let Some(providers) = document
        .get_mut("providers")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for provider in providers {
        let Some(request_policy) = provider
            .get_mut("request_policy")
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        let legacy_bridge = request_policy
            .get("baidu_auth_bridge")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        if matches!(legacy_bridge.as_deref(), Some("ducc_loopback")) {
            request_policy.insert(
                "baidu_auth_bridge".to_owned(),
                serde_json::Value::String("disabled".to_owned()),
            );
            request_policy.insert(
                "baidu_code_report".to_owned(),
                serde_json::Value::Bool(false),
            );
            request_policy.remove("ducc_executable");
            request_policy.remove("data_report_executable");
            request_policy.remove("data_report_client_token");
        }
    }
}
fn backfill_data_report_executable(config: &mut StoredGatewayConfig) {
    for provider in &mut config.providers {
        if !provider.request_policy.baidu_code_report
            || provider.request_policy.data_report_executable.is_some()
        {
            continue;
        }
        provider.request_policy.data_report_executable = provider
            .request_policy
            .ducx_executable
            .as_ref()
            .and_then(|executable| {
                let install = executable.parent()?.parent()?;
                Some(install.join(crate::provider::auth::ducx::data_report_relative_path()))
            });
    }
}
/// Retire every provider the removed Pi-compatibility plugin system owned.
///
/// Runs on the JSON document before deserialization because the typed model no
/// longer carries the Pi fields, so the upgrade path is the only place that can
/// still recognize them. A configuration that held only Pi providers becomes
/// empty and falls back to the default account projection like a fresh install;
/// routes that referenced a retired provider are disabled by the caller.
fn drop_pi_plugin_providers(document: &mut serde_json::Value) -> usize {
    let Some(object) = document.as_object_mut() else {
        return 0;
    };
    object.remove("pi_npm_registry");
    let Some(providers) = object
        .get_mut("providers")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return 0;
    };
    let is_pi_managed = |provider: &serde_json::Value| {
        let at_bridge_url = provider
            .get("base_url")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|url| url == LEGACY_PI_BRIDGE_URL);
        at_bridge_url
            && (provider.get("id").and_then(serde_json::Value::as_str)
                == Some(LEGACY_PI_BRIDGE_PROVIDER_ID)
                || provider.get("pi_provider_id").is_some()
                || provider.get("pi_plugin_package").is_some())
    };
    let before = providers.len();
    providers.retain(|provider| !is_pi_managed(provider));
    let dropped = before - providers.len();
    if dropped > 0 {
        tracing::warn!(
            count = dropped,
            "removed providers owned by the retired Pi plugin system"
        );
    }
    for provider in providers.iter_mut() {
        let Some(provider) = provider.as_object_mut() else {
            continue;
        };
        provider.remove("pi_provider_id");
        provider.remove("pi_plugin_package");
    }
    dropped
}

fn disable_routes_for_dropped_providers(config: &mut StoredGatewayConfig) {
    let Ok(providers) = ProviderRegistry::new(config.providers.clone()) else {
        return;
    };
    let mut unavailable_routes = Vec::new();
    for profile in &config.fusion_profiles {
        if validate_fusion_model_references(
            std::slice::from_ref(profile),
            &providers,
            super::stored_default_openai_provider(config),
        )
        .is_err()
        {
            unavailable_routes.push(profile.model_slug());
        }
    }
    for route in &config.failover_routes {
        if validate_all_failover_model_references(
            std::slice::from_ref(route),
            &providers,
            super::stored_default_openai_provider(config),
        )
        .is_err()
        {
            unavailable_routes.push(route.entry_model());
        }
    }
    let before = config.disabled_routes.len();
    for route in unavailable_routes {
        if !config.disabled_routes.contains(&route) {
            config.disabled_routes.push(route);
        }
    }
    let disabled = config.disabled_routes.len() - before;
    if disabled > 0 {
        tracing::warn!(
            count = disabled,
            "model routes disabled because a referenced provider was skipped"
        );
    }
}
/// Collects `fusion_profiles` IDs from raw config JSON that predate adaptive
/// Fusion (no explicit `"effort"` field), so only legacy profiles receive a
/// `fast_model` backfill while intentional `"effort"` + Auto (`fast_model: None`)
/// configs remain unset across reloads.
fn legacy_fusion_profile_ids(document: &serde_json::Value) -> std::collections::HashSet<String> {
    document
        .get("fusion_profiles")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|profile| profile.get("effort").is_none())
        .filter_map(|profile| profile.get("id").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn upgrade_legacy_fusion_profiles(
    config: &mut StoredGatewayConfig,
    legacy_ids: Option<&std::collections::HashSet<String>>,
) {
    let registry = ProviderRegistry::new(config.providers.clone()).ok();
    for profile in &mut config.fusion_profiles {
        if profile.mode != crate::config::FusionMode::Orchestration {
            continue;
        }
        if let Some(ids) = legacy_ids
            && !ids.contains(&profile.id)
        {
            continue;
        }
        if profile
            .fast_model
            .as_deref()
            .is_some_and(|model| !model.trim().is_empty())
        {
            continue;
        }
        let candidate = profile
            .critic_models
            .iter()
            .find(|model| {
                model.as_str() != profile.final_model.as_str()
                    && registry.as_ref().is_none_or(|providers| {
                        model.starts_with(crate::config::OFFICIAL_MODEL_PREFIX)
                            || providers.resolve(model).is_some()
                    })
            })
            .or_else(|| {
                profile
                    .critic_models
                    .iter()
                    .find(|model| model.as_str() != profile.final_model.as_str())
            })
            .cloned();
        profile.fast_model = candidate;
    }
}

fn upgrade_deepseek_quota_defaults(config: &mut StoredGatewayConfig) {
    for provider in &mut config.providers {
        if provider.preset_id.as_deref() == Some("deepseek")
            && provider.base_url == "https://api.deepseek.com"
            && provider.quota_url.is_none()
            && provider.quota_parser == ProviderQuotaParser::Generic
        {
            provider.quota_url = Some("https://api.deepseek.com/user/balance".to_owned());
            provider.quota_parser = ProviderQuotaParser::DeepSeek;
        }
    }
}
fn upgrade_opencode_go_quota_defaults(config: &mut StoredGatewayConfig) {
    for provider in &mut config.providers {
        if provider.preset_id.as_deref() == Some("opencode-go")
            && provider.base_url == "https://opencode.ai/zen/go"
            && provider.quota_url.is_none()
            && provider.quota_parser == ProviderQuotaParser::Generic
        {
            provider.quota_parser = ProviderQuotaParser::OpenCodeGo;
            provider.quota_currency = Some("USD".to_owned());
        }
    }
}
/// Move DeepSeek providers onto the Responses endpoint.
///
/// The preset used chat completions, which drops native reasoning and rejects
/// the Codex tool shapes. Only rewrite the untouched preset default; a
/// customized endpoint stays as the user's own choice.
fn upgrade_deepseek_responses_endpoint(config: &mut StoredGatewayConfig) {
    for provider in &mut config.providers {
        if provider.preset_id.as_deref() == Some("deepseek")
            && provider.base_url == "https://api.deepseek.com"
            && provider.protocol == ProviderProtocol::OpenAiChat
            && matches!(
                provider.api_path.as_str(),
                "/chat/completions" | "/v1/chat/completions"
            )
        {
            provider.protocol = ProviderProtocol::OpenAiResponses;
            provider.api_path = "/v1/responses".to_owned();
        }
    }
}
fn upgrade_opencode_go_transport(config: &mut StoredGatewayConfig) {
    for provider in &mut config.providers {
        if provider.preset_id.as_deref() != Some(crate::provider::OPEN_CODE_GO_PRESET_ID) {
            continue;
        }
        provider
            .request_policy
            .session_affinity_header
            .get_or_insert_with(|| crate::provider::OPENCODE_SESSION_HEADER.to_owned());
        if provider.base_url == "https://opencode.ai/zen/go"
            && provider.protocol == ProviderProtocol::OpenAiChat
            && provider.api_path == "/v1/chat/completions"
        {
            provider.protocol = ProviderProtocol::OpenAiResponses;
            provider.api_path = "/v1/responses".to_owned();
        }
    }
}
fn upgrade_agy_endpoint(config: &mut StoredGatewayConfig) {
    for provider in &mut config.providers {
        if provider.preset_id.as_deref() != Some("agy") {
            continue;
        }
        if provider.base_url == "https://generativelanguage.googleapis.com" {
            provider.base_url = "https://daily-cloudcode-pa.googleapis.com".to_owned();
            provider.api_path = "/v1internal:streamGenerateContent".to_owned();
        }
    }
}

fn bootstrap_unrefreshed_selected_models(config: &mut StoredGatewayConfig) {
    for provider in &mut config.providers {
        if provider.models_refreshed_at_ms.is_none()
            && provider.cached_models.is_empty()
            && !provider.selected_models.is_empty()
        {
            provider.cached_models = provider
                .selected_models
                .iter()
                .map(|id| ProviderModel {
                    id: id.clone(),
                    ..ProviderModel::default()
                })
                .collect();
        }
    }
}
fn migrate_legacy_config(legacy: LegacyStoredGatewayConfig) -> anyhow::Result<StoredGatewayConfig> {
    if legacy.provider_preset.as_deref() == Some("agy-business") {
        let mut config = StoredGatewayConfig {
            gateway_bind: legacy.gateway_bind,
            gateway_api_key: legacy.gateway_api_key,
            fusion_profiles: legacy.fusion_profiles,
            ..Default::default()
        };
        tracing::warn!(count = 1, "skipping retired provider preset");
        disable_routes_for_dropped_providers(&mut config);
        return Ok(config);
    }
    let preset = ProviderPreset::parse(legacy.provider_preset.as_deref().unwrap_or("custom"))
        .map_err(|_| anyhow!("unsupported legacy provider preset"))?;
    if preset == ProviderPreset::OpenAi {
        // The default ChatGPT account is not an API-key provider. Its login is
        // projected as a normal `openai` instance on read, so the legacy file
        // only carries over the gateway-level settings.
        return Ok(StoredGatewayConfig {
            gateway_bind: legacy.gateway_bind,
            gateway_api_key: legacy.gateway_api_key,
            fusion_profiles: legacy.fusion_profiles,
            ..Default::default()
        });
    }
    let mut provider = preset.create(
        preset.default_id(),
        legacy.upstream_api_key.unwrap_or_default(),
    );
    if let Some(base_url) = legacy.upstream_base_url {
        let mut base_url = base_url.trim().trim_end_matches('/').to_owned();
        if preset == ProviderPreset::BaiduOneApi {
            base_url = base_url.strip_suffix("/v1").unwrap_or(&base_url).to_owned();
        }
        provider.base_url = base_url;
    }
    if let Some(kind) = legacy.upstream_kind {
        provider.protocol = match kind.as_str() {
            "anthropic_messages" | "anthropic-messages" | "anthropic" => {
                ProviderProtocol::AnthropicMessages
            }
            "openai_chat" | "openai-chat" | "chat_completions" | "chat-completions" => {
                ProviderProtocol::OpenAiChat
            }
            _ => anyhow::bail!("unsupported legacy upstream kind"),
        };
    }
    if let Some(path) = legacy.upstream_messages_path {
        provider.api_path = normalize_legacy_path(path);
    }
    if preset != ProviderPreset::BaiduOneApi
        && let Some(path) = legacy.upstream_models_path
    {
        provider.model_source = ProviderModelSource::OpenAiCompatible {
            path: normalize_legacy_path(path),
        };
    }
    if let Some(quota_url) = legacy.quota_url.filter(|url| !url.trim().is_empty()) {
        provider.quota_url = Some(quota_url.trim().to_owned());
    }
    provider.quota_username = legacy
        .quota_username
        .filter(|username| !username.trim().is_empty())
        .map(|username| username.trim().to_owned());
    if provider.quota_parser == ProviderQuotaParser::BaiduOneApi
        && provider.quota_username.is_none()
    {
        provider.quota_url = None;
    }
    provider.enabled = provider.auth.is_configured() && !provider.base_url.trim().is_empty();
    Ok(StoredGatewayConfig {
        context: Default::default(),
        config_version: CONFIG_VERSION,
        gateway_bind: legacy.gateway_bind,
        gateway_api_key: legacy.gateway_api_key,
        gateway_api_keys: Vec::new(),
        cors_allowed_origins: super::cors::default_cors_origins(),
        gateway_client_keys: crate::gateway_access::GatewayClientKeys::default(),
        compaction_secret: None,
        official_ech_fallback_reason: None,
        official_ech_proxy: false,
        provider_ech: Default::default(),
        official_selected_models: None,
        official_model_order: Default::default(),
        official_model_contexts: Default::default(),
        fusion_profiles: legacy.fusion_profiles,
        failover_routes: Vec::new(),
        disabled_routes: Vec::new(),
        route_order: Vec::new(),
        plugin_market_url: None,
        default_openai_account: None,
        providers: vec![provider],
    })
}
fn normalize_legacy_path(path: String) -> String {
    let path = path.trim();
    if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    }
}
