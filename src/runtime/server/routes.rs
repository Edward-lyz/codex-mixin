use super::auth::check_gateway_auth;
use super::compact::compact;
use super::images::{image_edits, image_generations};
use super::realtime::{live_sideband_ws, live_ws, realtime_call, realtime_ws};
use super::responses_http::responses;
use super::responses_ws::responses_ws;
use super::*;
use axum::extract::Query;
use axum::extract::rejection::QueryRejection;
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::watch;
use tower::ServiceExt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServeExit {
    Shutdown,
    Reload,
}

pub fn router(state: AppState) -> Router {
    gateway_router(state, RemoteApi::Disabled)
}

fn gateway_router(state: AppState, remote: RemoteApi) -> Router {
    let local = Router::new()
        .route("/healthz", get(healthz))
        // Empryo probes its configured base URL before fetching /models.
        .route("/v1", get(models))
        .route("/v1/models", get(models_with_format))
        .route("/v1/models/{*model}", get(model))
        .route("/mcp/mixin/tools", post(super::plugin_mcp::tools))
        .route(
            "/mcp/mixin/tools/{plugin}",
            post(super::plugin_mcp::plugin_tools),
        )
        .route("/mcp/mixin/search", post(super::plugin_mcp::search))
        .route("/mcp/mixin/web-search", post(super::plugin_mcp::system_web))
        .route(
            "/mcp/mixin/search/{plugin}",
            post(super::plugin_mcp::plugin_search),
        )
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
        .route("/v1/warmup", get(warmup))
        .route("/v1/usage", get(token_usage))
        .route("/v1/usage/turns", get(token_usage_turns))
        .route("/v1/usage/daily", get(token_usage_daily))
        .route("/v1/usage/series", get(token_usage_series))
        .route("/v1/responses", get(responses_ws).post(responses))
        .route("/v1/responses/compact", post(compact))
        .route("/v1/messages", post(super::messages_http::messages))
        .route(
            "/v1/messages/count_tokens",
            post(super::messages_count::count_tokens),
        )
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
        .route_layer(axum::middleware::from_fn_with_state(
            (state.clone(), remote),
            super::remote::authorize,
        ));
    let routes = match remote {
        RemoteApi::Disabled => local,
        RemoteApi::Shared(reader) => local.merge(super::remote::routes(reader, &state)),
        RemoteApi::Exclusive(reader) => super::remote::routes(reader, &state)
            .route("/healthz", get(|| async { Json(json!({"ok": true})) })),
    };
    routes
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

struct ServerTasks {
    sampler: Option<tokio::task::JoinHandle<()>>,
    maintenance_shutdown: tokio::sync::watch::Sender<bool>,
    context_maintenance: Option<tokio::task::JoinHandle<()>>,
    auth_warmup: Option<tokio::task::JoinHandle<()>>,
    cache_warmup: tokio::task::JoinHandle<()>,
    quota_warmup: tokio::task::JoinHandle<()>,
    search_catalog: Option<tokio::task::JoinHandle<()>>,
}

impl ServerTasks {
    fn start(
        state: &AppState,
        existing_auth: Option<tokio::task::JoinHandle<()>>,
        remote: RemoteApi,
    ) -> Self {
        let (maintenance_shutdown, maintenance_stopped) = tokio::sync::watch::channel(false);
        Self {
            sampler: super::remote::start_sampler(state, remote),
            context_maintenance: spawn_context_maintenance(state, maintenance_stopped.clone()),
            auth_warmup: Some(existing_auth.unwrap_or_else(|| spawn_auth_warmup(state.clone()))),
            cache_warmup: spawn_cache_warmup(state, maintenance_stopped.clone()),
            quota_warmup: spawn_quota_warmup(state, maintenance_stopped),
            search_catalog: spawn_search_catalog_refresh(state),
            maintenance_shutdown,
        }
    }

    async fn shutdown(self) {
        let _ = self.maintenance_shutdown.send(true);
        if let Some(task) = self.sampler {
            task.abort();
        }
        if let Some(task) = self.search_catalog {
            task.abort();
        }
        if let Some(auth) = self.auth_warmup {
            auth.abort();
        }
        if let Some(task) = self.context_maintenance {
            join_task("context maintenance", task).await;
        }
        join_task("cache warmup", self.cache_warmup).await;
        join_task("quota warmup", self.quota_warmup).await;
    }
}

fn spawn_context_maintenance(
    state: &AppState,
    mut stopped: tokio::sync::watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    let engine = state.gateway.context_engine()?;
    Some(tokio::spawn(async move {
        use std::time::Duration;
        // Poll only SQLite page counters between full archive scans. Yield
        // between bounded batches when catching up on an oversized archive.
        const SIZE_CHECK: Duration = Duration::from_secs(5);
        const FULL_SCAN: Duration = Duration::from_secs(300);
        const CATCH_UP: Duration = Duration::from_millis(250);
        let mut next_scan = tokio::time::Instant::now();
        let mut delay = Duration::ZERO;
        loop {
            tokio::select! {
                _ = stopped.changed() => break,
                _ = tokio::time::sleep(delay) => {}
            }
            let engine = Arc::clone(&engine);
            let size_only = tokio::time::Instant::now() < next_scan;
            if !size_only {
                next_scan = tokio::time::Instant::now() + FULL_SCAN;
            }
            delay = SIZE_CHECK;
            match tokio::task::spawn_blocking(move || engine.maintain_archive(size_only)).await {
                Ok(Ok(true)) if size_only => delay = CATCH_UP,
                Ok(Ok(true)) => {
                    next_scan = tokio::time::Instant::now() + SIZE_CHECK;
                    delay = CATCH_UP;
                }
                Ok(Ok(false)) => {}
                Ok(Err(error)) => {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        "context maintenance deferred"
                    );
                }
                Err(error) => tracing::warn!(%error, "context maintenance task failed"),
            }
        }
    }))
}

