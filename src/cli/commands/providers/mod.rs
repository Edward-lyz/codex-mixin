use std::collections::HashSet;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use codex_mixin::config::{
    GatewayConfig, StoredGatewayConfig, effective_stored_config, load_stored_config,
};
use codex_mixin::error::ErrorReason;
use codex_mixin::provider::capabilities::ProviderCapabilities;
use codex_mixin::provider::{
    ModelOrigin, ModelSelectionMode, OAuthBindingIssue, OAuthBindingState, ProviderDefinition,
    ProviderModel, ProviderProtocol, spec_for,
};
use console::style;
use serde_json::json;

use crate::cli::commands::connect::codex::{
    codex_home_path, managed_codex_install_mode, reconcile_managed_skills,
    resolve_codex_config_path,
};
use crate::cli::commands::providers::official_models::{
    load_official_models, official_models_cache_path,
};
use codex_mixin::application::provider::required;
use codex_mixin::application::routing::route_reference_issues;
mod management;
mod models;
pub(in crate::cli) mod official_models;
pub(in crate::cli) mod setup;
pub(in crate::cli) use management::{
    add_provider, reauthorize_provider, remove_provider, reorder_providers, set_provider_enabled,
    update_provider,
};
pub(in crate::cli) use models::{
    discover_models, discover_models_with_output, probe_selected_models, select_models,
    test_provider,
};

pub(in crate::cli) async fn join_remote(
    link: &str,
    id: Option<String>,
    display_name: Option<String>,
) -> anyhow::Result<(String, usize)> {
    use codex_mixin::application::provider::{after_provider_commit_async, discovery, remote};
    use std::io::IsTerminal;
    // GUI callers confirm in their own dialog. Keep scripted JSON output clean.
    if std::io::stderr().is_terminal() && link.trim().starts_with("mixin+e2e://") {
        if rust_i18n::locale().starts_with("zh") {
            eprintln!(
                "\u{516c}\u{76ca}\u{52a0}\u{5bc6}\u{4e2d}\u{8f6c}\u{7ebf}\u{8def}\u{53ef}\u{80fd}\u{4e0d}\u{7a33}\u{5b9a}\u{ff0c}\u{6bcf}\u{65e5}\u{53ef}\u{4f20}\u{9012}\u{7684}\u{4f1a}\u{8bdd}\u{6d88}\u{606f}\u{6570}\u{91cf}\u{6709}\u{9650}\u{3002}"
            );
        } else {
            eprintln!(
                "The community encrypted relay may be unstable and has a daily message limit."
            );
        }
    }
    let id = remote::join(link, id, display_name).await?;
    let result = after_provider_commit_async(
        "remote model discovery",
        discovery::refresh_provider_models(&id),
    )
    .await?;
    models::sync_model_clients().await?;
    Ok((id, result.model_count))
}

#[derive(Debug, clap::Args)]
pub(in crate::cli) struct TestProviderOptions {
    pub(in crate::cli) id: String,
    #[arg(long)]
    pub(in crate::cli) json: bool,
    #[arg(long)]
    pub(in crate::cli) key: Option<String>,
    #[arg(long)]
    pub(in crate::cli) aws_access_key_id: Option<String>,
    #[arg(long)]
    pub(in crate::cli) aws_secret_access_key: Option<String>,
    #[arg(long)]
    pub(in crate::cli) aws_session_token: Option<String>,
    #[arg(long)]
    pub(in crate::cli) aws_region: Option<String>,
    #[arg(long)]
    pub(in crate::cli) base_url: Option<String>,
    #[arg(long, value_name = "disabled|ducx_loopback")]
    pub(in crate::cli) baidu_auth_bridge: Option<String>,
    #[arg(long, value_name = "PATH")]
    pub(in crate::cli) ducx_executable: Option<PathBuf>,
}

