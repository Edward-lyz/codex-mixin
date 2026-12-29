//! Mixin-to-Mixin discovery uses a device grant, never vendor credentials.
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use crate::error::ErrorReason;
use anyhow::{Context, ensure};
use reqwest::{Client, Method, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::{ProviderAdapter, ProviderDefinition, ProviderModel, ProviderProtocol};

pub(crate) const PRESET_ID: &str = "remote-mixin";
pub(crate) const MOUNT: &str = "/mixin";
// Opt in only between two Mixins. Older peers still return standard Responses.
pub(crate) const ROUTE_HEADER: &str = "x-mixin-route-info";
pub(crate) const ROUTE_EVENT: &str = "mixin.route";
// A route receipt contains just one entry of the public directory. Never
// deserialize more metadata from an event than from a full directory read.
pub(crate) const MAX_DIRECTORY_BYTES: usize = 8 * 1024 * 1024;

/// This one-hop control event carries the public identity and rates at the
/// time of dispatch. A device can have an older or manually pinned catalog.
#[derive(Deserialize, Serialize)]
pub(crate) struct RouteReceipt {
    #[serde(rename = "type")]
    pub kind: String,
    pub model: String,
    // Earlier hosts sent only the public slug. An explicitly supplied
    // origin must be a valid object, including when the peer sends null.
    #[serde(
        default,
        deserialize_with = "receipt_origin",
        skip_serializing_if = "Option::is_none"
    )]
    pub origin: Option<Box<ModelOrigin>>,
}

fn receipt_origin<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Box<ModelOrigin>>, D::Error> {
    Box::<ModelOrigin>::deserialize(deserializer).map(Some)
}

/// Only this public description crosses the gateway boundary. A model may
/// contain slashes, dashes and even a provider name, so never parse its slug.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ModelOrigin {
    pub provider_id: String,
    pub provider_display_name: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_kind: Option<String>,
    #[serde(default)]
    pub(crate) price_usd_per_million: Option<super::pricing::ModelPrice>,
}

impl ModelOrigin {
    pub(crate) fn validate_target(&self, slug: &str) -> anyhow::Result<()> {
        super::types::validate_provider_id(&self.provider_id)?;
        ensure!(
            self.route_kind.is_none()
                && !self.model_id.is_empty()
                && !self.model_id.chars().any(char::is_control)
                && !self.provider_display_name.chars().any(char::is_control)
                && super::catalog_model_slug(&self.model_id, &self.provider_id) == slug,
            "invalid remote model identity"
        );
        ensure!(
            self.price_usd_per_million
                .as_ref()
                .is_none_or(super::ModelPrice::has_ordered_tiers),
            "invalid remote model price tiers"
        );
        Ok(())
    }

    pub fn from_provider(
        def: &ProviderDefinition,
        model: &ProviderModel,
        prices: &std::cell::OnceCell<super::ModelPrices>,
    ) -> Option<Box<Self>> {
        Self::from_catalog(def, model, || {
            prices
                .get_or_init(super::ModelPrices::for_directory)
                .lookup(&model.id)
        })
    }

    pub(crate) fn from_catalog(
        def: &ProviderDefinition,
        model: &ProviderModel,
        lookup: impl FnOnce() -> Option<std::sync::Arc<super::ModelPrice>>,
    ) -> Option<Box<Self>> {
        if def.is_remote_mixin() {
            return model.origin.clone();
        }
        let price = lookup().or_else(|| {
            (def.preset_id.as_deref() == Some("agy"))
                .then(|| super::ModelPrices::published_agy_price(&model.id, SystemTime::now()))
                .flatten()
        });
        Some(Box::new(Self {
            provider_id: def.id.clone(),
            provider_display_name: def.display_name.clone(),
            model_id: model.id.clone(),
            route_kind: None,
            price_usd_per_million: price.as_deref().cloned(),
        }))
    }
}

/// The extension is optional so a paired client can still refresh a v1
/// gateway that only implements the OpenAI-compatible fields.
#[derive(Debug, Deserialize, Serialize)]
pub struct DirectoryModel {
    #[serde(flatten)]
    pub model: crate::anthropic::ModelInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Box<ModelOrigin>>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct PublishedProvider {
    pub id: String,
    pub display_name: String,
    pub readiness: String,
    pub models_refreshed_at_ms: Option<u64>,
}

#[derive(Deserialize)]
pub(crate) struct Directory {
    #[serde(default)]
    pub limits: Option<crate::gateway_access::AccessLimits>,
    // Legacy peers reject unknown budget variants inside limits. Keep the
    // optional wire extension separate and reassemble it for the current CLI.
    #[serde(default)]
    sampled_budgets: Vec<crate::gateway_access::ProviderBudget>,
    #[serde(default)]
    pub mixin_version: String,
    #[serde(default)]
    pub providers: Vec<PublishedProvider>,
    pub data: Vec<DirectoryModel>,
}

impl Directory {
    pub(crate) async fn fetch(def: &ProviderDefinition) -> anyhow::Result<Self> {
        Self::fetch_if_changed(def, None)
            .await?
            .context("missing remote directory")
            .map(|(directory, _)| directory)
    }