fn same_auth_warmup(old: &ProviderRegistry, new: &ProviderRegistry) -> bool {
    fn managed(registry: &ProviderRegistry) -> impl Iterator<Item = &ProviderRuntime> {
        registry
            .providers()
            .iter()
            .filter(|provider| provider.definition().enabled && provider.uses_managed_auth_bridge())
    }
    managed(old).count() == managed(new).count()
        && managed(new).all(|provider| {
            old.provider(provider.id()).is_some_and(|prior| {
                prior
                    .definition()
                    .same_serving_definition(provider.definition())
            })
        })
}

fn spawn_auth_warmup(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(error) = state.upstream.prewarm_providers(&state.providers).await {
            tracing::warn!(
                error = %format!("{error:#}"),
                "managed provider auth warmup failed"
            );
        }
    })
}

fn spawn_cache_warmup(
    state: &AppState,
    stopped: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let gateway = Arc::clone(&state.gateway);
    tokio::spawn(async move {
        Arc::clone(&gateway.warmup).run(gateway, stopped).await;
    })
}

fn spawn_quota_warmup(
    state: &AppState,
    stopped: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let gateway = Arc::clone(&state.gateway);
    tokio::spawn(async move {
        gateway.run_quota_warmup(stopped).await;
    })
}

fn spawn_search_catalog_refresh(state: &AppState) -> Option<tokio::task::JoinHandle<()>> {
    let state = state.clone();
    state.config.enable_web_search_tool.then(|| {
        tokio::spawn(async move {
            let mut observed = None;
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let stamp = match state.web_search_capabilities.disk_stamp().await {
                    Ok(stamp) => stamp,
                    Err(error) => {
                        tracing::warn!(%error, "could not stat web search evidence");
                        continue;
                    }
                };
                if observed.as_ref() == Some(&stamp) {
                    continue;
                }
                let current = state.clone();
                // Replace only shared evidence; do not restart the server, reopen
                // sessions, rerun discovery or write the file being watched.
                let result = tokio::task::spawn_blocking(move || {
                    let models = current.catalog.provider_models()?;
                    current.web_search_capabilities.reload_catalog(
                        &current.config,
                        &models,
                        &current.providers,
                    )
                })
                .await;
                match result {
                    Ok(Ok(())) => {
                        state.catalog.invalidate_response_cache().await;
                        observed = Some(stamp);
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "could not reload web search evidence")
                    }
                    Err(error) => tracing::warn!(%error, "web search evidence task failed"),
                }
            }
        })
    })
}

