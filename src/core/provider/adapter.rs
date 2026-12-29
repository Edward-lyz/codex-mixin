use std::borrow::Cow;
use std::time::Duration;

use url::Url;

use super::endpoint::WirePolicy;
use super::types::{ProviderDefinition, ProviderModel, ProviderModelSource, ProviderProtocol};

/// Provider-specific behavior contract encapsulated behind `ProviderRuntime`.
///
/// Callers outside `provider` interact only with generic `ProviderRuntime` /
/// `EndpointSpec` / `WirePolicy` interfaces; vendor-specific rules (such as
/// Baidu OneAPI routing, display-name formatting, unsigned thinking replay,
/// or cache-metric eligibility) live exclusively inside their adapter.
pub(crate) trait ProviderAdapter: Send + Sync + std::fmt::Debug {
    fn responses_api_path(&self, _def: &ProviderDefinition) -> Option<&'static str> {
        None
    }

    fn image_generation_path(&self, def: &ProviderDefinition) -> Option<String> {
        let suffix = match def.protocol {
            ProviderProtocol::OpenAiResponses => "/responses",
            ProviderProtocol::OpenAiChat => "/chat/completions",
            _ => return None,
        };
        let prefix = def.api_path.trim_end_matches('/').strip_suffix(suffix)?;
        Some(format!("{prefix}/images/generations"))
    }

    fn models_api_path<'a>(&self, def: &'a ProviderDefinition) -> Option<&'a str> {
        match &def.model_source {
            ProviderModelSource::OpenAiCompatible { path } => Some(path.as_str()),
            ProviderModelSource::BaiduOneApi
            | ProviderModelSource::AwsBedrock
            | ProviderModelSource::Static => None,
        }
    }

    fn protocol_for_model(&self, def: &ProviderDefinition, _model: &str) -> ProviderProtocol {
        def.protocol
    }

    fn api_url_for_model<'a>(
        &self,
        _def: &ProviderDefinition,
        api_url: &'a Url,
        _openai_responses_url: Option<&'a Url>,
        model: &str,
    ) -> Cow<'a, Url> {
        substitute_model_in_url(api_url, model)
    }

    fn wire_policy_for_model(&self, def: &ProviderDefinition, model: &str) -> WirePolicy {
        base_wire_policy(def, model)
    }

    fn format_model_display_name(&self, def: &ProviderDefinition, model: &ProviderModel) -> String {
        format!("{} \u{b7} {}", model.id, def.display_name)
    }

    fn cache_metrics_available(&self, _model_id: &str) -> bool {
        true
    }

    fn uses_native_auth_headers(&self, _def: &ProviderDefinition) -> bool {
        false
    }

    /// Whether this provider needs a managed authentication bridge running.
    fn uses_managed_auth_bridge(&self, _def: &ProviderDefinition) -> bool {
        false
    }

    /// Whether this provider reports usage telemetry through managed hooks.
    fn reports_usage_telemetry(&self, _def: &ProviderDefinition) -> bool {
        false
    }

    /// Configured executable of the managed authentication bridge, if any.
    fn auth_bridge_executable<'a>(
        &self,
        _def: &'a ProviderDefinition,
    ) -> Option<&'a std::path::Path> {
        None
    }

    /// Short local recovery retry budget for proven pre-execution rejections.
    ///
    /// Default performs zero extra attempts, so providers that do not opt in
    /// run every request once through the original transport path.
    fn transient_retry_policy(&self, _def: &ProviderDefinition) -> RetryPolicySpec {
        RetryPolicySpec::default()
    }

    /// Classify a non-success HTTP rejection for short local recovery retry.
    ///
    /// `RetryAdvice::RetryAfter` may only be returned when status and body prove
    /// the downstream did not execute generation (for example a structured
    /// pre-execution rate-limit rejection). Deterministic quota/budget/context
    /// rejections and ambiguous failures must return `DoNotRetry`.
    fn classify_transient_rejection(&self, _rejection: &RejectionView<'_>) -> RetryAdvice {
        RetryAdvice::DoNotRetry
    }
}