    pub(crate) async fn fetch_if_changed(
        def: &ProviderDefinition,
        tag: Option<&str>,
    ) -> anyhow::Result<Option<(Self, Option<String>)>> {
        validate(def)?;
        let Some((mut directory, revision)) =
            request::<Self>(Method::GET, &def.base_url, "models", &def.auth.api_key, tag).await?
        else {
            return Ok(None);
        };
        if let Some(limits) = &mut directory.limits {
            limits.budgets.append(&mut directory.sampled_budgets);
        }
        for entry in &directory.data {
            let Some(origin) = &entry.origin else {
                continue;
            };
            ensure!(
                entry.model.owned_by.as_deref() == Some(&origin.provider_id),
                "invalid remote model origin"
            );
            if let Some(kind) = origin.route_kind.as_deref() {
                ensure!(
                    matches!(kind, "failover" | "fusion" | "schedule")
                        && origin.provider_id == crate::CODEX_MIXIN_PROVIDER
                        && origin.model_id == entry.model.id
                        && !origin.model_id.chars().any(char::is_control)
                        && !origin.provider_display_name.chars().any(char::is_control)
                        && entry
                            .model
                            .id
                            .starts_with(super::registry::FUSION_MODEL_PREFIX)
                        && origin.price_usd_per_million.is_none(),
                    "invalid remote model route"
                );
            } else {
                origin.validate_target(&entry.model.id)?;
            }
        }
        Ok(Some((directory, revision)))
    }
}
// Three bytes encode as four base64url characters. Keep invitations short
// without reducing the 144 bits of randomness used for a single redemption.
pub(crate) const TICKET_BYTES: usize = 18;
pub(crate) const TICKET_LENGTH: usize = TICKET_BYTES * 4 / 3;
// Leave room for credential rotation formats but reject oversized headers
// before attempting any device-state I/O.
pub(crate) const MAX_DEVICE_KEY_BYTES: usize = 256;

#[derive(Debug)]
pub(crate) struct RemoteMixin;
pub(super) static ADAPTER: RemoteMixin = RemoteMixin;

impl ProviderAdapter for RemoteMixin {
    // The raw Images API selects an auxiliary/default account independently
    // of the published model catalog. Vision inputs still use Responses.
    fn image_generation_path(&self, _def: &ProviderDefinition) -> Option<String> {
        None
    }

    fn format_model_display_name(&self, def: &ProviderDefinition, model: &ProviderModel) -> String {
        let name = model.display_name.as_deref().unwrap_or(&model.id);
        format!("{name} \u{b7} {}", def.display_name)
    }
}

impl ProviderDefinition {
    pub fn is_remote_mixin(&self) -> bool {
        self.preset_id.as_deref() == Some(PRESET_ID)
    }

    /// Encrypted shares use a live invalidation stream instead of the LAN timer.
    pub fn is_relay_mixin(&self) -> bool {
        self.is_remote_mixin() && super::tunnel::is_tunnel(&self.base_url)
    }

    /// Only a negotiated invalidation can trigger another automatic read.
    /// Legacy hosts can answer a conditional GET with either 304 or 200.
    pub(crate) async fn catalog_changed(&self, tag: &str) -> anyhow::Result<bool> {
        use super::tunnel;
        validate(self)?;
        ensure!(self.is_relay_mixin(), "expected an encrypted remote");
        let request = Client::builder()
            .no_proxy()
            .build()?
            .get(format!("{}/v1/models", self.base_url))
            .bearer_auth(&self.auth.api_key)
            .header(reqwest::header::IF_NONE_MATCH, tag)
            .header(tunnel::WATCH, "1")
            .build()?;
        let mut reply = tunnel::execute(request, Duration::from_secs(30)).await?;
        if reply.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(false);
        }
        ensure!(
            reply.status() == reqwest::StatusCode::OK,
            "remote catalog watch returned {}",
            reply.status()
        );
        if !reply.headers().get(tunnel::WATCH).is_some_and(|v| v == "1") {
            return Ok(false);
        }
        ensure!(
            reply.chunk().await?.is_some_and(|b| b.as_ref() == b"1"),
            "remote catalog watch ended"
        );
        Ok(true)
    }

    pub fn is_limited_remote(&self) -> bool {
        self.is_remote_mixin()
            && self
                .auth
                .api_key
                .starts_with(crate::gateway_access::SCOPED_KEY_PREFIX)
    }
}

