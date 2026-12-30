//! Only this subtree is meant for publication behind a VPS HTTPS proxy.
//! Device authentication is mandatory even if the proxy has a local IP.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Extension, Request};
use axum::middleware::{Next, from_fn_with_state};
use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use super::*;
use crate::config::devices;
use crate::gateway_access::bearer_token;
use crate::provider::tunnel::codec;

pub(super) use crate::gateway_access::DEVICE_HEADER;
#[derive(Clone)]
pub(super) struct GrantOwner {
    pub id: String,
    pub usage_agent: Option<String>,
}

/// Read sanitized quota windows for the immutable serving generation.
pub type QuotaReader = fn(Arc<GatewayConfig>) -> BoxFuture<'static, anyhow::Result<Vec<Value>>>;

/// An exclusive listener never mounts regular LAN or management endpoints.
#[derive(Clone, Copy)]
pub enum RemoteApi {
    Disabled,
    Shared(QuotaReader),
    Exclusive(QuotaReader),
}

pub(super) fn start_sampler(
    state: &AppState,
    api: RemoteApi,
) -> Option<tokio::task::JoinHandle<()>> {
    let (RemoteApi::Shared(read) | RemoteApi::Exclusive(read)) = api else {
        return None;
    };
    let config = state.config.clone();
    Some(tokio::spawn(async move {
        let mut tick = tokio::time::interval(devices::sampled::INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Err(error) = sample_windows(&config, read, None).await {
                tracing::warn!(%error,"shared quota observation failed");
            }
        }
    }))
}

async fn sample_windows(
    config: &Arc<GatewayConfig>,
    read: QuotaReader,
    wake: Option<String>,
) -> anyhow::Result<()> {
    use devices::sampled::Poll;
    // Allow for the vendor timeout plus publication, without waiting in the blocking pool.
    let deadline =
        tokio::time::Instant::now() + devices::sampled::INTERVAL + Duration::from_secs(2);
    let plan = loop {
        let requested = wake.clone();
        match tokio::task::spawn_blocking(move || devices::sampled::plan(requested.as_deref()))
            .await??
        {
            Poll::Ready(plan) => break plan,
            Poll::InFlight if wake.is_some() && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            _ => return Ok(()),
        }
    };
    // One vendor fetch per active provider, not per device or per window.
    let mut config = config.as_ref().clone();
    config.providers.retain(|p| plan.providers.contains(&p.id));
    config.default_openai_provider = config
        .default_openai_provider
        .take()
        .filter(|p| plan.providers.contains(&p.id));
    let rows = match tokio::time::timeout(devices::sampled::INTERVAL, read(Arc::new(config))).await
    {
        Ok(Ok(rows)) => rows,
        _ => {
            tracing::warn!("provider quota unavailable; pausing affected budgets");
            Vec::new()
        }
    };
    tokio::task::spawn_blocking(move || plan.finish(&rows)).await?
}

