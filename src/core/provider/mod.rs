pub use auth::official::{
    account_id as official_account_id, account_id_at as official_account_id_at,
    available as official_auth_available, available_at as official_auth_available_at,
    fetch_openai_account_resource, fetch_resource as fetch_official_resource,
};
pub(crate) mod agy;
pub mod auth;
pub(crate) mod claude_code;
pub(crate) mod kiro;
pub use agy::{AgyQuotaWindow, fetch_agy_quota};
pub use auth::oauth::OAUTH_LOGIN_TIMEOUT_SECONDS;
pub use claude_code::fetch_claude_code_quota;
mod default_account;
pub use default_account::{
    DefaultOpenAiAccount, LegacyDefaultAccount, allocate_default_provider_id,
    backfill_named_openai_bindings, current_external_codex_account_id, default_openai_instance,
    inspect_legacy_default_account, probe_external_codex_fingerprint,
    reconcile_default_openai_account, validate_default_openai_account,
};
pub use kiro::fetch_kiro_quota;
mod adapter;
pub mod baidu;
pub mod capabilities;
mod copilot;
mod discovery;
mod endpoint;
mod gemini_cli;
pub(crate) mod local_oauth;
mod oauth_binding;
pub use oauth_binding::{
    OAuthBindingIssue, OAuthBindingState, OAuthCredentialSource, ProviderOAuthBinding,
};
mod model_alias;
mod model_order;
mod opencode_go;
mod pricing;
pub(crate) use model_alias::{flat_model_id, unflatten_model_id};
pub use model_order::{ModelOrder, compare_model_ids};
pub use pricing::ModelPrices;
pub(crate) use pricing::{LivePrices, ModelPrice};
mod models_dev;
mod plan;
pub use plan::detect_provider_plan;
mod quota;
mod registry;
pub(crate) mod remote;
pub(crate) mod tunnel;
pub(crate) mod websocket_proxy;
pub use remote::{DirectoryModel, ModelOrigin};
mod resolver;
mod spec;
mod types;

pub(crate) use adapter::{
    ProviderAdapter, RejectionView, RetryAdvice, RetryAfterHint, RetryPolicySpec, adapter_for,
};
pub use adapter::{provider_reports_usage_telemetry, provider_uses_managed_auth_bridge};
pub use discovery::{
    AUTO_SELECT_NEW_MODEL_LIMIT, ModelDiscoveryChanges, apply_discovered_models,
    discover_provider_models, official_models_from_catalog, redact_provider_error,
};
pub use endpoint::{EndpointSpec, WirePolicy};
pub use models_dev::{MODELS_DEV_API_URL, default_metadata_cache_path, metadata_catalog_path};
pub use quota::{QuotaUsageSummary, fetch_provider_quota_usage, quota_usage, quota_usage_pointers};
pub(crate) use quota::{
    SUBSCRIPTION_RESERVE_PERCENT, SubscriptionWindow, codex_subscription_windows,
    fetch_provider_quota_usage_with_parser,
};
pub use registry::{
    ProviderRegistry, ProviderRuntime, ResolvedProviderModel, auxiliary_auto_review_slug,
    catalog_model_slug,
};
pub use resolver::{MetadataResolver, ModelMetadata};
pub use spec::{
    AWS_BEDROCK_DEFAULT_REGION, AWS_BEDROCK_MANTLE_SERVICE, AWS_BEDROCK_RUNTIME_SERVICE, AuthMode,
    CLAUDE_CODE_PRESET_ID, OPEN_CODE_GO_PRESET_ID, ProviderPreset, ProviderSpec, QuotaLogin,
    aws_bedrock_aksk_provider, aws_bedrock_mantle_base_url, aws_bedrock_runtime_base_url, spec_for,
};
pub use types::{
    AwsSigV4AuthConfig, BaiduAuthBridge, CACHE_WARMUP_DEFAULT_INTERVAL_SECONDS,
    CACHE_WARMUP_DEFAULT_MAX_DURATION_SECONDS, CACHE_WARMUP_MIN_INTERVAL_SECONDS, CONFIG_VERSION,
    CacheWarmupPolicy, MANUAL_MODEL_CONTEXT_WINDOW, MIN_MODEL_REFRESH_INTERVAL_SECONDS,
    ModelRefreshPolicy, ModelSelectionMode, PROVIDER_MODEL_REFRESH_INTERVAL, ProviderAuthConfig,
    ProviderAuthHeader, ProviderDefinition, ProviderModel, ProviderModelSource, ProviderProtocol,
    ProviderQuotaParser, ProviderReadiness, ProviderReadinessStatus, ProviderRequestPolicy,
    QuotaWarmupPolicy, is_native_plugin_provider,
};

pub(crate) use auth::aws_sigv4::sign_request as sign_aws_request;
pub(crate) use types::{AUTO_REVIEW_MODEL_ID, is_official_model_slug};

pub(crate) const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";
// Paired gateways emit the canonical spelling and accept legacy clients at ingress.
pub(crate) const SESSION_HEADER: &str = "session-id";
pub(crate) const SESSION_HEADER_ALIAS: &str = "session_id";

/// Client-facing label; routing continues to use the separate catalog slug.
pub fn provider_model_display_name(model: &ProviderModel, provider: &ProviderDefinition) -> String {
    adapter::adapter_for(provider).format_model_display_name(provider, model)
}
