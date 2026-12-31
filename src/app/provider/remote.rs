use anyhow::{Context, ensure};
use serde_json::{Value, json};
use std::time::Duration;

use crate::config::devices;
pub use crate::config::devices::{InvitationOptions, keys, list, revoke, revoke_key};
use crate::config::sharing::{Sharing, lan_ips};
use crate::gateway_access::{AccessLimits, BudgetSource};
use crate::provider::tunnel;
use crate::provider::{ModelSelectionMode, ProviderPreset, remote};
use tokio::sync::{broadcast, mpsc};
use tokio_util::task::AbortOnDropHandle;

/// Bound terminal and shell input while allowing reverse-proxy path prefixes.
pub const MAX_LINK_BYTES: usize = 4096;

pub fn sharing_status(gateway_urls: &[String]) -> anyhow::Result<Value> {
    let sharing = Sharing::read()?;
    let direct: Vec<_> = gateway_urls
        .iter()
        .filter(|s| {
            remote::public_root(s).is_ok_and(|root| match root.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_private(),
                Some(url::Host::Ipv6(ip)) => ip.is_unique_local(),
                _ => false,
            })
        })
        .collect();
    Ok(json!({
        "lan_ips":lan_ips(),
        "direct": direct,
        "relay":tunnel::COMMUNITY,
        "target":sharing.as_ref().map(|s|&s.target),
        "connected":sharing.as_ref().is_some_and(Sharing::ready),
    }))
}

/// Preserve the original Rust API and its single-use, ten-minute invitation.
pub async fn share(via: &str, name: &str, limits: AccessLimits) -> anyhow::Result<Value> {
    share_with_options(via, name, limits, InvitationOptions::default()).await
}