pub(in crate::cli) fn list_providers(json_output: bool) -> anyhow::Result<()> {
    // Listing is a read-only query, so it reads the effective configuration:
    // the default ChatGPT account instance is projected in memory, and nothing
    // is written, locked, or probed.
    let mut config = effective_stored_config()?;
    // Listing never saves anything: logins not saved yet are shown as they
    // will be served once the gateway starts.
    config.providers = codex_mixin::application::provider::runtime_providers(std::mem::take(
        &mut config.providers,
    ))?;
    // Routes still resolve against the active primary account instance, so
    // compute the warnings before its row is split off below.
    let route_issues = route_reference_issues(&config)?;
    let primary_openai_id = config
        .default_openai_account
        .as_ref()
        .and_then(codex_mixin::provider::DefaultOpenAiAccount::instance_id)
        .map(str::to_owned);
    // When the active primary account is a legacy/external Codex binding, keep
    // its published single `official` row. A named Mixin-owned `Account`
    // passively marked as the Codex primary stays in the configured list with
    // `codex_primary_account: true`.
    let official_provider = primary_openai_id.as_deref().and_then(|primary_id| {
        config
            .providers
            .iter()
            .position(|provider| provider.id == primary_id && provider.is_default_account_binding())
            .map(|index| config.providers.remove(index))
    });
    let official_available = official_provider.is_some();
    let runtime_config = (!config.providers.is_empty())
        .then(GatewayConfig::from_stored_config)
        .transpose()?;
    // Provider listing is a read-only query. A broken managed Codex config is
    // reported by doctor and must not block configured-provider inspection.
    let codex_install_mode =
        managed_codex_install_mode(&resolve_codex_config_path(None)?).unwrap_or(None);
    if let Some(runtime_config) = runtime_config {
        let capabilities = ProviderCapabilities::from_default_path(&runtime_config.providers)?;
        for provider in &mut config.providers {
            capabilities.annotate_provider(provider);
        }
    }
    if json_output {
        let prices = std::cell::OnceCell::new();
        let mut providers = config
            .providers
            .iter()
            .map(|provider| {
                let (readiness, login) = provider.readiness_with_binding();
                let auth_configured = if provider.preset_id.as_deref() == Some("openai") {
                    if let Some(state) = &login {
                        state.is_ready()
                    } else {
                        match provider.oauth_credential_path() {
                            Some(path) => codex_mixin::provider::official_auth_available_at(&path)?,
                            None => false,
                        }
                    }
                } else {
                    provider.auth.is_configured()
                };
                let available_models = provider
                    .cached_models
                    .iter()
                    .map(|model| model.id.as_str())
                    .collect::<HashSet<_>>();
                let unavailable_selected_models = provider
                    .selected_models
                    .iter()
                    .filter(|model| !available_models.contains(model.as_str()))
                    .collect::<Vec<_>>();
                let mut item = json!({
                    "id": provider.id,
                    "kind": "configured",
                    "source": if provider.discovered_credential.is_some() {
                        "auto_discovered"
                    } else {
                        "configured"
                    },
                    "icon": spec_for(provider.preset_id.as_deref()).icon,
                    "display_name": provider.display_name,
                    "enabled": provider.enabled,
                    "auxiliary_model_upstream": provider.auxiliary_model_upstream,
                    "auto_review_model": provider.auto_review_model,
                    "codex_thread_title_model": provider.codex_thread_title_model,
                    "preset_id": provider.preset_id,
                    "remote_limited": provider.is_limited_remote(),
                    "protocol": provider.protocol,
                    "base_url": provider.base_url,
                    "website_url": provider.website_url,
                    "api_path": provider.api_path,
                    "model_source": provider.model_source,
                    "api_key_configured": auth_configured,
                    "aws_sigv4_configured": provider.auth.aws_sigv4.is_some(),
                    "aws_region": provider.auth.aws_sigv4.as_ref().map(|aws| &aws.region),
                    "aws_session_token_configured": provider
                        .auth
                        .aws_sigv4
                        .as_ref()
                        .and_then(|aws| aws.session_token.as_deref())
                        .is_some_and(|token| !token.is_empty()),
                    "quota_url": provider.quota_url,
                    "quota_username": provider.quota_username,
                    "quota_workspace_id": provider.quota_workspace_id,
                    "quota_auth_cookie_configured": provider
                        .quota_auth_cookie
                        .as_deref()
                        .is_some_and(|cookie| !cookie.is_empty()),
                    "quota_currency": provider.quota_currency,
                    "quota_parser": provider.quota_parser,
                    "custom_headers_from_env": provider.request_policy.custom_headers_from_env,
                    "baidu_auth_bridge": provider.request_policy.baidu_auth_bridge,
                    "baidu_code_report": provider.request_policy.baidu_code_report,
                    "model_refresh": provider.model_refresh,
                    "selected_models": provider.effective_selected_models(),
                    "model_order": provider.model_order,
                    "new_models": provider.new_models,
                    "unavailable_selected_models": unavailable_selected_models,
                    "cached_models": provider.cached_models.iter().map(|model| {
                        let mut named = model.clone();
                        named.origin = ModelOrigin::from_provider(provider, model, &prices);
                        named.display_name = Some(codex_mixin::provider::provider_model_display_name(model, provider));
                        named
                    }).collect::<Vec<_>>(),
                    "model_context_overrides": provider.model_context_overrides,
                    "models_refreshed_at_ms": provider.models_refreshed_at_ms,
                    "last_model_refresh_error": provider.models_refresh_error,
                    "readiness": readiness.status,
                    "readiness_issues": readiness.issues,
                    "routable_model_count": readiness.routable_model_count,
                });
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("remote_relay".to_owned(), json!(provider.is_relay_mixin()));
                    obj.insert(
                        "cache_warmup".to_owned(),
                        json!(provider.cache_warmup_policy()),
                    );
                    obj.insert(
                        "quota_warmup".to_owned(),
                        json!(provider.quota_warmup_policy()),
                    );
                    obj.insert(
                        "plugin_managed".to_owned(),
                        json!(codex_mixin::provider::is_native_plugin_provider(provider)),
                    );
                    obj.insert(
                        "native_plugin_id".to_owned(),
                        json!(provider.native_plugin_id),
                    );
                    obj.insert("model_selection".to_owned(), json!(provider.model_selection));
                    let is_codex_primary =
                        primary_openai_id.as_deref() == Some(provider.id.as_str());
                    obj.insert("codex_primary_account".to_owned(), json!(is_codex_primary));
                    if let Some(binding) = provider.oauth.as_ref() {
                        obj.insert(
                            "oauth_binding_source".to_owned(),
                            json!(binding.source.as_str()),
                        );
                        let binding_state = match login {
                            Some(OAuthBindingState::Ready { .. }) => "ready",
                            Some(OAuthBindingState::ReauthRequired(issue)) => issue.as_str(),
                            None => "unavailable",
                        };
                        obj.insert("binding_state".to_owned(), json!(binding_state));
                    }
                    let mut actions = vec![
                        "test",
                        "refresh_catalog",
                        if provider.enabled { "disable" } else { "enable" },
                        "remove",
                    ];
                    if provider.oauth.is_some() {
                        actions.push("reauth");
                    }
                    obj.insert("available_actions".to_owned(), json!(actions));
                    obj.insert(
                        "plan".to_owned(),
                        json!(codex_mixin::provider::detect_provider_plan(provider)),
                    );
                }
                Ok(item)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        if let Some(official) = &official_provider {
            let mut models = load_official_models()?;
            for model in &mut models {
                model.origin = ModelOrigin::from_provider(official, model, &prices);
            }
            providers.insert(0, official_provider_view(official, models));
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "config_version": config.config_version,
                "gateway_bind": config.gateway_bind,
                "gateway_auth_configured": config.gateway_api_key.is_some() || !config.gateway_api_keys.is_empty(),
                "codex_install_mode": codex_install_mode,
                "fusion_profile": config.fusion_profiles.first(),
                "route_warnings": route_issues.iter().map(|issue| json!({
                    "model": issue.model,
                    "enabled": !config.disabled_routes.contains(&issue.model),
                    "missing_models": issue.missing_models,
                })).collect::<Vec<_>>(),
                "providers": providers,
            }))?
        );
        return Ok(());
    }
    if config.providers.is_empty() && !official_available {
        println!("no providers configured");
        return Ok(());
    }
    let mut login_hints = Vec::new();
    let mut table_rows: Vec<_> = config
        .providers
        .iter()
        .map(|provider| {
            let (readiness, login) = provider.readiness_with_binding();
            if provider.enabled
                && let Some(OAuthBindingState::ReauthRequired(issue)) = login
            {
                login_hints.push(login_recovery(provider, &issue));
            }
            let display_name = if primary_openai_id.as_deref() == Some(provider.id.as_str()) {
                format!("{} [codex]", provider.display_name)
            } else {
                provider.display_name.clone()
            };
            (
                provider.id.clone(),
                display_name,
                if provider.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                protocol_name(provider.protocol),
                format!(
                    "{}/{}",
                    readiness.selected_model_count, readiness.available_model_count
                ),
                readiness.routable_model_count.to_string(),
                readiness.status.as_str().to_owned(),
            )
        })
        .collect();
    if let Some(provider) = &official_provider {
        // The state column keeps the published "managed" wording; the status
        // column now reflects the instance instead of always reading healthy.
        let status = if !provider.enabled {
            "disabled"
        } else if let Some(OAuthBindingState::ReauthRequired(issue)) =
            provider.oauth_binding_state()
        {
            login_hints.push(login_recovery(provider, &issue));
            "degraded"
        } else {
            "healthy"
        };
        table_rows.insert(
            0,
            (
                "official".to_owned(),
                "OpenAI".to_owned(),
                "managed",
                "responses",
                "-".to_owned(),
                "-".to_owned(),
                status.to_owned(),
            ),
        );
    }
    let id_width = table_rows.iter().map(|row| row.0.len()).max().unwrap_or(2);
    let name_width = table_rows.iter().map(|row| row.1.len()).max().unwrap_or(4);
    println!(
        "  {:<id_width$}  {:<name_width$}  {:<9}  {:<10}  {:<9}  {:<8}  STATUS",
        style("ID").bold(),
        style("NAME").bold(),
        style("STATE").bold(),
        style("PROTOCOL").bold(),
        style("SELECTED").bold(),
        style("ROUTABLE").bold(),
        id_width = id_width,
        name_width = name_width,
    );
    for (id, name, state, protocol, selected, routable, status) in &table_rows {
        let state_styled = if *state == "enabled" {
            style(*state).green()
        } else {
            style(*state).dim()
        };
        let status_styled = match status.as_str() {
            "healthy" => style(status).green(),
            "degraded" => style(status).yellow(),
            _ => style(status).red(),
        };
        println!(
            "  {:<id_width$}  {:<name_width$}  {:<9}  {:<10}  {:<9}  {:<8}  {}",
            id,
            name,
            state_styled,
            protocol,
            selected,
            routable,
            status_styled,
            id_width = id_width,
            name_width = name_width,
        );
    }
    for hint in login_hints {
        println!("{hint}");
    }
    for issue in route_issues {
        let state = if config.disabled_routes.contains(&issue.model) {
            "disabled"
        } else {
            "enabled"
        };
        println!(
            "warning: model route {} is {state}: missing provider model(s): {}; restore them upstream or edit the route, then run `codex-mixin route enable --model {}`",
            issue.model,
            issue.missing_models.join(", "),
            issue.model
        );
    }
    Ok(())
}