async fn refresh_budgets(
    config: &Arc<GatewayConfig>,
    read: QuotaReader,
    access: devices::Access,
) -> Result<devices::Access, GatewayError> {
    let now = chrono::Utc::now().timestamp();
    let sampled = access.meters.iter().any(|m| {
        m.sample
            .as_ref()
            .is_some_and(|s| s.unavailable(now) || m.reset_at <= now)
    });
    let expired = access
        .meters
        .iter()
        .any(|m| m.sample.is_none() && m.reset_at <= now);
    if !sampled && !expired {
        return Ok(access);
    }
    if sampled {
        sample_windows(config, read, Some(access.id.clone())).await?;
    }
    let rows = if expired {
        match read(config.clone()).await {
            Ok(rows) => rows,
            Err(_) => {
                tracing::warn!("official Mixin quota window could not be renewed");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    tokio::task::spawn_blocking(move || devices::refresh_official(&access.id, &rows))
        .await
        .map_err(anyhow::Error::from)?
        .map_err(Into::into)
}

struct RemoteState {
    read: QuotaReader,
    snapshot: Mutex<Arc<OnceCell<(Instant, Bytes)>>>,
    generation: uuid::Uuid,
    started: Instant,
}

impl RemoteState {
    fn revision(&self, scope: &str) -> String {
        // A router swap invalidates immediately. The time bucket also
        // catches external price/capability changes without a config edit.
        format!(
            "W/\"{}-{}-{}\"",
            self.generation,
            scope,
            self.started.elapsed().as_secs()
                / crate::provider::PROVIDER_MODEL_REFRESH_INTERVAL.as_secs()
        )
    }
}

// Decode before routing, then acknowledge only after a successful dispatch
// and durable write. Never retry upstream work on a storage failure.
struct PendingHistory {
    owner: String,
    snapshot: Option<codec::Snapshot>,
    tunnel: bool,
    compressed_reply: bool,
    stamp: codec::Stamp,
}

impl PendingHistory {
    async fn prepare(
        request: &mut Request,
        owner: &str,
        restricted: bool,
    ) -> Result<Self, StatusCode> {
        let tunnel = request.extensions().get::<codec::Tunnel>().is_some();
        let compressed_reply = request
            .headers_mut()
            .remove(codec::RESPONSE)
            .is_some_and(|v| v == "zstd");
        let revision = request
            .extensions()
            .get::<Arc<RemoteState>>()
            .and_then(|remote| {
                remote
                    .revision(if restricted { owner } else { "" })
                    .parse()
                    .ok()
            });
        let device = owner.to_owned();
        let snapshot = codec::decode(
            request,
            owner,
            super::request_body::MEMORY_REQUEST_BYTES,
            move |scope, id| devices::history::get(&device, scope, id),
        )
        .await?;
        if request.uri().path().ends_with("/responses") {
            // An oversized body is still bound to this grant. It must not
            // fall through to native account-wide response ID resolution.
            let anchor = snapshot
                .as_ref()
                .map(|snapshot| super::continuation::Anchor {
                    owner: owner.to_owned(),
                    scope: snapshot.scope.clone(),
                    request_id: Some(String::from_utf8_lossy(snapshot.id.as_bytes()).into_owned()),
                });
            request.extensions_mut().insert(anchor);
        }
        Ok(Self {
            owner: owner.to_owned(),
            snapshot,
            tunnel,
            compressed_reply,
            stamp: codec::Stamp {
                revision,
                ..Default::default()
            },
        })
    }

    async fn finish(mut self, mut response: Response) -> Response {
        if response.status().is_success()
            && let Some(snapshot) = self.snapshot
        {
            let owner = self.owner;
            let result = tokio::task::spawn_blocking(move || {
                devices::history::put(
                    &owner,
                    &snapshot.scope,
                    snapshot.id.to_str()?,
                    &snapshot.bytes,
                )?;
                Ok::<_, anyhow::Error>(snapshot.id)
            })
            .await;
            match result {
                Ok(Ok(id)) => self.stamp.ack = Some(id),
                Ok(Err(error)) => tracing::warn!(%error, "sharing history not acknowledged"),
                Err(error) => tracing::error!(%error, "sharing history writer stopped"),
            }
        }
        response.extensions_mut().insert(self.stamp);
        if self.tunnel {
            response
        } else if self.compressed_reply && response.status().is_success() {
            codec::wrap(response, true)
        } else {
            codec::stamp(response)
        }
    }
}

fn history_error(request: &Request, status: StatusCode) -> Response {
    let mut response = status.into_response();
    if status == StatusCode::PRECONDITION_REQUIRED {
        response.extensions_mut().insert(codec::Stamp {
            missed: true,
            ..Default::default()
        });
        if request.extensions().get::<codec::Tunnel>().is_none() {
            return codec::stamp(response);
        }
    }
    response
}
pub(super) fn routes(read: QuotaReader, state: &AppState) -> Router<AppState> {
    let devices = Router::new()
        .route("/v1/models", get(models))
        .route("/v1/usage", get(super::routes::token_usage))
        .route("/v1/usage/daily", get(super::routes::token_usage_daily))
        .route("/v1/usage/series", get(super::routes::token_usage_series))
        .route("/v1/quotas", get(quotas))
        .route("/v1/responses", post(super::responses_http::responses))
        .route("/v1/responses/compact", post(super::compact::compact))
        .route("/v1/messages", post(super::messages_http::messages))
        .route("/v1/chat/completions", post(super::chat_http::chat))
        .route_layer(from_fn_with_state(
            (state.clone(), RemoteApi::Exclusive(read)),
            authorize,
        ))
        .layer(Extension(Arc::new(RemoteState {
            read,
            snapshot: Mutex::default(),
            generation: uuid::Uuid::new_v4(),
            started: Instant::now(),
        })))
        .route("/v1/pair", post(pair));
    Router::new().nest(crate::provider::remote::MOUNT, devices)
}

async fn pair(
    headers: HeaderMap,
    share: Option<Extension<super::relay::ShareRoute>>,
) -> Result<impl IntoResponse, GatewayError> {
    let ticket = bearer_token(&headers)
        .filter(|ticket| ticket.len() == crate::provider::remote::TICKET_LENGTH)
        .ok_or(GatewayError::Unauthorized)?
        .to_owned();
    let (id, key) = tokio::task::spawn_blocking(move || {
        devices::pair(&ticket, share.as_ref().map(|s| s.0.0.as_str()))
    })
    .await
    .map_err(anyhow::Error::from)??
    .ok_or(GatewayError::Unauthorized)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"version": 1, "device_id": id, "key": key})),
    ))
}

