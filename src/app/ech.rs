//! Configure and test the official GPT ECH connection without credentials.
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use serde::Serialize;

use crate::config::{EchSettings, StoredGatewayConfig, load_stored_config, mutate_stored_config};
use crate::ech::{OfficialEch, PLUS_DOH};
use crate::error::ErrorReason;
use crate::provider::auth::official;
use crate::upstream::transport_log::{
    OfficialTransport, TransportTrace, attach_trace_for, take_trace,
};

#[derive(Serialize)]
pub struct EchStatus {
    pub enabled: bool,
    pub fallback_reason: Option<String>,
    pub doh_url: &'static str,
    pub hosts: [&'static str; 2],
}

pub fn status() -> anyhow::Result<EchStatus> {
    status_for_provider(None)
}

pub fn status_for_provider(provider_id: Option<&str>) -> anyhow::Result<EchStatus> {
    let stored = load_stored_config()?.unwrap_or_default();
    require_provider(&stored, provider_id)?;
    let settings = stored.ech_settings(provider_id.or_else(|| default_provider_id(&stored)));
    Ok(EchStatus {
        enabled: settings.enabled,
        fallback_reason: settings.fallback_reason,
        doh_url: PLUS_DOH,
        hosts: ["chatgpt.com", "api.openai.com"],
    })
}

/// Wrap `default` with the official-host ECH transport when the stored
/// configuration enables it. Every other host keeps `default` unchanged.
///
/// The binary crate cannot reach `crate::ech` directly, so callers outside the
/// library use this entry point instead.
pub async fn http_client_for_url(
    default: &reqwest::Client,
    url: &reqwest::Url,
    timeout: Duration,
    provider_id: Option<&str>,
) -> anyhow::Result<reqwest::Client> {
    crate::ech::provider_http_client(default, url, timeout, provider_id).await
}

pub async fn fetch_openai_account_resource(
    provider: &crate::provider::ProviderDefinition,
    models: bool,
) -> anyhow::Result<serde_json::Value> {
    let url = reqwest::Url::parse("https://chatgpt.com/")?;
    let client = crate::ech::provider_http_client(
        &official::official_client()?,
        &url,
        Duration::from_secs(20),
        Some(&provider.id),
    )
    .await?;
    official::fetch_openai_account_resource_with_client(&client, provider, models).await
}

fn require_provider(stored: &StoredGatewayConfig, provider_id: Option<&str>) -> anyhow::Result<()> {
    if let Some(id) = provider_id {
        ensure!(
            stored.providers.iter().any(|provider| provider.id == id),
            ErrorReason::ProviderNotFound.error(format!("unknown provider: {id}"))
        );
    }
    Ok(())
}

fn default_provider_id(stored: &StoredGatewayConfig) -> Option<&str> {
    stored
        .default_openai_account
        .as_ref()
        .and_then(crate::provider::DefaultOpenAiAccount::instance_id)
}

pub fn set_enabled(enabled: bool, provider_id: Option<&str>) -> anyhow::Result<()> {
    mutate_stored_config(|stored| {
        require_provider(stored, provider_id)?;
        let provider_id = provider_id
            .or_else(|| default_provider_id(stored))
            .map(str::to_owned);
        stored.set_ech_settings(
            provider_id.as_deref(),
            EchSettings {
                enabled,
                fallback_reason: None,
            },
        );
        Ok(())
    })
}

pub fn save_probe_result(probes: &[EchProbe], provider_id: Option<&str>) -> anyhow::Result<bool> {
    ensure!(
        probes.len() == 2 && probes[0].host == "chatgpt.com" && probes[1].host == "api.openai.com",
        "incomplete official ECH probe"
    );
    let enabled = probes.iter().all(EchProbe::ready);
    let reason = (!enabled).then(|| {
        probes
            .iter()
            .filter(|probe| !probe.ready())
            .map(|probe| {
                let reason = probe.error.clone().unwrap_or_else(|| {
                    format!("official endpoint returned HTTP {:?}", probe.http_status)
                });
                format!("{}: {reason}", probe.host)
            })
            .collect::<Vec<_>>()
            .join("; ")
    });
    mutate_stored_config(|stored| {
        require_provider(stored, provider_id)?;
        let provider_id = provider_id
            .or_else(|| default_provider_id(stored))
            .map(str::to_owned);
        stored.set_ech_settings(
            provider_id.as_deref(),
            EchSettings {
                enabled,
                fallback_reason: reason,
            },
        );
        Ok(())
    })?;
    Ok(enabled)
}

#[derive(Serialize)]
pub struct EchProbe {
    pub host: &'static str,
    pub ech_accepted: bool,
    pub resolved_addresses: Vec<std::net::SocketAddr>,
    pub connected_address: Option<std::net::SocketAddr>,
    pub http_status: Option<u16>,
    pub elapsed_ms: u128,
    pub error: Option<String>,
    // A TLS handshake cannot prove the relay's geography or final egress IP.
    pub relay_exit_verified: bool,
}

impl EchProbe {
    pub fn ready(&self) -> bool {
        self.ech_accepted && matches!(self.http_status, Some(200..=299 | 401))
    }
}

async fn probe_host(host: &'static str) -> EchProbe {
    let started = Instant::now();
    let mut addresses = Vec::new();
    let attempt = async {
        let url = if host == "chatgpt.com" {
            official::models_url().await?
        } else {
            reqwest::Url::parse(&format!("https://{host}/v1/models"))?
        };
        let connection = OfficialEch::default()
            .connection(&url, Duration::from_secs(20))
            .await?;
        addresses.clone_from(&connection.addresses);
        let builder = attach_trace_for(
            connection.client.get(url),
            TransportTrace::diagnostic(OfficialTransport::Ech(connection.transport_id)),
        )?;
        let (client, request) = builder.build_split();
        let (request, trace) = take_trace(request?)?;
        let response = trace
            .context("ECH diagnostic request trace is missing")?
            .execute(&client, request)
            .await
            .context("unauthenticated official models check over ECH")?;
        let peer = response
            .remote_addr()
            .context("ECH HTTP response has no peer address")?;
        Ok::<_, anyhow::Error>((peer, response.status().as_u16()))
    };
    let result = tokio::time::timeout(Duration::from_secs(20), attempt)
        .await
        .context("ECH connectivity test timed out")
        .and_then(|result| result);
    EchProbe {
        host,
        ech_accepted: result.is_ok(),
        resolved_addresses: addresses,
        connected_address: result.as_ref().ok().map(|(peer, _)| *peer),
        http_status: result.as_ref().ok().map(|(_, status)| *status),
        elapsed_ms: started.elapsed().as_millis(),
        error: result.err().map(|error| format!("{error:#}")),
        relay_exit_verified: false,
    }
}

pub async fn probe() -> Vec<EchProbe> {
    let (chatgpt, api) = tokio::join!(probe_host("chatgpt.com"), probe_host("api.openai.com"));
    vec![chatgpt, api]
}