fn login_recovery(provider: &ProviderDefinition, issue: &OAuthBindingIssue) -> String {
    let reason = match issue {
        OAuthBindingIssue::AccessTokenExpired => "access token expired",
        OAuthBindingIssue::CredentialMissing { .. } => "login missing",
        OAuthBindingIssue::Unreadable { .. } => {
            return format!(
                "{}: cannot read the saved login. Check access and retry `codex-mixin --no-tui providers list`.",
                provider.id
            );
        }
        OAuthBindingIssue::AccountChanged { .. } => "login no longer matches this account",
        OAuthBindingIssue::AccountUnverified { .. } => "login now names an unverified account",
    };
    let action = if provider
        .oauth
        .as_ref()
        .is_some_and(|binding| binding.source.is_external())
    {
        "Sign back into this account in Codex or run"
    } else {
        "Sign back into this account with"
    };
    let id = &provider.id;
    format!("{id}: {reason}. {action} `codex-mixin --no-tui providers reauthorize {id}`.")
}

fn official_provider_view(
    provider: &ProviderDefinition,
    mut cached_models: Vec<ProviderModel>,
) -> serde_json::Value {
    cached_models
        .sort_by(|left, right| codex_mixin::provider::compare_model_ids(&left.id, &right.id));
    for model in &mut cached_models {
        model.source_context_window = model.context_window;
        if let Some(&context_window) = provider.model_context_overrides.get(&model.id) {
            model.context_window = Some(context_window);
        }
    }
    let available_models = cached_models
        .iter()
        .map(|model| model.id.as_str())
        .collect::<HashSet<_>>();
    // The instance decides whether the account exposes the whole directory or
    // an explicit selection. An unset legacy selection migrated to `All`.
    let mut selected_models = match provider.model_selection {
        ModelSelectionMode::All => cached_models.iter().map(|model| model.id.clone()).collect(),
        ModelSelectionMode::Selected => provider.selected_models.clone(),
    };
    provider.model_order.apply(&mut selected_models);
    let unavailable_selected_models = selected_models
        .iter()
        .filter(|model| !available_models.contains(model.as_str()))
        .collect::<Vec<_>>();
    let routable_model_count = selected_models.len() - unavailable_selected_models.len();
    let needs_refresh = cached_models.is_empty();
    let binding_state = match provider.oauth_binding_state() {
        Some(OAuthBindingState::Ready { .. }) => "ready",
        Some(OAuthBindingState::ReauthRequired(issue)) => issue.as_str(),
        None => "unavailable",
    };
    let mut readiness_issues = Vec::new();
    if needs_refresh {
        readiness_issues.push("Official account model directory needs a refresh".to_owned());
    }
    if binding_state != "ready" {
        readiness_issues.push(format!(
            "ChatGPT account login is not ready: {binding_state}"
        ));
    }
    let mut available_actions = vec!["reauth", "refresh_catalog", "select_models"];
    available_actions.push(if provider.enabled {
        "disable"
    } else {
        "enable"
    });
    available_actions.push("remove");
    let readiness_status = if readiness_issues.is_empty() {
        "healthy"
    } else {
        "degraded"
    };
    let mut view = json!({
        "id": "official",
        "kind": "official",
        "icon": "openai",
        "display_name": if provider.display_name == codex_mixin::provider::ProviderPreset::OpenAi.spec().display_name {
            "OpenAI"
        } else {
            provider.display_name.as_str()
        },
        "enabled": provider.enabled,
        "auxiliary_model_upstream": false,
        "auto_review_model": null,
        "codex_thread_title_model": null,
        "preset_id": null,
        "protocol": "open_ai_responses",
        "base_url": "https://chatgpt.com/backend-api/codex",
        "website_url": "https://chatgpt.com",
        "api_path": "/responses",
        "model_source": {"kind": "static"},
        "api_key_configured": binding_state == "ready",
        "quota_url": null,
        "quota_username": null,
        "quota_workspace_id": null,
        "quota_auth_cookie_configured": false,
        "quota_currency": null,
        "quota_parser": "generic",
        "custom_headers_from_env": {},
        "baidu_auth_bridge": null,
        "baidu_code_report": false,
        "model_refresh": provider.model_refresh,
        "selected_models": selected_models,
        "model_order": provider.model_order,
        "new_models": [],
        "unavailable_selected_models": unavailable_selected_models,
        "cached_models": cached_models,
        "model_context_overrides": provider.model_context_overrides,
        "models_refreshed_at_ms": official_models_refreshed_at_ms(),
        "last_model_refresh_error": if needs_refresh { provider.models_refresh_error.clone() } else { None },
        "readiness": readiness_status,
        "readiness_issues": readiness_issues,
        "routable_model_count": routable_model_count,
    });
    // Additive fields: `id`/`kind`/`preset_id` keep the published v1
    // projection, and these name the real instance that serves the account.
    if let Some(object) = view.as_object_mut() {
        object.insert(
            "cache_warmup".to_owned(),
            json!(provider.cache_warmup_policy()),
        );
        object.insert(
            "quota_warmup".to_owned(),
            json!(provider.quota_warmup_policy()),
        );
        object.insert("instance_id".to_owned(), json!(provider.id));
        object.insert("preset".to_owned(), json!("openai"));
        object.insert(
            "model_selection".to_owned(),
            json!(provider.model_selection),
        );
        object.insert(
            "oauth_binding_source".to_owned(),
            json!(
                provider
                    .oauth
                    .as_ref()
                    .map(|binding| binding.source.as_str())
            ),
        );
        object.insert("codex_primary_account".to_owned(), json!(true));
        object.insert("binding_state".to_owned(), json!(binding_state));
        object.insert("available_actions".to_owned(), json!(available_actions));
        object.insert(
            "plan".to_owned(),
            json!(codex_mixin::provider::detect_provider_plan(provider)),
        );
    }
    view
}

