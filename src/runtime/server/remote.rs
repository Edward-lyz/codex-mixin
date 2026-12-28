//! Only this subtree is meant for publication behind a VPS HTTPS proxy.
//! Device authentication is mandatory even if the proxy has a local IP.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Extension, Request};
use axum::middleware::{Next, from_fn};
use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use super::*;
use crate::config::devices;
use crate::gateway_access::bearer_token;

pub(super) use crate::gateway_access::DEVICE_HEADER;

/// Read sanitized quota windows for the immutable serving generation.
pub type QuotaReader = fn(Arc<GatewayConfig>) -> BoxFuture<'static, anyhow::Result<Vec<Value>>>;

/// An exclusive listener never mounts regular LAN or management endpoints.
#[derive(Clone, Copy)]
pub enum RemoteApi {
    Disabled,
    Shared(QuotaReader),
    Exclusive(QuotaReader),
}

struct RemoteState {
    read: QuotaReader,
    snapshot: Mutex<Arc<OnceCell<(Instant, Bytes)>>>,
    generation: uuid::Uuid,
    started: Instant,
}

pub(super) fn routes(read: QuotaReader) -> Router<AppState> {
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
        .route_layer(from_fn(authorize))
        .layer(Extension(Arc::new(RemoteState {
            read,
            snapshot: Mutex::default(),
            generation: uuid::Uuid::new_v4(),
            started: Instant::now(),
        })))
        .route("/v1/pair", post(pair));
    Router::new().nest(crate::provider::remote::MOUNT, devices)
}

async fn pair(headers: HeaderMap) -> Result<impl IntoResponse, GatewayError> {
    let ticket = bearer_token(&headers)
        .filter(|ticket| ticket.len() == crate::provider::remote::TICKET_LENGTH)
        .ok_or(GatewayError::Unauthorized)?
        .to_owned();
    let (id, key) = tokio::task::spawn_blocking(move || devices::pair(&ticket))
        .await
        .map_err(anyhow::Error::from)??
        .ok_or(GatewayError::Unauthorized)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"version": 1, "device_id": id, "key": key})),
    ))
}

async fn authorize(mut request: Request, next: Next) -> Result<Response, GatewayError> {
    let key = bearer_token(request.headers())
        .filter(|key| {
            key.starts_with("sk-") && key.len() <= crate::provider::remote::MAX_DEVICE_KEY_BYTES
        })
        .ok_or(GatewayError::Unauthorized)?
        .to_owned();
    let device = tokio::task::spawn_blocking(move || devices::authenticate(&key))
        .await
        .map_err(anyhow::Error::from)??
        .ok_or(GatewayError::Unauthorized)?;
    // Never pass the device credential, local-trust markers, vendor overrides
    // or workspace paths through to the native inference handlers.
    let headers = request.headers_mut();
    let incoming = std::mem::take(headers);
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
        "session-id",
        "session_id",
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
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

// Use the same publication rule for discovery and admission. Local convenience
// aliases (notably automatic review) can otherwise select a hidden account.
fn published(state: &AppState, model: &str) -> bool {
    let Some(id) = model.strip_prefix(crate::config::FUSION_MODEL_PREFIX) else {
        return state.providers.resolve(model).is_some_and(|target| {
            target.catalog_slug == model && !target.provider.definition().is_remote_mixin()
        });
    };
    let local = |member: &str| {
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
    let owner = if provider == "official" {
        let Some(default) = state.config.default_openai_provider() else {
            return false;
        };
        default.id.as_str()
    } else {
        provider
    };
    let slug = crate::provider::catalog_model_slug(model, owner);
    state.providers.resolve(&slug).is_some_and(|target| {
        target.catalog_slug == slug
            && !target.provider.definition().is_remote_mixin()
            && target.provider.id() == owner
            && target.upstream_model_id == model
    })
}

pub(super) fn published_row(state: &AppState, row: &mut ProviderTokenUsage) -> bool {
    if row.provider_id == "official"
        && let Some(default) = state.config.default_openai_provider()
    {
        row.provider_id.clone_from(&default.id);
    }
    published_usage(state, &row.provider_id, &row.model_id)
}

async fn models(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(remote): Extension<Arc<RemoteState>>,
) -> Result<Response, GatewayError> {
    // A live config swap replaces the entire router. Periodically re-read
    // external price/capability caches even when the config has not changed.
    let tag = format!(
        "W/\"{}-{}\"",
        remote.generation,
        remote.started.elapsed().as_secs()
            / crate::provider::PROVIDER_MODEL_REFRESH_INTERVAL.as_secs()
    );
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
        .map(|p| {
            json!({
                "id": p.id(), "display_name": p.display_name(),
                "readiness": p.definition().readiness().status,
                "models_refreshed_at_ms": p.definition().models_refreshed_at_ms,
            })
        })
        .collect::<Vec<_>>();
    Ok((
        [(header::ETAG, tag)],
        Json(
            json!({"object": "list", "data": models, "providers": providers,
        "mixin_version": env!("CARGO_PKG_VERSION")}),
        ),
    )
        .into_response())
}

async fn quotas(
    State(state): State<AppState>,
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
            let rows = (cache.read)(state.config).await?;
            Ok::<_, anyhow::Error>((Instant::now(), Bytes::from(serde_json::to_vec(&rows)?)))
        })
        .await?;
    Ok(([(header::CONTENT_TYPE, "application/json")], bytes.clone()))
}