pub async fn share_with_options(
    via: &str,
    name: &str,
    limits: AccessLimits,
    invitation: InvitationOptions,
) -> anyhow::Result<Value> {
    let target = if via == "community" {
        tunnel::COMMUNITY
    } else {
        via.trim().trim_end_matches('/')
    };
    let (sharing, created) = Sharing::enable(target)?;
    // Only issue a ticket once the public route actually reaches the pairing API.
    let result = async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let ready = async {
            loop {
                let current = Sharing::read()?
                    .filter(|s| s.secret == sharing.secret)
                    .context("sharing stopped")?;
                let address = current.address();
                if current.ready() && current.identity.is_some() {
                    let probe = client.get(format!("{address}/mixin/v1/models")).build()?;
                    let response =
                        tunnel::execute(probe, std::time::Duration::from_secs(10)).await?;
                    ensure!(
                        response.status() == reqwest::StatusCode::UNAUTHORIZED,
                        "unexpected pairing endpoint"
                    );
                    return Ok(address);
                }
                if current.ready()
                    && client
                        .get(format!("{address}/mixin/v1/models"))
                        .send()
                        .await
                        .is_ok_and(|r| r.status() == reqwest::StatusCode::UNAUTHORIZED)
                {
                    return Ok::<_, anyhow::Error>(address);
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        };
        let address = tokio::time::timeout(std::time::Duration::from_secs(12), ready)
            .await
            .context("sharing unavailable: start the gateway and check the relay address")??;
        issue_link(
            &address,
            name,
            limits,
            invitation,
            Some(crate::config::sharing::route_id(sharing.secret)),
        )
        .await
    }
    .await;
    if result.is_err() && created {
        Sharing::disable(Some(&sharing))?;
    }
    result
}

pub async fn unshare() -> anyhow::Result<()> {
    let old = Sharing::read()?;
    Sharing::disable(old.as_ref())?;
    if let Some(old) = old {
        devices::revoke_share(&crate::config::sharing::route_id(old.secret))?;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while old.ready() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .context("sharing is still shutting down")?;
    }
    Ok(())
}

/// One subscriber per enabled relay grant. Reloading unrelated settings or
/// committing the newly discovered catalog must not reconnect the watcher.
#[derive(Default)]
pub struct RelayCatalogs {
    active: std::collections::HashMap<String, Follower>,
}

struct Follower {
    base: String,
    credential: String,
    refresh: Option<crate::provider::ModelRefreshPolicy>,
    _task: AbortOnDropHandle<()>,
}

impl RelayCatalogs {
    pub fn reconcile(&mut self, config: &crate::config::GatewayConfig, updates: &mpsc::Sender<()>) {
        let targets = config.providers.iter().filter(|p| {
            p.enabled && p.is_relay_mixin() && p.model_refresh.is_none_or(|r| r.enabled)
        });
        self.active.retain(|id, current| {
            targets.clone().any(|p| {
                p.id == *id
                    && current.base == p.base_url
                    && current.credential == p.auth.api_key
                    && current.refresh == p.model_refresh
            })
        });
        for provider in targets {
            self.active.entry(provider.id.clone()).or_insert_with(|| {
                // Subscribe synchronously so a first request cannot race task startup.
                let task = tokio::spawn(follow_catalog(
                    provider.clone(),
                    updates.clone(),
                    tunnel::ACTIVITY.subscribe(),
                ));
                Follower {
                    base: provider.base_url.clone(),
                    credential: provider.auth.api_key.clone(),
                    refresh: provider.model_refresh,
                    _task: AbortOnDropHandle::new(task),
                }
            });
        }
    }
}

async fn demand(rx: &mut broadcast::Receiver<tunnel::Activity>, pin: &str) -> Option<String> {
    loop {
        match rx.recv().await {
            Ok((active, rev)) if active == pin => return rev,
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return None,
        }
    }
}

async fn wait_for_catalog(
    provider: &crate::provider::ProviderDefinition,
    known: &str,
    wake: &mut broadcast::Receiver<tunnel::Activity>,
    pin: &str,
    last_use: &mut tokio::time::Instant,
) -> Option<anyhow::Result<bool>> {
    let wait = provider.catalog_changed(known);
    tokio::pin!(wait);
    loop {
        tokio::select! {
            result = &mut wait => return Some(result),
            revision = demand(wake, pin) => {
                *last_use = tokio::time::Instant::now();
                if revision.is_some_and(|revision|revision!=known) {
                    return Some(Ok(true));
                }
            },
            _ = tokio::time::sleep_until(*last_use + tunnel::IDLE) => return None,
        }
    }
}

async fn follow_catalog(
    provider: crate::provider::ProviderDefinition,
    updates: mpsc::Sender<()>,
    mut wake: broadcast::Receiver<tunnel::Activity>,
) {
    use tokio::time::Instant;
    let Some(pin) = tunnel::relay_pin(&provider.base_url) else {
        return;
    };
    // Join and explicit discovery fetch directly. An idle gateway spends
    // no upgrades on a catalog watcher until a real request completes.
    demand(&mut wake, pin).await;
    let mut tag = None;
    let mut last_use = Instant::now();
    let legacy_delay = Duration::from_secs(
        provider
            .model_refresh
            .map_or(crate::provider::MIN_MODEL_REFRESH_INTERVAL_SECONDS, |p| {
                p.interval_seconds
            }),
    );
    loop {
        // Bound active discovery like LAN discovery. Waiting for a later
        // notification must not occupy one of the network permits.
        static READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let Ok(permit) = READS.acquire().await else {
            return;
        };
        let refreshed = refresh(provider.id.clone(), tag.take()).await;
        drop(permit);
        let mut next = Instant::now();
        match refreshed {
            Ok((revision, changed)) => {
                tag = revision;
                if changed {
                    // This is a coalesced wake-up; the managed client always
                    // reads the entire committed catalog on receipt.
                    let _ = updates.try_send(());
                }
            }
            Err(error) => {
                tracing::warn!(provider_id = %provider.id, %error, "remote catalog unavailable; waiting for use");
            }
        }
        if let Some(known) = tag.as_deref() {
            match wait_for_catalog(&provider, known, &mut wake, pin, &mut last_use).await {
                Some(Ok(true)) => continue,
                Some(Ok(false)) => next += legacy_delay,
                Some(Err(error)) => {
                    tracing::debug!(provider_id = %provider.id, %error, "catalog subscription closed");
                }
                None => {}
            }
        } else {
            next += legacy_delay;
        }
        // No timer can initiate a network request here. Older peers, idle
        // sessions and outages only revalidate on demand or manual discovery.
        loop {
            demand(&mut wake, pin).await;
            last_use = Instant::now();
            if last_use >= next {
                break;
            }
        }
    }
}

/// Conditional background discovery, also used by a foreground Mixin
/// without a desktop shell. A 304 must not rewrite the saved configuration.
pub async fn refresh(id: String, tag: Option<String>) -> anyhow::Result<(Option<String>, bool)> {
    let snapshot = tokio::task::spawn_blocking(move || super::provider_for_refresh(&id)).await??;
    ensure!(
        snapshot.is_remote_mixin()
            && snapshot.enabled
            && snapshot.model_refresh.is_none_or(|policy| policy.enabled),
        "remote refresh disabled"
    );
    let previous = if snapshot.models_refresh_error.is_none() {
        tag.as_deref()
    } else {
        None
    };
    match remote::Directory::fetch_if_changed(&snapshot, previous).await {
        Ok(None) => Ok((tag, false)),
        Ok(Some((directory, tag))) => {
            let changes = tokio::task::spawn_blocking(move || {
                let models = directory.into_models();
                // A v1 server or proxy may omit validators. Do not rewrite
                // preferences or clear new-model badges on every poll.
                if snapshot.models_refresh_error.is_none()
                    && snapshot.models_refreshed_at_ms.is_some()
                    && snapshot.cached_models == models
                {
                    return Ok(crate::provider::ModelDiscoveryChanges::default());
                }
                super::commit_discovered_models(&snapshot.id, &snapshot, models, None)
            })
            .await??;
            Ok((
                tag,
                !changes.added.is_empty()
                    || !changes.removed.is_empty()
                    || !changes.updated.is_empty(),
            ))
        }
        Err(error) => {
            let message = crate::provider::redact_provider_error(&snapshot, &format!("{error:#}"));
            if snapshot.models_refresh_error.as_deref() != Some(&message) {
                tokio::task::spawn_blocking(move || {
                    super::record_refresh_failure(&snapshot.id, &snapshot, message, None)
                })
                .await??;
            }
            Err(error)
        }
    }
}

async fn connected(id: &str) -> anyhow::Result<crate::provider::ProviderDefinition> {
    let gateway = id.to_owned();
    let provider =
        tokio::task::spawn_blocking(move || super::provider_for_refresh(&gateway)).await??;
    ensure!(
        provider.is_remote_mixin() && provider.enabled,
        "expected an enabled remote Mixin provider"
    );
    Ok(provider)
}

/// These totals include all computers served by this gateway. Keep them
/// separate from the local ledger, which already counted this machine.
pub async fn usage(id: &str, days: Option<u64>, daily: bool) -> anyhow::Result<bytes::Bytes> {
    #[derive(serde::Deserialize, serde::Serialize)]
    struct Row {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        day: Option<u64>,
        #[serde(flatten)]
        counters: crate::gateway::ProviderTokenUsage,
    }
    let provider = connected(id).await?;
    let mut path = if daily { "usage/daily" } else { "usage" }.to_string();
    if let Some(days) = days {
        ensure!(
            (1..=crate::usage::MAX_USAGE_DAYS).contains(&days),
            "usage days must be between 1 and 3650"
        );
        path.push_str(&format!("?days={days}"));
    }
    let mut rows: Vec<Row> = remote::get(&provider, &path).await?;
    for row in &mut rows {
        let counters = &mut row.counters;
        let owner = &mut counters.provider_id;
        ensure!(
            daily == row.day.is_some()
                && row.day.is_none_or(|day| i64::try_from(day).is_ok())
                && !owner.is_empty()
                && !owner.contains('/')
                && !owner.chars().any(char::is_control)
                && !counters.model_id.is_empty()
                && !counters.model_id.chars().any(char::is_control)
                && counters.unpriced_request_count <= counters.request_count
                && counters
                    .estimated_cost_usd
                    .is_none_or(|cost| cost.is_finite() && cost >= 0.0),
            "invalid remote Mixin usage"
        );
        *owner = format!("{id}/{owner}");
    }
    Ok(bytes::Bytes::from(serde_json::to_vec(&rows)?))
}

/// Only fixed-size chart buckets cross the device boundary. Converting
/// through the local type also drops unknown fields from a newer peer.
pub async fn usage_series(
    id: &str,
    window: &str,
    by_provider: bool,
) -> anyhow::Result<bytes::Bytes> {
    let provider = connected(id).await?;
    let window = window.trim().to_ascii_lowercase();
    ensure!(
        crate::usage::UsageSeriesWindow::parse(&window).is_some(),
        "unsupported remote usage series window"
    );
    let path = format!("usage/series?window={window}&by_provider={by_provider}");
    let mut rows: Vec<crate::usage::UsageSeriesBucket> = remote::get(&provider, &path).await?;
    for row in &mut rows {
        ensure!(
            row.provider_id.is_some() == by_provider
                && row.unpriced_request_count <= row.requests
                && row.estimated_cost_usd.is_finite()
                && row.estimated_cost_usd >= 0.0,
            "invalid remote Mixin usage series"
        );
        if let Some(owner) = row.provider_id.as_mut() {
            ensure!(
                !owner.is_empty() && !owner.contains('/') && !owner.chars().any(char::is_control),
                "invalid remote Mixin provider"
            );
            *owner = format!("{id}/{owner}");
        }
    }
    Ok(bytes::Bytes::from(serde_json::to_vec(&rows)?))
}

/// Resolve provider shares once when signing. A pinned vendor window may
/// renew only from a fresh vendor measurement, never by resetting on error.
pub async fn issue(name: &str, limits: AccessLimits, direct: bool) -> anyhow::Result<Value> {
    issue_grant(
        name,
        limits,
        (!direct).then(InvitationOptions::default),
        None,
    )
    .await
}

async fn issue_grant(
    name: &str,
    mut limits: AccessLimits,
    invitation: Option<InvitationOptions>,
    share: Option<String>,
) -> anyhow::Result<Value> {
    if let Some(limit) = limits.max_concurrent {
        ensure!(
            limit > 0 && (limit as usize) <= tokio::sync::Semaphore::MAX_PERMITS,
            "invalid maximum concurrency"
        );
    }
    let mut meters = Vec::new();
    if limits.models.is_some() || !limits.budgets.is_empty() {
        // A global custom budget is independent of the provider catalog,
        // including during the first run before any provider is configured.
        let catalog = if limits.models.is_some()
            || limits.budgets.iter().any(|rule| rule.provider_id.is_some())
        {
            super::gateway_model_directory().await?
        } else {
            Vec::new()
        };
        let public = catalog
            .iter()
            .filter(|entry| {
                entry.origin.as_ref().is_some_and(|origin| {
                    entry.model.owned_by.as_ref() == Some(&origin.provider_id)
                })
            })
            .collect::<Vec<_>>();
        if let Some(selected) = &limits.models {
            ensure!(
                !selected.is_empty(),
                "select at least one model or omit the model filter"
            );
            for model in selected {
                ensure!(
                    public.iter().any(|entry| entry.model.id == *model),
                    "model is not published: {model}"
                );
            }
            if selected
                .iter()
                .any(|model| model.starts_with(crate::config::FUSION_MODEL_PREFIX))
            {
                validate_route_members(selected)?;
            }
        }
        let mut seen = std::collections::HashSet::new();
        for rule in &limits.budgets {
            ensure!(
                seen.insert(rule.provider_id.as_deref()),
                "duplicate budget for the same provider"
            );
            let rows = if let Some(id) = rule.provider_id.as_deref() {
                ensure!(
                    public
                        .iter()
                        .any(|entry| entry.model.owned_by.as_deref() == Some(id)
                            && entry
                                .origin
                                .as_ref()
                                .is_some_and(|o| o.route_kind.is_none())
                            && limits.allows(&entry.model.id)),
                    "provider has no permitted model: {id}"
                );
                if rule.source == BudgetSource::Custom {
                    Vec::new()
                } else {
                    super::quota::rows(Some(id)).await?
                }
            } else {
                Vec::new()
            };
            let meter = devices::Meter::open(rule, &rows, chrono::Utc::now().timestamp())?;
            if let Some(sample) = &meter.sample {
                // A Gemini ceiling must not silently grant Claude access on
                // the same account. Validate the exact backend ids at issuance.
                ensure!(
                    limits.models.is_some(),
                    "select the models for a sampled provider window"
                );
                for entry in public.iter().filter(|item| {
                    item.model.owned_by == rule.provider_id && limits.allows(&item.model.id)
                }) {
                    ensure!(
                        entry
                            .origin
                            .as_ref()
                            .is_some_and(|origin| sample.includes(&origin.model_id)),
                        "model {} does not belong to the selected quota window",
                        entry.model.id
                    );
                }
            }
            meters.push(meter);
        }
    }
    for (rule, meter) in limits.budgets.iter_mut().zip(&meters) {
        if meter.sample.is_some() {
            rule.unit = crate::gateway_access::BudgetUnit::Percent;
        }
    }
    let name = name.to_owned();
    tokio::task::spawn_blocking(move || devices::issue(&name, limits, meters, invitation, share))
        .await?
}

fn validate_route_members(selected: &std::collections::BTreeSet<String>) -> anyhow::Result<()> {
    let snapshot = crate::config::load_stored_config_read_only()?;
    let config = crate::config::GatewayConfig::from_config_snapshot(snapshot)?;
    for route in selected
        .iter()
        .filter(|id| id.starts_with(crate::config::FUSION_MODEL_PREFIX))
    {
        let members = if let Some(profile) = config.route_fusion_profile(route) {
            profile
                .referenced_models()
                .into_iter()
                .map(str::to_owned)
                .collect()
        } else {
            config
                .route_primary_member_models(route)
                .context("unknown model route")?
        };
        for member in members {
            let slug = match member.strip_prefix(crate::config::OFFICIAL_MODEL_PREFIX) {
                Some(model) => crate::provider::catalog_model_slug(
                    model,
                    &config
                        .default_openai_provider()
                        .context("missing default account")?
                        .id,
                ),
                None => member,
            };
            ensure!(
                selected.contains(&slug),
                "route {route} also requires selecting {slug}"
            );
        }
    }
    Ok(())
}

/// Preserve the original Rust API for callers using the default lifetime and slot count.
pub async fn invite(url: &str, name: &str, limits: AccessLimits) -> anyhow::Result<Value> {
    invite_with_options(url, name, limits, InvitationOptions::default()).await
}

pub async fn invite_with_options(
    url: &str,
    name: &str,
    limits: AccessLimits,
    invitation: InvitationOptions,
) -> anyhow::Result<Value> {
    issue_link(url, name, limits, invitation, None).await
}

async fn issue_link(
    url: &str,
    name: &str,
    limits: AccessLimits,
    invitation: InvitationOptions,
    share: Option<String>,
) -> anyhow::Result<Value> {
    let root = remote::public_root(url.trim())?;
    let scheme = if root.scheme() == "http" {
        "mixin+http"
    } else {
        "mixin"
    };
    let authority = root[url::Position::BeforeHost..].trim_end_matches('/');
    let prefix = if tunnel::is_tunnel(url) {
        format!("{}{}#", tunnel::LINK, root.path().trim_start_matches('/'))
    } else {
        format!("{scheme}://{authority}#")
    };
    ensure!(
        prefix.len() + remote::TICKET_LENGTH <= MAX_LINK_BYTES,
        "Mixin invitation is too long"
    );
    let mut result = issue_grant(name, limits, Some(invitation), share).await?;
    let ticket = result
        .as_object_mut()
        .and_then(|obj| obj.remove("ticket"))
        .context("missing invitation")?;
    result["link"] = json!(format!(
        "{prefix}{}",
        ticket.as_str().context("invalid invitation")?
    ));
    Ok(result)
}

/// Compare the live publication with the client's last synchronized selection.
/// This uses the same quota cache as the menu bar and sends no inference.
pub async fn status(id: &str) -> anyhow::Result<Value> {
    let provider = connected(id).await?;
    let (directory, quotas) = tokio::try_join!(
        remote::Directory::fetch(&provider),
        super::quota::rows(Some(id)),
    )?;
    let selected = provider
        .effective_selected_models()
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    let models = directory.data.into_iter().map(|entry| {
        let model = entry.model;
        let local_id = crate::provider::catalog_model_slug(&model.id, id);
        json!({
            "id": local_id, "remote_id": model.id, "provider_id": model.owned_by,
            "origin": entry.origin,
            "display_name": model.display_name, "selected": selected.contains(&model.id),
            "context_window": model.context_window, "max_output_tokens": model.max_output_tokens,
            "price_type": model.price_type, "ratio": model.ratio, "supports_tool_search": model.supports_tool_search,
            "supports_image": model.supports_image, "supports_thinking": model.supports_thinking,
            "supports_function_tools": model.supports_function_tools, "supports_web_search": model.supports_web_search,
        })
    }).collect::<Vec<_>>();
    Ok(json!({
        "id": id, "display_name": provider.display_name, "mixin_version": directory.mixin_version,
        "providers": directory.providers, "models": models, "quotas": quotas, "limits": directory.limits,
    }))
}

/// Validate the local destination before consuming a pairing slot.
/// Once redeemed, persist the key before fetching any slow vendor metadata.
pub async fn join(
    link: &str,
    id: Option<String>,
    display_name: Option<String>,
) -> anyhow::Result<String> {
    ensure!(
        link.trim().len() <= MAX_LINK_BYTES,
        "Mixin invitation is too long"
    );
    let (address, ticket) = link
        .trim()
        .split_once('#')
        .context("expected a Mixin pairing link")?;
    ensure!(
        ticket.len() == remote::TICKET_LENGTH
            && ticket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid Mixin invitation"
    );
    let address = if let Some(pin) = address.strip_prefix(tunnel::LINK) {
        tunnel::validate_pin(pin)?;
        tunnel::root(pin)
    } else if let Some(host) = address.strip_prefix("mixin://") {
        format!("https://{host}")
    } else if let Some(host) = address.strip_prefix("mixin+http://") {
        format!("http://{host}")
    } else {
        anyhow::bail!("expected a mixin:// pairing link");
    };
    let root = remote::public_root(&address)?;
    let config = crate::config::effective_stored_config()?;
    let base = id.is_none().then_some(remote::PRESET_ID);
    let id = id.unwrap_or_else(|| super::build::allocate_provider_id(&config, remote::PRESET_ID));
    ensure!(
        !config.providers.iter().any(|p| p.id == id),
        "provider already exists: {id}"
    );
    ensure!(
        id != "auto",
        "remote Mixin provider id auto would conflict with local routes"
    );
    let mut provider = ProviderPreset::RemoteMixin.create(id, "");
    provider.display_name = match display_name {
        Some(name) => super::required("display name", name)?,
        None if tunnel::is_tunnel(&address) => "Remote Mixin".into(),
        None => root.host_str().context("missing Mixin host")?.to_owned(),
    };
    provider.base_url = format!("{}{}", root.as_str().trim_end_matches('/'), remote::MOUNT);
    // On legacy relays this interval is a demand-driven cooldown. New relays
    // send encrypted invalidations; manual discovery remains immediate.
    if tunnel::is_tunnel(&address) {
        provider.model_refresh = Some(crate::provider::ModelRefreshPolicy {
            enabled: true,
            interval_seconds: 300,
        });
    }
    provider.quota_url = Some(format!("{}/v1/quotas", provider.base_url));
    provider.model_selection = ModelSelectionMode::All;
    // A disabled draft validates the local fields without requiring a key.
    provider.enabled = false;
    provider.validate()?;
    provider.auth.api_key = remote::pair(&provider.base_url, ticket).await?;
    provider.enabled = true;
    provider.validate()?;
    Ok(super::add_provider(provider, None, base)?)
}