fn official_models_refreshed_at_ms() -> Option<u64> {
    let modified = std::fs::metadata(official_models_cache_path())
        .ok()?
        .modified()
        .ok()?;
    let elapsed = modified.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(elapsed.as_millis()).ok()
}

fn required_config() -> anyhow::Result<StoredGatewayConfig> {
    load_stored_config()?
        .ok_or_else(|| ErrorReason::SetupRequired.error("provider configuration is missing"))
}

fn sync_imagegen_skill() -> anyhow::Result<()> {
    let config = required_config()?;
    let auxiliary_provider_enabled = config
        .providers
        .iter()
        .any(|provider| provider.enabled && provider.auxiliary_model_upstream);
    if reconcile_managed_skills(&codex_home_path(), auxiliary_provider_enabled)? {
        println!(
            "codex imagegen skill: {}; restart Codex Desktop to reload skills",
            if auxiliary_provider_enabled {
                "installed"
            } else {
                "restored official skill"
            }
        );
    }
    Ok(())
}

fn protocol_name(protocol: ProviderProtocol) -> &'static str {
    match protocol {
        ProviderProtocol::AnthropicMessages => "anthropic_messages",
        ProviderProtocol::OpenAiChat => "open_ai_chat",
        ProviderProtocol::OpenAiResponses => "open_ai_responses",
        ProviderProtocol::GoogleGemini => "google_gemini",
    }
}

fn normalize_model_ids(models: Vec<String>) -> anyhow::Result<Vec<String>> {
    let mut normalized = Vec::with_capacity(models.len());
    let mut seen = HashSet::with_capacity(models.len());
    for model in models {
        let model = required("model", model)?;
        if seen.insert(model.clone()) {
            normalized.push(model);
        }
    }
    Ok(normalized)
}
