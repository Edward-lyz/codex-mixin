use codex_mixin::application::error::OperationError;
use codex_mixin::error::ErrorReason;
use codex_mixin::provider::{AuthMode, ProviderPreset, ProviderProtocol, QuotaLogin};
use serde_json::{Value, json};

pub(super) const PROTOCOL_VERSION: u32 = 1;

pub(super) fn describe(json_output: bool) -> anyhow::Result<()> {
    let paths = crate::cli::commands::connect::codex::resolve_codex_install_paths(None, None)?;
    let value = json!({
        "protocol_version": PROTOCOL_VERSION,
        "plugin_platform": codex_mixin::plugin::negotiation::diagnostics(),
        "version": env!("CARGO_PKG_VERSION"),
        "default_account": default_account_view(),
        "provider_catalog": provider_catalog(),
        "local_usage_agents": codex_mixin::application::usage::local_agents(),
        "paths": {
            "state": std::path::absolute(crate::cli::runtime::state_dir())?,
            "config": std::path::absolute(codex_mixin::config::stored_config_path())?,
            "gateway_log": std::path::absolute(crate::cli::runtime::default_log_file_path())?,
            "report_log": std::path::absolute(crate::cli::runtime::default_report_hook_log_path())?,
            "codex_models_cache": std::path::absolute(paths.models_cache)?,
            "context_db": std::path::absolute(codex_mixin::context::database_path()?)?,
        },
        "proxy": proxy_view(),
        "capabilities": capabilities(),
    });
    if json_output {
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("CLI interface version: {PROTOCOL_VERSION}");
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}

fn capabilities() -> Value {
    json!({
            "config_relocation": true,
            "structured_errors": true,
            "remote_mixin": true,
            "remote_invite_options": true,
            "remote_usage": true,
            "remote_access_limits": true,
            "login_stdio": true,
            "agent_management": true,
            "native_plugins": true,
            "native_plugin_tools_stdio": true,
            "native_plugin_tools_http": true,
            "system_web_tools": true,
            "native_plugin_source_pins": true,
            "provider_oauth_login": true,
            // The default ChatGPT account is an ordinary provider instance; the
            // published `official` row projects it, and every row advertises the
            // actions it really supports.
            "default_account_projection": true,
            "provider_available_actions": true,
            "model_ordering": true,
            "agent_versions": true,
            "fusion_model_options": true,
            "model_routes": true,
            "service_lifecycle": true,
            "codex_lifecycle": true,
            "gateway_autostart": codex_mixin::platform::startup_service_supported(),
            "config_apply": true,
            "context_management": true,
            "context_compact_export": true,
            "cors_configuration": true,
            "remote_sharing": true,
            "relay_catalog_notifications": true,
            "sampled_quota_budgets": true,
            "claude_desktop_routing": true,
            "official_ech_proxy": true,
            "cache_warmup": true,
            "quota_warmup": true,
            "cli_update": crate::cli::commands::update::cli_release_target().is_ok(),
    })
}

/// The proxy policy gateway clients apply to the configured upstreams, so a
/// shell can show the route a request takes. Reported independently of any
/// certificate failure: a configured proxy is not evidence of interception,
/// and an untrusted certificate is not evidence of a proxy.
fn proxy_view() -> Value {
    let providers = codex_mixin::config::load_stored_config()
        .ok()
        .flatten()
        .map(|config| config.providers)
        .unwrap_or_default();
    let report = crate::cli::proxy_trust::report(&providers);
    json!({
        "in_effect": report.in_effect,
        "source": report.source.as_str(),
        "targets": report
            .targets
            .iter()
            .map(|target| json!({"host": target.host, "proxy": target.proxy}))
            .collect::<Vec<_>>(),
        "hint": report.in_effect.then_some(
            "a proxy is configured for these upstreams; if requests fail with certificate errors, \
             check whether it intercepts TLS. `codex-mixin doctor` separates the two facts.",
        ),
    })
}

/// Where the published `official` provider row comes from.
///
/// A configuration that cannot be read is reported as "no instance" instead of
/// failing the whole interface description, so old shells keep working.
fn default_account_view() -> Value {
    let provider = codex_mixin::application::provider::default_account_provider()
        .ok()
        .flatten();
    let binding_state = provider.as_ref().and_then(|provider| {
        provider.oauth_binding_state().map(|state| match state {
            codex_mixin::provider::OAuthBindingState::Ready { .. } => "ready",
            codex_mixin::provider::OAuthBindingState::ReauthRequired(issue) => issue.as_str(),
        })
    });
    json!({
        "alias": codex_mixin::application::provider::DEFAULT_ACCOUNT_PROVIDER_ID,
        "preset": ProviderPreset::OpenAi.as_str(),
        "instance_id": provider.as_ref().map(|provider| &provider.id),
        "enabled": provider.as_ref().map(|provider| provider.enabled),
        "model_selection": provider.as_ref().map(|provider| provider.model_selection),
        "binding_state": binding_state,
    })
}

fn provider_catalog() -> Value {
    let presets: Vec<_> = ProviderPreset::ALL
        .iter()
        .map(|preset| {
            let spec = preset.spec();
            json!({
                "id": spec.id,
                "existing_only": *preset == ProviderPreset::ChatGptApi,
                "default_id": preset.default_id(),
                "allow_multiple": true,
                "browser_oauth": preset.supports_oauth_login(),
                "display_name": spec.display_name,
                "description": spec.description,
                "icon": spec.icon,
                "protocol": spec.protocol,
                "auth_mode": spec.auth_mode,
                "api_key_required": spec.auth_mode == AuthMode::ApiKey,
                "credential_url": spec.credential_url,
                "custom_endpoint": *preset == ProviderPreset::Custom,
                "quota_username_required": spec.quota_login == QuotaLogin::Username,
                "quota_credentials_required": spec.quota_login == QuotaLogin::Credentials,
            })
        })
        .collect();
    let protocols: Vec<_> = [
        ProviderProtocol::OpenAiResponses,
        ProviderProtocol::AnthropicMessages,
        ProviderProtocol::OpenAiChat,
        ProviderProtocol::GoogleGemini,
    ]
    .into_iter()
    .map(|protocol| {
        let (name, path) = match protocol {
            ProviderProtocol::OpenAiResponses => ("Responses", "/v1/responses"),
            ProviderProtocol::AnthropicMessages => ("Messages", "/v1/messages"),
            ProviderProtocol::OpenAiChat => ("Chat Completions", "/v1/chat/completions"),
            ProviderProtocol::GoogleGemini => (
                "Google Gemini",
                "/v1beta/models/{model}:streamGenerateContent",
            ),
        };
        json!({"id": protocol, "display_name": name, "api_path": path})
    })
    .collect();
    json!({
        "default_preset": ProviderPreset::RemoteMixin.as_str(),
        "default_protocol": ProviderProtocol::OpenAiResponses,
        "default_aws_region": codex_mixin::provider::AWS_BEDROCK_DEFAULT_REGION,
        "oauth_timeout_seconds": codex_mixin::provider::OAUTH_LOGIN_TIMEOUT_SECONDS,
        "presets": presets,
        "protocols": protocols,
    })
}

pub(super) fn command_error(error: &anyhow::Error) -> Value {
    use codex_mixin::application::native_plugins::{PageError, PlanDenial};

    if let Some(page) = error.downcast_ref::<PageError>() {
        let code = match page {
            PageError::StaleRevision => "stale_revision",
            PageError::OptionsTooLarge => "options_too_large",
            PageError::CapabilityDenied(_) => "capability_denied",
        };
        return json!({"protocol_version": PROTOCOL_VERSION, "error": {
            "code": code, "reason": null, "message": page.to_string(), "committed": false,
            "stage": "page", "retryable": matches!(page, PageError::StaleRevision),
        }});
    }

    if let Some(denial) = error.downcast_ref::<PlanDenial>() {
        let (code, retryable, stage) = match denial {
            PlanDenial::Stale(_) => ("stale_plan", true, "approval"),
            PlanDenial::Permission(_) => ("permission_denied", false, "approval"),
            PlanDenial::ReadDenied(_) => ("permission_denied", false, "query"),
            PlanDenial::Unavailable => ("unavailable", true, "query"),
        };
        return json!({"protocol_version": PROTOCOL_VERSION, "error": {
            "code": code, "reason": null, "message": denial.to_string(), "committed": false,
            "stage": stage, "retryable": retryable,
        }});
    }
    if let Some(fault) = error.downcast_ref::<codex_mixin::plugin::negotiation::RpcFault>() {
        return json!({"protocol_version":PROTOCOL_VERSION,"error":{"code":fault.code,"reason":null,"message":fault.to_string(),
            "jsonrpc_code":fault.jsonrpc_code,"retryable":fault.retryable,"committed":fault.committed,"stage":fault.stage}});
    }
    let (code, committed, stage) = if error
        .downcast_ref::<crate::cli::commands::connect::codex::CodexRequiresGatewayError>()
        .is_some()
    {
        ("codex_requires_gateway", Some(false), None)
    } else {
        match error.downcast_ref::<OperationError>() {
            Some(OperationError::BeforeCommit { .. }) => ("before_commit", Some(false), None),
            Some(OperationError::AfterCommit { stage, .. }) => {
                ("after_commit", Some(true), Some(*stage))
            }
            None => ("operation_failed", None, None),
        }
    };
    let message = format!("{error:#}");
    // Unlike message (the CLI contract), this is intended for display and
    // sharing. Do not interpolate free-form context, URLs or upstream bodies.
    let reason = ErrorReason::of(error.as_ref());
    let mut diagnostic = format!("code={code}");
    if let Some(reason) = reason {
        diagnostic.push_str(&format!(" reason={reason:?}"));
    }
    if let Some(stage) = stage {
        diagnostic.push_str(&format!(" stage={stage}"));
    }
    if let Some(detail) = error.chain().find_map(|cause| {
        cause
            .downcast_ref::<codex_mixin::error::ReasonedError>()?
            .diagnostic
            .as_deref()
    }) {
        diagnostic.push_str(&format!(" {detail}"));
    } else if let Some(io) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
    {
        diagnostic.push_str(&format!(" io={:?}", io.kind()));
        if let Some(os_code) = io.raw_os_error() {
            diagnostic.push_str(&format!(" os_error={os_code}"));
        }
    }
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "error": {
            "code": code,
            // What went wrong in user terms; shells look up localized text
            // by this name. Null when the failure has no known reason.
            "reason": reason,
            "diagnostic": diagnostic,
            "message": message,
            // Present only when the failure is an untrusted upstream
            // certificate; shells render it as a remediation hint. Typed
            // only, so an HTTP error or a configuration problem whose text
            // mentions a certificate is not mistaken for a handshake failure.
            "hint": codex_mixin::error::tls_trust_failure(error.as_ref())
                .then_some(codex_mixin::error::TLS_TRUST_HINT),
            "committed": committed,
            "stage": stage,
        },
    })
}

pub(super) fn argument_error(message: &str) -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "error": {
            "code": "invalid_arguments",
            "reason": ErrorReason::InvalidArguments,
            "message": message,
            "committed": false,
            "stage": null,
        },
    })
}