/// Generic short-recovery budget supplied by a `ProviderAdapter`.
///
/// `max_extra_posts` caps additional real POSTs sent after the first proven
/// recoverable rejection (including auth-refresh and encoding-fallback POSTs).
/// `window` bounds when new recovery requests may be initiated; in-flight
/// requests and accepted streams are never cancelled by it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetryPolicySpec {
    pub max_extra_posts: u32,
    pub window: Duration,
}

/// Generic recovery decision returned by `ProviderAdapter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAdvice {
    DoNotRetry,
    RetryAfter(Duration),
}

/// Parsed `Retry-After` hint prepared by the generic transport layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAfterHint {
    Missing,
    Delay(Duration),
    Invalid,
}

/// Read-only view of a rejected HTTP response. The transport parses the body
/// JSON and `Retry-After` at most once so adapters only inspect structure.
pub struct RejectionView<'a> {
    pub status: axum::http::StatusCode,
    pub body_json: Option<&'a serde_json::Value>,
    pub retry_after: RetryAfterHint,
}

#[derive(Debug)]
struct DefaultProviderAdapter;

impl ProviderAdapter for DefaultProviderAdapter {}

static DEFAULT_ADAPTER: DefaultProviderAdapter = DefaultProviderAdapter;

pub(crate) fn adapter_for(def: &ProviderDefinition) -> &'static dyn ProviderAdapter {
    if def.is_remote_mixin() {
        &super::remote::ADAPTER
    } else if def.model_source == ProviderModelSource::BaiduOneApi
        || def.preset_id.as_deref() == Some("baidu-oneapi")
        || def.id == "baidu-oneapi"
    {
        &super::baidu::adapter::BAIDU_ONEAPI_ADAPTER
    } else if def.preset_id.as_deref() == Some(super::agy::PRESET_ID) {
        &super::agy::ADAPTER
    } else if def.preset_id.as_deref() == Some(super::gemini_cli::PRESET_ID) {
        &super::gemini_cli::ADAPTER
    } else if def.preset_id.as_deref() == Some(super::copilot::PRESET_ID) {
        &super::copilot::ADAPTER
    } else if def.preset_id.as_deref() == Some(super::kiro::PRESET_ID) {
        &super::kiro::ADAPTER
    } else if def.preset_id.as_deref() == Some(super::CLAUDE_CODE_PRESET_ID) {
        &super::claude_code::ADAPTER
    } else {
        &DEFAULT_ADAPTER
    }
}

/// Whether a provider definition has usage telemetry reporting enabled via its adapter.
pub fn provider_reports_usage_telemetry(def: &ProviderDefinition) -> bool {
    adapter_for(def).reports_usage_telemetry(def)
}

/// Whether a provider definition uses a managed authentication bridge via its adapter.
pub fn provider_uses_managed_auth_bridge(def: &ProviderDefinition) -> bool {
    adapter_for(def).uses_managed_auth_bridge(def)
}

pub(super) fn base_wire_policy(def: &ProviderDefinition, model: &str) -> WirePolicy {
    WirePolicy {
        session_affinity_header: def.request_policy.session_affinity_header.clone(),
        mcp_bridge_names: def.request_policy.mcp_bridge_for_fable
            && model.to_ascii_lowercase().contains("fable"),
        unsigned_thinking_replay: false,
        retry_without_opaque_history: false,
        resume_conversation: false,
        pre_serialized_body: true,
        manages_prompt_cache: false,
    }
}

pub(super) fn substitute_model_in_url<'a>(api_url: &'a Url, model: &str) -> Cow<'a, Url> {
    let raw = api_url.as_str();
    if !raw.contains("{model}") && !raw.contains("%7Bmodel%7D") {
        return Cow::Borrowed(api_url);
    }
    let replaced = raw.replace("{model}", model).replace("%7Bmodel%7D", model);
    Url::parse(&replaced)
        .map(Cow::Owned)
        .unwrap_or_else(|_| Cow::Borrowed(api_url))
}