pub(super) async fn authorize(
    State((state, api)): State<(AppState, RemoteApi)>,
    mut request: Request,
    next: Next,
) -> Result<Response, GatewayError> {
    let paired = matches!(api, RemoteApi::Exclusive(_));
    if !paired {
        // Regular credentials keep the existing gateway authentication and
        // routes. A limited key must not use local trust to reach another API.
        if !bearer_token(request.headers())
            .is_some_and(|key| key.starts_with(crate::gateway_access::SCOPED_KEY_PREFIX))
        {
            // Only a recognized saved key gets storage. In particular,
            // anonymous LAN and managed local clients never share a ledger.
            // Embedded routers have their own authentication and archives.
            // They must never consult the installation's sharing database.
            let websocket = request.method() == axum::http::Method::GET
                && request.uri().path() == "/v1/responses";
            let inference = request.method() == axum::http::Method::POST
                && matches!(
                    request.uri().path(),
                    "/v1/responses"
                        | "/v1/responses/compact"
                        | "/v1/messages"
                        | "/v1/chat/completions"
                );
            if matches!(api, RemoteApi::Shared(_))
                && (inference || websocket)
                && let Some(key) = bearer_token(request.headers())
                && state.config.gateway_key_identity(key).is_some()
            {
                let key = key.to_owned();
                let owner = tokio::task::spawn_blocking(move || devices::history::key_owner(&key))
                    .await
                    .map_err(anyhow::Error::from)??;
                if websocket {
                    let scope =
                        codec::dictionary_scope(&owner, request.uri().path(), request.headers());
                    request
                        .extensions_mut()
                        .insert(super::continuation::Anchor {
                            owner,
                            scope,
                            request_id: None,
                        });
                    return Ok(next.run(request).await);
                }
                let history = match PendingHistory::prepare(&mut request, &owner, false).await {
                    Ok(history) => history,
                    Err(status) => return Ok(history_error(&request, status)),
                };
                return Ok(history.finish(next.run(request).await).await);
            }
            return Ok(next.run(request).await);
        }
        let path = request.uri().path();
        let permitted = match *request.method() {
            axum::http::Method::GET => {
                matches!(path, "/v1" | "/v1/models") || path.starts_with("/v1/models/")
            }
            axum::http::Method::POST => matches!(
                path,
                "/v1/responses" | "/v1/responses/compact" | "/v1/messages" | "/v1/chat/completions"
            ),
            _ => false,
        };
        if !permitted {
            return Err(GatewayError::Forbidden(
                "unsupported operation for a limited access key".into(),
            ));
        }
    }
    let key = bearer_token(request.headers())
        .filter(|key| {
            key.starts_with("sk-") && key.len() <= crate::provider::remote::MAX_DEVICE_KEY_BYTES
        })
        .ok_or(GatewayError::Unauthorized)?
        .to_owned();
    let share = request
        .extensions()
        .get::<super::relay::ShareRoute>()
        .cloned();
    let mut access = tokio::task::spawn_blocking(move || {
        devices::authenticate(&key, share.as_ref().map(|s| s.0.as_str()))
    })
    .await
    .map_err(anyhow::Error::from)??
    .ok_or(GatewayError::Unauthorized)?;
    let permit = if request.method() == axum::http::Method::POST
        && let Some(max) = access.limits.max_concurrent
    {
        let Some(permit) = state.activity.try_device(&access.id, max) else {
            return Ok((
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{
                    "code":"concurrency_limit","message":"concurrent request limit reached"
                }})),
            )
                .into_response());
        };
        Some(permit)
    } else {
        None
    };
    if (request.method() == axum::http::Method::POST || request.uri().path().ends_with("/quotas"))
        && let RemoteApi::Shared(read) | RemoteApi::Exclusive(read) = api
    {
        access = refresh_budgets(&state.config, read, access).await?;
    }
    let device = access.id.clone();
    let history =
        match PendingHistory::prepare(&mut request, &device, !access.limits.unrestricted()).await {
            Ok(history) => history,
            Err(status) => return Ok(history_error(&request, status)),
        };
    if !access.limits.unrestricted() {
        request.extensions_mut().insert(Arc::new(access));
    }
    // Never pass the device credential, local-trust markers, vendor overrides
    // or workspace paths through to the native inference handlers.
    let headers = request.headers_mut();
    let mut incoming = std::mem::take(headers);
    // A peer's UA is a usage hint only. Classify it in isolation, before the
    // native handlers can forward the raw device fingerprint to a provider.
    let usage_agent = incoming.remove(header::USER_AGENT).map(|ua| {
        state
            .gateway
            .usage_agent(&HeaderMap::from_iter([(header::USER_AGENT, ua)]))
    });
    for name in [
        "accept",
        "content-type",
        "anthropic-version",
        "anthropic-beta",
        "openai-beta",
        "if-none-match",
        crate::provider::remote::ROUTE_HEADER,
    ] {
        if let Some(value) = incoming.get(name) {
            headers.insert(name, value.clone());
        }
    }
    let scope = uuid::Uuid::parse_str(&device).map_err(|_| GatewayError::Unauthorized)?;
    for name in [
        "thread-id",
        crate::provider::SESSION_HEADER,
        crate::provider::SESSION_HEADER_ALIAS,
        "x-session-id",
        "x-codex-parent-thread-id",
        crate::provider::OPENCODE_SESSION_HEADER,
    ] {
        if let Some(value) = incoming.get(name).filter(|v| !v.is_empty())
            && let Ok(scoped) = uuid::Uuid::new_v5(&scope, value.as_bytes())
                .to_string()
                .parse()
        {
            headers.insert(name, scoped);
        }
    }
    headers.insert(
        DEVICE_HEADER,
        device.parse().map_err(|_| GatewayError::Unauthorized)?,
    );
    request.extensions_mut().insert(GrantOwner {
        id: device,
        usage_agent,
    });
    let mut response = history.finish(next.run(request).await).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    if let Some(permit) = permit {
        // The handler returns before the first SSE delta. Own the permit in
        // the body until completion or disconnect, including an unpolled body.
        let (parts, body) = response.into_parts();
        let stream = async_stream::stream! {
            let _permit = permit;
            let mut stream = body.into_data_stream();
            while let Some(item) = stream.next().await {
                yield item;
            }
        };
        return Ok(Response::from_parts(parts, Body::from_stream(stream)));
    }
    Ok(response)
}