async fn join_task(name: &'static str, task: tokio::task::JoinHandle<()>) {
    if let Err(error) = task.await {
        tracing::warn!(%error, "join {name} task");
    }
}

/// The service supervisor owns this handle. A request (including a WS upgrade)
/// selects one immutable router before authentication or body processing.
pub struct LiveGateway {
    state: AppState,
    remote: RemoteApi,
    routes: watch::Sender<Router>,
    tasks: Option<ServerTasks>,
}

impl LiveGateway {
    pub async fn apply(&mut self, config: GatewayConfig) -> anyhow::Result<()> {
        anyhow::ensure!(
            config.bind == self.state.config.bind,
            "reload cannot move the listener"
        );
        let old = self.state.clone();
        let next = tokio::task::spawn_blocking(move || old.reconfigured(config)).await??;
        // Stop the old generation's report tasks before the replacement starts.
        // In-flight requests from the old router may keep its AppState alive for a
        // long time, but they must not race the new generation on the shared
        // sidecar activation binding.
        self.state.disable_plugin_reporting().await;
        drop(
            self.routes
                .send_replace(gateway_router(next.clone(), self.remote)),
        );
        // No lock or request drain: only the superseded maintenance jobs stop.
        let auth = self.tasks.as_mut().and_then(|tasks| {
            same_auth_warmup(&self.state.providers, &next.providers)
                .then(|| tasks.auth_warmup.take())
                .flatten()
        });
        self.state = next;
        self.state.enable_plugin_reporting();
        if let Some(tasks) = self.tasks.take() {
            tasks.shutdown().await;
        }
        self.tasks = Some(ServerTasks::start(&self.state, auth, self.remote));
        Ok(())
    }
}

// The CLI supervisor escalates a normal stop after five seconds. Leave time
// for the foreground process to release its runtime metadata before that.
const SIGNAL_HTTP_DRAIN: std::time::Duration = std::time::Duration::from_millis(4_500);

pub async fn serve_with_reloads(
    config: GatewayConfig,
    listener: tokio::net::TcpListener,
    control: impl AsyncFnOnce(&mut LiveGateway) -> ServeExit,
) -> anyhow::Result<ServeExit> {
    serve_with_remote(config, listener, RemoteApi::Disabled, control).await
}