pub(crate) fn public_root(value: &str) -> anyhow::Result<Url> {
    let url = Url::parse(value).context("invalid Mixin gateway address")?;
    let allow_http = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unique_local(),
        _ => false,
    };
    ensure!(
        url.has_host()
            && (url.scheme() == "https" || (url.scheme() == "http" && allow_http))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && !value.contains(['@', '\\'])
            && !value.chars().any(char::is_control),
        "use a gateway URL without credentials, query or fragment; HTTP requires a loopback, private IPv4 or unique local IPv6 address. Use HTTPS for hostnames and public IPs"
    );
    Ok(url)
}

pub(super) fn validate(def: &ProviderDefinition) -> anyhow::Result<()> {
    let url = public_root(&def.base_url)?;
    ensure!(
        def.id != "auto"
            && url.path().ends_with(MOUNT)
            && def.protocol == ProviderProtocol::OpenAiResponses
            && def.api_path == "/v1/responses"
            && matches!(&def.model_source, super::ProviderModelSource::OpenAiCompatible { path } if path == "/v1/models")
            && def.quota_url.as_deref() == Some(&format!("{}/v1/quotas", def.base_url))
            && def.auth.header == super::ProviderAuthHeader::AuthorizationBearer
            && def.auth.aws_sigv4.is_none()
            && def.native_plugin_id.is_none()
            && def.request_policy.custom_headers_from_env.is_empty(),
        "remote Mixin endpoints and credentials are set by pairing"
    );
    Ok(())
}

pub(crate) async fn pair(base: &str, ticket: &str) -> anyhow::Result<String> {
    #[derive(serde::Deserialize)]
    struct Pairing {
        key: String,
        version: u32,
    }
    let (result, _) = request::<Pairing>(Method::POST, base, "pair", ticket, None)
        .await?
        .context("missing pairing response")?;
    ensure!(result.version == 1, "unsupported remote Mixin protocol");
    ensure!(
        result.key.starts_with("sk-")
            && result.key.len() <= MAX_DEVICE_KEY_BYTES
            && result
                .key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid Mixin device credential"
    );
    Ok(result.key)
}

pub(crate) async fn get<T: DeserializeOwned>(
    def: &ProviderDefinition,
    resource: &str,
) -> anyhow::Result<T> {
    validate(def)?;
    request(
        Method::GET,
        &def.base_url,
        resource,
        &def.auth.api_key,
        None,
    )
    .await?
    .context("missing remote Mixin response")
    .map(|(value, _)| value)
}

async fn request<T: DeserializeOwned>(
    method: Method,
    base: &str,
    resource: &str,
    secret: &str,
    tag: Option<&str>,
) -> anyhow::Result<Option<(T, Option<String>)>> {
    // Never send plaintext tickets or device keys through a configured proxy.
    static DIRECT: OnceLock<Client> = OnceLock::new();
    static HTTPS: OnceLock<Client> = OnceLock::new();
    let direct = base.starts_with("http://");
    let pool = if direct { &DIRECT } else { &HTTPS };
    let client = match pool.get() {
        Some(client) => client.clone(),
        None => {
            // Never follow a location supplied by the remote with a credential.
            let builder = if direct {
                Client::builder().no_proxy()
            } else {
                crate::platform::proxy::auto_proxy(Client::builder())
            };
            let client = builder
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(30))
                .build()?;
            let _ = pool.set(client.clone());
            client
        }
    };
    let mut request = client
        .request(method, format!("{base}/v1/{resource}"))
        .bearer_auth(secret);
    if let Some(tag) = tag {
        request = request.header(reqwest::header::IF_NONE_MATCH, tag);
    }
    let mut response = if super::tunnel::is_tunnel(base) {
        super::tunnel::execute(request.build()?, Duration::from_secs(30)).await?
    } else {
        request.send().await.context("contact remote Mixin")?
    };
    if tag.is_some() && response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(None);
    }
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        anyhow::bail!(
            ErrorReason::LoginRequired.error(
                "remote Mixin rejected the invitation or device; request a new pairing link"
            )
        );
    }
    if response.status() == reqwest::StatusCode::NOT_FOUND && resource.starts_with("usage") {
        anyhow::bail!(
            "remote Mixin usage endpoint not found (404); check the proxy path and upgrade the host to a build with remote_usage"
        );
    }
    ensure!(
        response.status().is_success(),
        ErrorReason::from_status(response.status()).error(format!(
            "remote Mixin {resource} returned {}",
            response.status()
        ))
    );
    // Bound the validator retained for each connection independently of the
    // HTTP body. A normal weak tag contains a UUID and a refresh generation.
    const MAX_ETAG_BYTES: usize = 256;
    let revision = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= MAX_ETAG_BYTES)
        .map(str::to_owned);
    // Bound decompressed discovery results, including chunked responses.
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            data.len() + chunk.len() <= MAX_DIRECTORY_BYTES,
            "remote Mixin {resource} response exceeds 8 MiB"
        );
        data.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&data)
        .map(|body| Some((body, revision)))
        .map_err(|_| anyhow::anyhow!("invalid remote Mixin {resource} response"))
}
