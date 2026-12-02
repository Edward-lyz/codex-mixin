use super::auth::check_gateway_auth;
use super::compact::compact;
use super::images::{image_edits, image_generations};
use super::realtime::{live_sideband_ws, live_ws, realtime_call, realtime_ws};
use super::responses_http::responses;
use super::responses_ws::responses_ws;
use super::*;
use axum::extract::Query;
use serde::Deserialize;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServeExit {
    Shutdown,
    Reload,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        // Empryo probes its configured base URL before fetching /models.
        .route("/v1", get(models))
        .route("/v1/models", get(models_with_format))
        .route("/muse-code/models", get(muse_models))
        .route("/v1beta/models", get(super::gemini::models))
        .route(
            "/v1beta/models/{*model_action}",
            post(super::gemini::generate),
        )
        .route("/v1/codex-model-catalog", get(codex_model_catalog))
        .route(
            "/v1/model-benchmarks",
            get(model_benchmarks).post(start_model_benchmarks),
        )
        .route("/v1/usage", get(token_usage))
        .route("/v1/usage/turns", get(token_usage_turns))
        .route("/v1/usage/daily", get(token_usage_daily))
        .route("/v1/usage/series", get(token_usage_series))
        .route("/v1/responses", get(responses_ws).post(responses))
        .route("/v1/responses/compact", post(compact))
        .route("/v1/messages", post(super::messages_http::messages))
        .route("/v1/chat/completions", post(super::chat_http::chat))
        .route(
            "/claude-desktop/v1/messages",
            post(super::claude_desktop::messages),
        )
        .route(
            "/claude-desktop/v1/models",
            get(super::claude_desktop::models),
        )
        .route(
            "/claude-desktop/v1/models/{model}",
            get(super::claude_desktop::model),
        )
        .route("/v1/realtime", get(realtime_ws))
        .route("/v1/realtime/calls", post(realtime_call))
        .route("/v1/live", get(live_ws).post(realtime_call))
        .route("/v1/live/{call_id}", get(live_sideband_ws))
        .route("/v1/images/generations", post(image_generations))
        .route("/v1/images/edits", post(image_edits))
        .layer(RequestDecompressionLayer::new())
        .layer(CompressionLayer::new().quality(tower_http::CompressionLevel::Fastest))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state.activity),
            super::activity::track_requests,
        ))
        .layer(axum::middleware::from_fn(super::auth::mark_loopback_peer))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state.config),
            super::cors::cors,
        ))
        .with_state(state)
}

pub async fn serve(config: GatewayConfig) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    let (_reload_sender, reload_receiver) = tokio::sync::watch::channel(0_u64);
    serve_on_listener(config, listener, reload_receiver)
        .await
        .map(|_| ())
}

pub async fn serve_on_listener(
    mut config: GatewayConfig,
    listener: tokio::net::TcpListener,
    mut reload: tokio::sync::watch::Receiver<u64>,
) -> anyhow::Result<ServeExit> {
    let bind = listener.local_addr()?;
    config.bind = bind;
    let state = AppState::new(config)?;
    let (maintenance_shutdown, mut maintenance_stopped) = tokio::sync::watch::channel(false);
    let maintenance_task = state.gateway.context_engine().map(|engine| {
        tokio::spawn(async move {
            let mut delay = std::time::Duration::ZERO;
            loop {
                tokio::select! {
                    _ = maintenance_stopped.changed() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
                let engine = Arc::clone(&engine);
                delay = std::time::Duration::from_secs(300);
                match tokio::task::spawn_blocking(move || engine.maintain_archive()).await {
                    Ok(Ok(true)) => delay = std::time::Duration::from_secs(5),
                    Ok(Ok(false)) => {}
                    Ok(Err(error)) => tracing::warn!(error = %format!("{error:#}"), "context maintenance deferred"),
                    Err(error) => tracing::warn!(%error, "context maintenance task failed"),
                }
            }
        })
    });
    let auth_warmup_state = state.clone();
    let auth_warmup_task = tokio::spawn(async move {
        if let Err(error) = auth_warmup_state
            .upstream
            .prewarm_providers(&auth_warmup_state.providers)
            .await
        {
            tracing::warn!(
                error = %format!("{error:#}"),
                "managed provider auth warmup failed"
            );
        }
    });
    let probe_state = state.clone();
    let probe_task = state.config.enable_web_search_tool.then(|| {
        tokio::spawn(async move {
            match probe_state.fetch_models().await {
                Ok(mut models) => {
                    if let Err(error) = probe_state
                        .probe_web_search_capabilities(&mut models, false)
                        .await
                    {
                        tracing::warn!(
                            error = %format!("{error:#}"),
                            "web search capability discovery failed"
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        "failed to load models for web search discovery"
                    );
                }
            }
        })
    });
    let mut shutdown = crate::platform::ShutdownSignal::install()?;
    let reload_requested = Arc::new(AtomicBool::new(false));
    let shutdown_reload_requested = Arc::clone(&reload_requested);
    tracing::info!(%bind, "codex-mixin listening");
    let result = axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        tokio::select! {
            () = shutdown.recv() => {}
            result = reload.changed() => {
                if result.is_ok() {
                    shutdown_reload_requested.store(true, Ordering::Release);
                }
            }
        }
    })
    .await;
    let _ = maintenance_shutdown.send(true);
    if let Some(task) = maintenance_task {
        // A running SQLite operation must finish before its session lock drops.
        if let Err(error) = task.await {
            tracing::warn!(%error, "join context maintenance task");
        }
    }
    if let Some(probe_task) = probe_task {
        probe_task.abort();
    }
    auth_warmup_task.abort();
    result?;
    Ok(if reload_requested.load(Ordering::Acquire) {
        ServeExit::Reload
    } else {
        ServeExit::Shutdown
    })
}