/// The CLI supplies the same quota use case it uses interactively. Embedded
/// gateways without it retain their original local-only API surface.
pub async fn serve_with_remote(
    mut config: GatewayConfig,
    listener: tokio::net::TcpListener,
    remote: RemoteApi,
    control: impl AsyncFnOnce(&mut LiveGateway) -> ServeExit,
) -> anyhow::Result<ServeExit> {
    let bind = listener.local_addr()?;
    config.bind = bind;
    let state = AppState::new(config)?;
    state.enable_plugin_reporting();
    let mut shutdown = crate::platform::ShutdownSignal::install()?;
    let (routes, active) = watch::channel(gateway_router(state.clone(), remote));
    let mut live = LiveGateway {
        routes,
        remote,
        tasks: Some(ServerTasks::start(&state, None, remote)),
        state,
    };
    // The sharing task follows the live route snapshot, including provider reloads.
    let mut sharing = tokio::task::JoinSet::new();
    // Clean dormant grants on startup and at each UTC midnight, even if
    // the device never makes another request. Dropping the server stops it.
    sharing.spawn(async {
        loop {
            match tokio::task::spawn_blocking(crate::config::devices::history::sweep).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "sharing history maintenance failed"),
                Err(error) => tracing::error!(%error, "sharing history maintenance stopped"),
            }
            let now = chrono::Utc::now();
            let until_midnight = now
                .date_naive()
                .succ_opt()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .and_then(|next| (next - now.naive_utc()).to_std().ok())
                .unwrap_or(std::time::Duration::from_secs(60));
            tokio::time::sleep(until_midnight).await;
        }
    });
    if !matches!(remote, RemoteApi::Disabled) {
        sharing.spawn(super::relay::watch(active.clone()));
    }
    // Dispatch per request, not per connection: keep-alives also see new policy.
    let app = Router::new().fallback_service(tower::service_fn(move |request| {
        active.borrow().clone().oneshot(request)
    }));
    let (drain, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = stopped.await;
    })
    .into_future();
    tokio::pin!(serving);
    // Both managed and standalone listeners can share one configuration.
    // Keep a shared lock for the listener's lifetime so a crash leaves no live hint.
    let _advertisement = if matches!(remote, RemoteApi::Disabled) {
        None
    } else {
        let directory = crate::config::stored_config_path().with_added_extension("listeners");
        std::fs::create_dir_all(&directory)
            .and_then(|()| tempfile::NamedTempFile::new_in(directory))
            .and_then(|mut file| {
                std::io::Write::write_all(&mut file, bind.to_string().as_bytes())?;
                file.as_file().try_lock_shared()?;
                Ok(file)
            })
            .inspect_err(|error| tracing::warn!(%error, "could not advertise pairing address"))
            .ok()
    };
    tracing::info!(%bind, "codex-mixin listening");
    let (exit, signalled) = tokio::select! {
        () = shutdown.recv() => (ServeExit::Shutdown, true),
        exit = control(&mut live) => (exit, false),
        result = &mut serving => {
            if let Some(tasks) = live.tasks.take() { tasks.shutdown().await; }
            result?;
            return Ok(ServeExit::Shutdown);
        }
    };
    let _ = drain.send(());
    // Axum stops accepting but can wait forever for even a partial upload.
    // Bound the wait on process exit only. An embedding caller's explicit
    // reload or shutdown must still wait for its connections to finish.
    let drain_http = async {
        if !signalled {
            return serving.await;
        }
        match tokio::time::timeout(SIGNAL_HTTP_DRAIN, serving).await {
            Ok(result) => result,
            Err(_) => {
                tracing::warn!(
                    %bind,
                    timeout_ms = SIGNAL_HTTP_DRAIN.as_millis(),
                    "gateway HTTP drain timed out; closing remaining connections on process exit"
                );
                Ok(())
            }
        }
    };
    let (_, result) = tokio::join!(
        async {
            if let Some(tasks) = live.tasks.take() {
                tasks.shutdown().await;
            }
        },
        drain_http
    );
    result?;
    Ok(exit)
}

/// Single-generation embedding API: an explicit reload still returns control
/// to callers that own their own listener replacement policy.
pub async fn serve_on_listener(
    config: GatewayConfig,
    listener: tokio::net::TcpListener,
    mut reload: watch::Receiver<u64>,
) -> anyhow::Result<ServeExit> {
    serve_with_reloads(config, listener, async move |_| {
        if reload.changed().await.is_ok() {
            ServeExit::Reload
        } else {
            ServeExit::Shutdown
        }
    })
    .await
}