// Use the same publication rule for discovery and admission. Local convenience
// aliases (notably automatic review) can otherwise select a hidden account.
pub(super) fn published(state: &AppState, model: &str) -> bool {
    let limits = state.gateway.access.as_ref().map(|a| &a.limits);
    if limits.is_some_and(|policy| !policy.allows(model)) {
        return false;
    }
    let Some(id) = model.strip_prefix(crate::config::FUSION_MODEL_PREFIX) else {
        return state.providers.resolve(model).is_some_and(|target| {
            target.catalog_slug == model && !target.provider.definition().is_remote_mixin()
        });
    };
    let local = |member: &str| {
        if let Some(policy) = limits.filter(|p| p.models.is_some()) {
            return state
                .gateway
                .resolve_model_reference(member)
                .is_ok_and(|route| {
                    let ResolvedModelRoute::Provider {
                        provider_id,
                        upstream_model_id,
                        ..
                    } = route
                    else {
                        return false;
                    };
                    let id = crate::provider::catalog_model_slug(&upstream_model_id, &provider_id);
                    policy.allows(&id)
                        && state
                            .providers
                            .resolve(&id)
                            .is_some_and(|r| !r.provider.definition().is_remote_mixin())
                });
        }
        !state
            .providers
            .resolve_known(member)
            .is_some_and(|target| target.provider.definition().is_remote_mixin())
    };
    if let Some(route) = state
        .config
        .failover_routes
        .iter()
        .find(|r| r.id.as_deref() == Some(id))
    {
        return local(&route.source) && route.fallbacks.iter().all(|m| local(m));
    }
    state
        .config
        .fusion_profiles
        .iter()
        .find(|profile| profile.id == id)
        .is_some_and(|profile| profile.referenced_models().into_iter().all(local))
}