async fn healthz(State(state): State<AppState>) -> impl IntoResponse {
    let mut healthy = 0;
    let mut degraded = 0;
    for provider in state.providers.providers() {
        if provider.definition().is_default_account_binding()
            && crate::catalog::official_models::default_account_ready(&state.config)
        {
            healthy += 1;
            continue;
        }
        match provider.definition().readiness().status {
            crate::provider::ProviderReadinessStatus::Healthy => healthy += 1,
            crate::provider::ProviderReadinessStatus::Degraded => degraded += 1,
            crate::provider::ProviderReadinessStatus::Disabled => {}
        }
    }
    let provider_readiness = if degraded > 0 {
        "degraded"
    } else if healthy > 0 {
        "healthy"
    } else {
        "disabled"
    };
    Json(json!({
        "ok": true,
        "activity": state.activity.snapshot(),
        "provider_readiness": provider_readiness,
    }))
}

async fn models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let models = state.fetch_models().await?;
    Ok(Json(json!({"object":"list","data":models})).into_response())
}

#[derive(Deserialize)]
struct ModelsQuery {
    format: Option<String>,
}

async fn models_with_format(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<ModelsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, GatewayError> {
    if query.is_ok_and(|Query(query)| query.format.as_deref() == Some("antigravity")) {
        check_gateway_auth(&state, &headers).await?;
        return Ok(Json(json!({"list":state.catalog.antigravity_models().await?})).into_response());
    }
    models(State(state), headers).await
}
async fn muse_models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let data: Vec<_> = state
        .fetch_models()
        .await?
        .into_iter()
        .map(|model| {
            let context = model.context_window.filter(|n| *n > 0).unwrap_or(128_000);
            let output = model
                .max_output_tokens
                .filter(|n| *n > 0)
                .unwrap_or(32_000)
                .min(context);
            let images = model.supports_image == Some(true);
            let inputs = if images {
                vec!["text", "image"]
            } else {
                vec!["text"]
            };
            let name = model.display_name.as_deref().unwrap_or(&model.id);
            json!({"id":model.id,"object":"model","created":0,"owned_by":model.owned_by,
            "metadata":{"muse-code":{"name":name,"family":model.owned_by,"is_hidden":false,
                "attachment":images,"reasoning":model.supports_thinking == Some(true),
                "temperature":false,"tool_call":model.supports_function_tools != Some(false),
                "modalities":{"input":inputs,"output":["text"]},"options":{"include":[]},
                "variants":{},"description":format!("{name} via Codex Mixin"),
                "limit":{"context":context,"output":output}}}})
        })
        .collect();
    Ok(Json(json!({"object":"list","data":data})).into_response())
}

async fn codex_model_catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let body = state.catalog.catalog_response().await?;
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .map_err(|error| GatewayError::Other(error.into()))
}

async fn model_benchmarks(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let snapshot = state.benchmarks.snapshot().map_err(GatewayError::Other)?;
    Ok(Json(BenchmarkSnapshotResponse { snapshot }).into_response())
}