async fn healthz(State(state): State<AppState>) -> impl IntoResponse {
    let mut healthy = 0;
    let mut degraded = 0;
    for provider in state.providers.providers() {
        if state
            .config
            .default_openai_provider()
            .is_some_and(|default| default.id == provider.id())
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

async fn warmup(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let cache = state.gateway.warmup.snapshot();
    let quota = state
        .gateway
        .quota_warmup_snapshot()
        .await
        .map_err(GatewayError::Other)?;
    Ok(Json(json!({"cache": cache, "quota": quota})))
}

async fn models(state: AppState, headers: HeaderMap) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let mut models = state.model_directory().await?;
    if state.gateway.access.is_some() {
        models.retain(|entry| super::remote::published(&state, &entry.model.id));
        for entry in &mut models {
            entry.model.protocol = None;
            entry.model.api_path = None;
            entry.model.capability_probe_error = None;
        }
    }
    Ok(Json(json!({"object":"list","data":models})).into_response())
}

#[derive(Deserialize)]
struct ModelsQuery {
    format: Option<String>,
}

async fn models_with_format(
    state: AppState,
    headers: HeaderMap,
    query: Result<Query<ModelsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, GatewayError> {
    if state.gateway.access.is_none()
        && query.is_ok_and(|Query(query)| query.format.as_deref() == Some("antigravity"))
    {
        check_gateway_auth(&state, &headers).await?;
        return Ok(Json(json!({"list":state.catalog.antigravity_models().await?})).into_response());
    }
    models(state, headers).await
}

async fn model(
    state: AppState,
    headers: HeaderMap,
    path: Result<Path<String>, axum::extract::rejection::PathRejection>,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let Path(requested) =
        path.map_err(|_| GatewayError::BadRequest("invalid model id".to_owned()))?;
    let id = crate::provider::unflatten_model_id(&requested).unwrap_or(requested);
    // Match the advertised catalog, including virtual routes, without revealing
    // cached models that the user has not selected.
    let models = state.model_directory().await?;
    match models.into_iter().find(|entry| entry.model.id == id) {
        Some(mut entry)
            if state.gateway.access.is_none() || super::remote::published(&state, &id) =>
        {
            if state.gateway.access.is_some() {
                entry.model.protocol = None;
                entry.model.api_path = None;
                entry.model.capability_probe_error = None;
            }
            Ok(Json(entry).into_response())
        }
        _ => Ok((
            StatusCode::NOT_FOUND,
            Json(json!({"error": {
                "message": "Model not found",
                "type": "invalid_request_error",
                "code": "model_not_found"
            }})),
        )
            .into_response()),
    }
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
    let job = state.activity.begin();
    let snapshot = state
        .benchmarks
        .start(
            targets,
            timeout,
            request.target_output_tokens,
            std::sync::Arc::clone(&state.gateway),
            job,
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

pub(super) async fn token_usage(
    state: AppState,
    headers: HeaderMap,
    query: Result<Query<TokenUsageQuery>, QueryRejection>,
) -> Result<Json<Vec<ProviderTokenUsage>>, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let days = usage_days(query)?;
    let mut usage = match (&state.gateway.access, days) {
        (Some(access), _) => state
            .cache_shapes
            .usage()
            .grant_rows(&access.id, days, false)
            .await?
            .into_iter()
            .map(|r| r.usage)
            .collect(),
        (None, Some(days)) => state.cache_shapes.usage_snapshot_for_days(days)?,
        (None, None) => state.cache_shapes.usage_snapshot(),
    };
    if headers.contains_key(super::remote::DEVICE_HEADER) {
        usage.retain(|row| super::remote::published_usage(&state, &row.provider_id, &row.model_id));
    }
    Ok(Json(usage))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TokenUsageQuery {
    days: Option<u64>,
}

// Check the query after authentication. A misspelled filter must never
// silently produce an unfiltered report or echo raw query values in logs.
fn usage_days(
    query: Result<Query<TokenUsageQuery>, QueryRejection>,
) -> Result<Option<u64>, GatewayError> {
    let Query(query) = query.map_err(|_| {
        GatewayError::BadRequest(
            "invalid usage query (expected only days from 1 to 3650)".to_owned(),
        )
    })?;
    validate_usage_days(query.days)
}

fn validate_usage_days(days: Option<u64>) -> Result<Option<u64>, GatewayError> {
    if days.is_some_and(|days| !(1..=crate::usage::MAX_USAGE_DAYS).contains(&days)) {
        return Err(GatewayError::BadRequest(
            "usage days must be between 1 and 3650".to_owned(),
        ));
    }
    Ok(days)
}

/// Days charted when the caller does not pick a range.
const DEFAULT_DAILY_DAYS: u64 = 30;

pub(super) async fn token_usage_daily(
    state: AppState,
    headers: HeaderMap,
    query: Result<Query<TokenUsageQuery>, QueryRejection>,
) -> Result<Json<Vec<crate::gateway::DailyTokenUsage>>, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let days = usage_days(query)?.unwrap_or(DEFAULT_DAILY_DAYS);
    let mut rows = if let Some(access) = &state.gateway.access {
        state
            .cache_shapes
            .usage()
            .grant_rows(&access.id, Some(days), true)
            .await?
    } else {
        state.cache_shapes.usage_daily(days)?
    };
    if headers.contains_key(super::remote::DEVICE_HEADER) {
        rows.retain(|row| {
            super::remote::published_usage(&state, &row.usage.provider_id, &row.usage.model_id)
        });
    }
    Ok(Json(rows))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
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
    query: Result<Query<TurnUsageQuery>, QueryRejection>,
) -> Result<Json<Vec<crate::usage::TurnUsage>>, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let Query(query) = query.map_err(|_| {
        GatewayError::BadRequest(
            "invalid usage turns query (expected days, since_ms, until_ms, provider or limit)"
                .to_owned(),
        )
    })?;
    let limit = query.limit.unwrap_or(crate::usage::DEFAULT_TURN_LIMIT);
    if limit == 0 || limit > crate::usage::MAX_TURN_PAGE {
        return Err(GatewayError::BadRequest(format!(
            "usage turn limit must be between 1 and {}",
            crate::usage::MAX_TURN_PAGE
        )));
    }
    // A chart selection overrides the start of a valid UTC day range.
    let days = validate_usage_days(query.days)?;
    let since_ms = query
        .since_ms
        .or_else(|| days.map(crate::usage::first_day_start_ms));
    let turns = tokio::task::spawn_blocking(move || {
        state.cache_shapes.usage_turns(&crate::usage::TurnQuery {
            since_ms,
            until_ms: query.until_ms,
            provider_id: query.provider,
            client: None,
            limit,
        })
    })
    .await
    .map_err(|error| GatewayError::Other(error.into()))?;
    Ok(Json(turns))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SeriesUsageQuery {
    window: Option<String>,
    provider: Option<String>,
    #[serde(default)]
    by_provider: bool,
}

pub(super) async fn token_usage_series(
    state: AppState,
    headers: HeaderMap,
    query: Result<Query<SeriesUsageQuery>, QueryRejection>,
) -> Result<Json<Vec<crate::usage::UsageSeriesBucket>>, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let Query(query) = query.map_err(|_| {
        GatewayError::BadRequest(
            "invalid usage series query (expected window, provider or by_provider)".to_owned(),
        )
    })?;
    let window_raw = query.window.as_deref().unwrap_or("1h");
    let window = crate::usage::UsageSeriesWindow::parse(window_raw).ok_or_else(|| {
        GatewayError::BadRequest(
            "unsupported usage series window (expected 10m, 1h, 24h, 7d, 30d, or 90d)".to_owned(),
        )
    })?;
    let provider = query.provider;
    let by_provider = query.by_provider;
    let remote = headers.contains_key(super::remote::DEVICE_HEADER);
    let buckets = tokio::task::spawn_blocking(move || {
        state
            .cache_shapes
            .usage_series(window, provider.as_deref(), by_provider, |owner, model| {
                !remote || super::remote::published_usage(&state, owner, model)
            })
    })
    .await
    .map_err(|error| GatewayError::Other(error.into()))??;
    Ok(Json(buckets))
}