pub(super) fn check_model(
    state: &AppState,
    headers: &HeaderMap,
    model: &str,
) -> Result<(), GatewayError> {
    if headers.contains_key(DEVICE_HEADER) && !published(state, model) {
        return Err(GatewayError::Forbidden(
            "model is not published by this Mixin gateway".to_owned(),
        ));
    }
    Ok(())
}

/// Remote views contain only numeric aggregates for currently published
/// models. The server's per-turn rows, session labels and errors stay local.
pub(super) fn published_usage(state: &AppState, provider: &str, model: &str) -> bool {
    // A legacy "official" row has no evidence of which instance paid.
    // It remains local and is never attributed to the current primary.
    if provider == "official" {
        return false;
    }
    let owner = provider;
    let slug = crate::provider::catalog_model_slug(model, owner);
    state
        .gateway
        .access
        .as_ref()
        .is_none_or(|access| access.limits.allows(&slug))
        && state.providers.resolve(&slug).is_some_and(|target| {
            target.catalog_slug == slug
                && !target.provider.definition().is_remote_mixin()
                && target.provider.id() == owner
                && target.upstream_model_id == model
        })
}

async fn models(
    state: AppState,
    headers: HeaderMap,
    Extension(remote): Extension<Arc<RemoteState>>,
) -> Result<Response, GatewayError> {
    let tag = remote.revision(state.gateway.access.as_ref().map_or("", |a| a.id.as_str()));
    if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|known| known == tag.as_str())
    {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, tag)]).into_response());
    }
    let mut models = state.model_directory().await?;
    models.retain(|entry| published(&state, &entry.model.id));
    for entry in &mut models {
        let model = &mut entry.model;
        model.api_path = None;
        model.protocol = None;
        model.capability_probe_error = None;
    }
    // Publish the provider identity separately: model names can contain
    // slashes and hyphens and cannot safely be split back into their owner.
    let providers = state
        .providers
        .providers()
        .iter()
        .filter(|p| p.definition().enabled && !p.definition().is_remote_mixin())
        .filter(|p| {
            state.gateway.access.is_none()
                || models
                    .iter()
                    .any(|m| m.model.owned_by.as_deref() == Some(p.id()))
        })
        .map(|p| {
            json!({
                "id": p.id(), "display_name": p.display_name(),
                "readiness": p.definition().readiness().status,
                "models_refreshed_at_ms": p.definition().models_refreshed_at_ms,
            })
        })
        .collect::<Vec<_>>();
    // Policy is always enforced by this gateway. Older receivers can still
    // read the model allowlist without parsing a new budget source enum.
    let mut limits = state.gateway.access.as_ref().map(|a| a.limits.clone());
    let sampled = limits
        .as_mut()
        .map(|policy| {
            policy
                .budgets
                .extract_if(.., |rule| {
                    rule.source == crate::gateway_access::BudgetSource::Sampled
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok((
        [(header::ETAG, tag)],
        Json(
            json!({"object": "list", "data": models, "providers": providers,
        "mixin_version": env!("CARGO_PKG_VERSION"),
        "limits": limits, "sampled_budgets":sampled}),
        ),
    )
        .into_response())
}

async fn quotas(
    state: AppState,
    Extension(cache): Extension<Arc<RemoteState>>,
) -> Result<impl IntoResponse, GatewayError> {
    // Concurrent menu bars share a single vendor refresh. A gateway reload
    // drops this cache, including any windows for removed providers.
    const QUOTA_TTL: Duration = Duration::from_secs(30);
    let slot = {
        let mut snapshot = cache
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if snapshot
            .get()
            .is_some_and(|(at, _)| at.elapsed() >= QUOTA_TTL)
        {
            *snapshot = Arc::default();
        }
        Arc::clone(&snapshot)
    };
    let (_, bytes) = slot
        .get_or_try_init(|| async {
            let rows = (cache.read)(state.config.clone()).await?;
            Ok::<_, anyhow::Error>((Instant::now(), Bytes::from(serde_json::to_vec(&rows)?)))
        })
        .await?;
    let body = match &state.gateway.access {
        None => bytes.clone(),
        Some(access) => {
            let mut rows: Vec<Value> = serde_json::from_slice(bytes)?;
            rows.retain(|row| {
                row["provider_id"].as_str().is_some_and(|id| {
                    state
                        .providers
                        .routable_models()
                        .any(|m| m.provider.id() == id && published(&state, m.catalog_slug))
                        && !access.meters.iter().any(|meter| meter.matches(id))
                })
            });
            for row in &mut rows {
                if let Some(row) = row.as_object_mut() {
                    row.remove("sessions");
                }
            }
            for meter in &access.meters {
                let (id, display) = if let Some(id) = meter.provider_id.as_deref() {
                    let Some(provider) = state.providers.provider(id) else {
                        continue;
                    };
                    if !state
                        .providers
                        .routable_models()
                        .any(|m| m.provider.id() == id && published(&state, m.catalog_slug))
                    {
                        continue;
                    }
                    (id, provider.display_name())
                } else {
                    ("mixin", "Mixin")
                };
                let reset = chrono::DateTime::from_timestamp(meter.reset_at, 0)
                    .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
                let expired = meter.reset_at <= chrono::Utc::now().timestamp();
                let error = if meter
                    .sample
                    .as_ref()
                    .is_some_and(|s| s.unavailable(chrono::Utc::now().timestamp()))
                {
                    Some("waiting for a reliable quota observation")
                } else if meter.uncertain {
                    Some("incomplete token receipt")
                } else {
                    expired.then_some("waiting for a fresh provider quota window")
                };
                rows.push(json!({
                    "provider_id":id, "provider_display_name":display, "quota_id":"access_budget",
                    "label":if meter.sample.is_some(){"Estimated share"}else{"Assigned budget"}, "unit":meter.unit, "currency":meter.unit, "source":meter.source,
                    "limit":meter.amount(meter.limit), "used":meter.amount(meter.used), "remaining":error.is_none().then(|| meter.amount(meter.limit.saturating_sub(meter.used))), "reset_at":reset,
                    "error":error,
                    "fetched_at":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                }));
            }
            Bytes::from(serde_json::to_vec(&rows)?)
        }
    };
    Ok(([(header::CONTENT_TYPE, "application/json")], body))
}
