use std::time::{Duration, Instant};

use codex_mixin::provider::{
    ProviderDefinition, ProviderModelSource, ProviderReadiness, ProviderReadinessStatus,
    discover_provider_models, redact_provider_error,
};
use futures_util::future::join_all;

use crate::cli::commands::doctor::{DoctorProviderCheck, DoctorStatus};

pub(super) async fn check_doctor_providers(
    providers: Vec<ProviderDefinition>,
    timeout: Duration,
    probe_live: bool,
) -> anyhow::Result<Vec<DoctorProviderCheck>> {
    let client = reqwest::Client::builder().timeout(timeout).build()?;
    Ok(join_all(
        providers
            .into_iter()
            .map(|provider| check_doctor_provider(client.clone(), provider, probe_live)),
    )
    .await)
}

pub(super) async fn check_doctor_provider(
    client: reqwest::Client,
    provider: ProviderDefinition,
    probe_live: bool,
) -> DoctorProviderCheck {
    let readiness = provider.readiness();
    let base = DoctorProviderCheck {
        provider_id: provider.id.clone(),
        display_name: provider.display_name.clone(),
        enabled: provider.enabled,
        protocol: format!("{:?}", provider.protocol),
        status: DoctorStatus::Ok,
        selected_model_count: readiness.selected_model_count,
        routable_model_count: readiness.routable_model_count,
        message: String::new(),
        detail: None,
        paid_inference_performed: false,
    };
    if let Err(error) = provider.validate() {
        return DoctorProviderCheck {
            status: DoctorStatus::Error,
            message: "provider configuration failed validation".to_owned(),
            detail: Some(format!("{error:#}")),
            ..base
        };
    }
    if !provider.enabled {
        return DoctorProviderCheck {
            status: DoctorStatus::Warning,
            message: "provider is disabled; skipped network checks".to_owned(),
            ..base
        };
    }
    if readiness.routable_model_count == 0 {
        let message = if readiness.selected_model_count == 0 && readiness.available_model_count > 0
        {
            format!(
                "{} model(s) available but none selected. See `codex-mixin provider select {} --help`.",
                readiness.available_model_count, provider.id
            )
        } else {
            "no selected models are currently available".to_owned()
        };
        return DoctorProviderCheck {
            status: DoctorStatus::Error,
            message,
            detail: readiness_detail(&provider, readiness),
            ..base
        };
    }
    let openai = provider.preset_id.as_deref() == Some("openai");
    let static_source = provider.model_source == ProviderModelSource::Static && !openai;
    if static_source || !probe_live {
        let source = if static_source { "static" } else { "cached" };
        let refreshed = provider
            .models_refreshed_at_ms
            .map(|timestamp| format!(", cache timestamp {timestamp}"))
            .unwrap_or_default();
        return DoctorProviderCheck {
            status: if readiness.status == ProviderReadinessStatus::Degraded {
                DoctorStatus::Warning
            } else {
                DoctorStatus::Ok
            },
            message: format!(
                "{} of {} selected model(s) routable from {} {source} model(s){refreshed}. No upstream request made.",
                readiness.routable_model_count,
                readiness.selected_model_count,
                readiness.available_model_count
            ),
            detail: readiness_detail(&provider, readiness),
            ..base
        };
    }
    let started = Instant::now();
    let models = if openai {
        codex_mixin::application::ech::fetch_openai_account_resource(&provider, true)
            .await
            .and_then(|catalog| codex_mixin::provider::official_models_from_catalog(&catalog))
    } else {
        discover_models_with_ech(&client, &provider).await
    };
    match models {
        Ok(models) => DoctorProviderCheck {
            message: format!(
                "models endpoint healthy; returned {} model(s) in {} ms; no paid inference was performed",
                models.len(),
                started.elapsed().as_millis()
            ),
            detail: provider.models_refresh_error.as_ref().map(|error| {
                format!(
                    "a previous refresh error is still cached, but this check recovered: {error}"
                )
            }),
            ..base
        },
        Err(error) => {
            let error = redact_provider_error(&provider, &format!("{error:#}"));
            tracing::warn!(
                provider_id = %provider.id,
                error = %error,
                "doctor provider model discovery failed"
            );
            DoctorProviderCheck {
                status: DoctorStatus::Error,
                message: "models endpoint connection or response check failed".to_owned(),
                detail: Some(error),
                ..base
            }
        }
    }
}

fn readiness_detail(provider: &ProviderDefinition, readiness: ProviderReadiness) -> Option<String> {
    let mut details = readiness.issues;
    if readiness.unavailable_selected_model_count > 0 {
        details.push(
            "see unavailable_selected_models in `codex-mixin provider list --json`".to_owned(),
        );
    }
    if let Some(error) = &readiness.last_model_refresh_error {
        details.push(redact_provider_error(provider, error));
    }
    (!details.is_empty()).then(|| details.join(". "))
}

async fn discover_models_with_ech(
    client: &reqwest::Client,
    provider: &ProviderDefinition,
) -> anyhow::Result<Vec<codex_mixin::provider::ProviderModel>> {
    let discovery_client = match reqwest::Url::parse(&provider.base_url) {
        Ok(url) => codex_mixin::application::ech::http_client_for_url(
            client,
            &url,
            Duration::from_secs(30),
            Some(&provider.id),
        )
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(
                provider_id = %provider.id,
                error = %format!("{error:#}"),
                "doctor could not prepare the ECH client; using the plain client"
            );
            client.clone()
        }),
        Err(_) => client.clone(),
    };
    discover_provider_models(&discovery_client, provider).await
}