async fn start_model_benchmarks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<StartBenchmarkRequest>,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let timeout = std::time::Duration::from_secs(request.timeout_seconds);
    if timeout.is_zero() || timeout > std::time::Duration::from_secs(300) {
        return Err(GatewayError::BadRequest(
            "model benchmark timeout must be between 1 and 300 seconds".to_owned(),
        ));
    }
    let targets = crate::benchmark::resolve_targets(
        &state.config,
        &state.providers,
        &request.providers,
        &request.models,
    )
    .await?;
    let snapshot = state
        .benchmarks
        .start(
            targets,
            timeout,
            request.target_output_tokens,
            std::sync::Arc::clone(&state.gateway),
        )
        .map_err(|error| GatewayError::BadRequest(error.to_string()))?;
    Ok((
        StatusCode::ACCEPTED,
        Json(BenchmarkSnapshotResponse {
            snapshot: Some(snapshot),
        }),
    )
        .into_response())
}

async fn token_usage(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TokenUsageQuery>,
) -> Result<Json<Vec<ProviderTokenUsage>>, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let usage = match query.days {
        Some(days) if (1..=3_650).contains(&days) => {
            state.cache_shapes.usage_snapshot_for_days(days)?
        }
        Some(_) => {
            return Err(GatewayError::BadRequest(
                "usage days must be between 1 and 3650".to_owned(),
            ));
        }
        None => state.cache_shapes.usage_snapshot(),
    };
    Ok(Json(usage))
}

#[derive(Deserialize)]
struct TokenUsageQuery {
    days: Option<u64>,
}

/// Days charted when the caller does not pick a range.
const DEFAULT_DAILY_DAYS: u64 = 30;

async fn token_usage_daily(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TokenUsageQuery>,
) -> Result<Json<Vec<crate::gateway::DailyTokenUsage>>, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let days = query.days.unwrap_or(DEFAULT_DAILY_DAYS);
    if !(1..=3_650).contains(&days) {
        return Err(GatewayError::BadRequest(
            "usage days must be between 1 and 3650".to_owned(),
        ));
    }
    Ok(Json(state.cache_shapes.usage_daily(days)?))
}

/// Default and maximum page size for the per-turn ledger.
const DEFAULT_TURN_LIMIT: usize = 200;

#[derive(Deserialize)]
struct TurnUsageQuery {
    days: Option<u64>,
    since_ms: Option<u64>,
    until_ms: Option<u64>,
    provider: Option<String>,
    limit: Option<usize>,
}

async fn token_usage_turns(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TurnUsageQuery>,
) -> Result<Json<Vec<crate::usage::TurnUsage>>, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let limit = query.limit.unwrap_or(DEFAULT_TURN_LIMIT);
    if limit == 0 || limit > crate::usage::MAX_TURN_PAGE {
        return Err(GatewayError::BadRequest(format!(
            "usage turn limit must be between 1 and {}",
            crate::usage::MAX_TURN_PAGE
        )));
    }
    let since_ms = match query.days {
        // An explicit window, such as one chart bar, wins over the day range.
        _ if query.since_ms.is_some() => query.since_ms,
        // Start at the first UTC day the daily series includes, so the reply
        // table and the daily totals on one page cover the same interval.
        Some(days) if (1..=3_650).contains(&days) => Some(crate::usage::first_day_start_ms(days)),
        Some(_) => {
            return Err(GatewayError::BadRequest(
                "usage days must be between 1 and 3650".to_owned(),
            ));
        }
        None => None,
    };
    let turns = tokio::task::spawn_blocking(move || {
        state.cache_shapes.usage_turns(&crate::usage::TurnQuery {
            since_ms,
            until_ms: query.until_ms,
            provider_id: query.provider,
            limit,
        })
    })
    .await
    .map_err(|error| GatewayError::Other(error.into()))?;
    Ok(Json(turns))
}

#[derive(Deserialize)]
struct SeriesUsageQuery {
    window: Option<String>,
    provider: Option<String>,
    #[serde(default)]
    by_provider: bool,
}

async fn token_usage_series(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SeriesUsageQuery>,
) -> Result<Json<Vec<crate::usage::UsageSeriesBucket>>, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let window_raw = query.window.as_deref().unwrap_or("1h");
    let window = crate::usage::UsageSeriesWindow::parse(window_raw).ok_or_else(|| {
        GatewayError::BadRequest(format!(
            "unsupported usage series window `{window_raw}` (expected 10m, 1h, 24h, 7d, 30d, or 90d)"
        ))
    })?;
    let provider = query.provider;
    let by_provider = query.by_provider;
    let buckets = tokio::task::spawn_blocking(move || {
        state
            .cache_shapes
            .usage_series(window, provider.as_deref(), by_provider)
    })
    .await
    .map_err(|error| GatewayError::Other(error.into()))??;
    Ok(Json(buckets))
}
