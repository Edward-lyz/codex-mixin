//! Online native-plugin pipeline for the gateway data plane.
//!
//! Keeps the hot path lock-free and zero-allocation when no hooks are active
//! (single atomic bitmask check), fails closed if plugin state or redaction
//! keys cannot be loaded, live-reloads compiled hooks and health records when
//! CLI commands mutate plugin state or run probes, and caches fast-path
//! provider auth headers with TTL in memory.

mod extensions;
mod health;
mod stream;
mod telemetry;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::error::GatewayError;
use crate::plugin::extensions::{Event, Registration};
use crate::plugin::{
    HookStage, PluginRuntimeKind, PreparedUpstreamRequest, RedactionSession, TurnTelemetry,
};
use crate::plugin_host::{
    CompiledDeclarative, LoadedPlugin, SHARED_SIDECAR_POOL, ensure_redaction_key,
    load_installed_plugins, now_ms, read_health_generation, read_pipeline_generation,
    root as default_plugin_root,
};
use crate::protocol::ResponseStream;

pub use health::HealthStore;
use stream::{AttemptMetadataSource, StreamWrapConfig, wrap_stream};
use telemetry::{TelemetryEvent, TelemetryHub};

const FLAG_BEFORE_REQUEST: u64 = 1 << 0;
const FLAG_STREAM_FILTER: u64 = 1 << 1;
const FLAG_TELEMETRY: u64 = 1 << 2;
const FLAG_OBSERVER: u64 = 1 << 3;
const FLAG_TURN: u64 = 1 << 4;
const FLAG_HINTS: u64 = 1 << 5;
const FLAG_SUBSCRIPTIONS: u64 = 1 << 6;
const AUTH_PREPARE_TIMEOUT: Duration = Duration::from_secs(20);
const RELOAD_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Eq, PartialEq, Hash)]
struct AuthCacheKey {
    plugin_id: String,
    provider_id: String,
    model_id: String,
}

#[derive(Clone)]
struct CachedPrepared {
    prepared: PreparedUpstreamRequest,
    expires_at: Instant,
}

struct PipelineSnapshot {
    compiled: CompiledDeclarative,
    redaction_key: [u8; 32],
    enabled_plugins: HashMap<String, LoadedPlugin>,
    telemetry: Option<Arc<TelemetryHub>>,
}

struct SharedState {
    root: PathBuf,
    flags: AtomicU64,
    snapshot: RwLock<Arc<PipelineSnapshot>>,
    health_store: Arc<HealthStore>,
    auth_cache: Mutex<HashMap<AuthCacheKey, CachedPrepared>>,
}

pub struct PluginPipeline {
    shared: Arc<SharedState>,
}

impl PluginPipeline {
    pub fn load_default() -> anyhow::Result<Self> {
        let root = default_plugin_root()?;
        Self::load_from_root(root)
    }

    pub fn load_from_root(root: PathBuf) -> anyhow::Result<Self> {
        let health_store = Arc::new(HealthStore::load_from_dir(&root));
        let (snapshot, flags) = build_snapshot(&root, &health_store)?;
        let initial_gen = read_pipeline_generation(&root);
        let initial_health_gen = read_health_generation(&root);
        let shared = Arc::new(SharedState {
            root,
            flags: AtomicU64::new(flags),
            snapshot: RwLock::new(Arc::new(snapshot)),
            health_store,
            auth_cache: Mutex::new(HashMap::new()),
        });
        if tokio::runtime::Handle::try_current().is_ok() {
            spawn_live_reload_watcher(Arc::clone(&shared), initial_gen, initial_health_gen);
        }
        Ok(Self { shared })
    }

    pub fn health_store(&self) -> &Arc<HealthStore> {
        &self.shared.health_store
    }

    pub fn is_target_deprioritized(&self, provider_id: &str, model_id: &str) -> bool {
        self.shared
            .health_store
            .is_deprioritized(provider_id, model_id)
    }

    pub fn has_before_request_hooks(&self) -> bool {
        (self.shared.flags.load(Ordering::Relaxed) & FLAG_BEFORE_REQUEST) != 0
    }

    fn current_snapshot(&self) -> Arc<PipelineSnapshot> {
        self.shared
            .snapshot
            .read()
            .map(|guard| Arc::clone(&guard))
            .unwrap_or_else(|poisoned| Arc::clone(&poisoned.into_inner()))
    }

    /// Whether native Messages must use the shared data path or only best-effort telemetry.
    pub(crate) fn native_policy(&self, provider: &str, model: &str) -> (bool, bool) {
        let flags = self.shared.flags.load(Ordering::Relaxed);
        if flags == 0 {
            return (false, false);
        }
        (
            self.current_snapshot().compiled.changes(provider, model),
            flags & FLAG_OBSERVER != 0,
        )
    }
    pub(crate) fn redacts(&self, provider: &str) -> bool {
        self.has_before_request_hooks() && self.current_snapshot().compiled.redacts(provider)
    }
    pub fn before_request(
        &self,
        provider_id: &str,
        model_id: &str,
        session_id: &str,
        body: &mut Value,
    ) -> Result<Option<Arc<RedactionSession>>, GatewayError> {
        self.before_request_with_replay(provider_id, model_id, session_id, body, &mut [])
    }
    pub(crate) fn before_request_with_replay(
        &self,
        provider_id: &str,
        model_id: &str,
        session_id: &str,
        body: &mut Value,
        replay: &mut [&mut Value],
    ) -> Result<Option<Arc<RedactionSession>>, GatewayError> {
        if !self.has_before_request_hooks() {
            return Ok(None);
        }
        let snapshot = self.current_snapshot();
        snapshot
            .compiled
            .apply_before_request(
                provider_id,
                model_id,
                session_id,
                &snapshot.redaction_key,
                body,
                replay,
            )
            .map(|session| session.map(Arc::new))
            .map_err(GatewayError::BadRequest)
    }

    pub(crate) fn upstream_attempt_metadata(
        &self,
    ) -> Option<crate::protocol::openai_events::UpstreamAttemptMetadata> {
        (self.shared.flags.load(Ordering::Relaxed) & FLAG_OBSERVER != 0)
            .then(crate::protocol::openai_events::UpstreamAttemptMetadata::default)
    }

    pub(crate) fn requires_request_policy(&self, provider: &str) -> bool {
        self.has_before_request_hooks()
            && self
                .current_snapshot()
                .compiled
                .has_required_policy(provider)
    }

    pub(crate) fn requires_official_plan(&self, provider: &str, model: &str) -> bool {
        self.shared.flags.load(Ordering::Relaxed) & (FLAG_BEFORE_REQUEST | FLAG_STREAM_FILTER) != 0
            && self
                .current_snapshot()
                .compiled
                .requires_official_plan(provider, model)
    }

    pub(crate) fn observes_official(&self) -> bool {
        self.shared.flags.load(Ordering::Relaxed) & FLAG_SUBSCRIPTIONS != 0
    }

    // A retry has no terminal SSE of its own. Count it for attempt subscribers
    // only; legacy health callbacks keep their original request granularity.
    pub(crate) fn record_retry(&self, provider: &str, model: &str, status: u16) {
        if self.observes_official()
            && let Some(hub) = &self.current_snapshot().telemetry
        {
            hub.emit(TelemetryEvent::failure(
                provider,
                model,
                Some(status),
                false,
            ));
        }
    }

    pub(crate) fn record_turn_error(&self, provider: &str, model: &str) {
        if self.shared.flags.load(Ordering::Relaxed) & FLAG_TURN != 0
            && let Some(hub) = &self.current_snapshot().telemetry
        {
            hub.emit(TelemetryEvent::failure(provider, model, None, true));
        }
    }

    pub(crate) fn before_official_request(
        &self,
        provider: &str,
        session: &str,
        body: &mut Value,
    ) -> Result<Option<Arc<RedactionSession>>, GatewayError> {
        let snapshot = self.current_snapshot();
        snapshot
            .compiled
            .apply_required_policy(provider, session, &snapshot.redaction_key, body)
            .map(|session| session.map(Arc::new))
            .map_err(GatewayError::BadRequest)
    }

    pub fn wrap_response_stream(
        &self,
        stream: ResponseStream,
        provider_id: &str,
        catalog_slug: &str,
        upstream_model_id: &str,
        redaction: Option<Arc<RedactionSession>>,
    ) -> ResponseStream {
        let attempt_metadata = if self.shared.flags.load(Ordering::Relaxed) & FLAG_OBSERVER != 0 {
            AttemptMetadataSource::RawWire
        } else {
            AttemptMetadataSource::Mapped(None)
        };
        self.wrap_attempt_stream(
            stream,
            provider_id,
            catalog_slug,
            upstream_model_id,
            redaction,
            attempt_metadata,
        )
    }

    pub(crate) fn wrap_response_stream_with_metadata(
        &self,
        stream: ResponseStream,
        provider_id: &str,
        catalog_slug: &str,
        upstream_model_id: &str,
        redaction: Option<Arc<RedactionSession>>,
        attempt_metadata: Option<crate::protocol::openai_events::UpstreamAttemptMetadata>,
    ) -> ResponseStream {
        self.wrap_attempt_stream(
            stream,
            provider_id,
            catalog_slug,
            upstream_model_id,
            redaction,
            AttemptMetadataSource::Mapped(attempt_metadata),
        )
    }

    fn wrap_attempt_stream(
        &self,
        stream: ResponseStream,
        provider_id: &str,
        catalog_slug: &str,
        upstream_model_id: &str,
        redaction: Option<Arc<RedactionSession>>,
        attempt_metadata: AttemptMetadataSource,
    ) -> ResponseStream {
        let flags = self.shared.flags.load(Ordering::Relaxed);
        let active = redaction.is_some() || (flags & (FLAG_STREAM_FILTER | FLAG_TELEMETRY)) != 0;
        if !active {
            return stream;
        }
        let snapshot = self.current_snapshot();
        wrap_stream(
            stream,
            StreamWrapConfig {
                turn_only: false,
                attempt_metadata,
                provider_id: provider_id.to_owned(),
                catalog_slug: catalog_slug.to_owned(),
                upstream_model_id: upstream_model_id.to_owned(),
                redaction,
                strip_think_tags: snapshot.compiled.strip_think_tags,
                guard_empty_reply: snapshot.compiled.guard_empty_reply,
                telemetry: snapshot.telemetry.clone(),
            },
        )
    }

    pub(crate) fn observe_turn(
        &self,
        stream: ResponseStream,
        provider: &str,
        model: &str,
    ) -> ResponseStream {
        if self.shared.flags.load(Ordering::Relaxed) & FLAG_TURN == 0 {
            return stream;
        }
        wrap_stream(
            stream,
            StreamWrapConfig {
                provider_id: provider.to_owned(),
                upstream_model_id: model.to_owned(),
                catalog_slug: model.to_owned(),
                redaction: None,
                strip_think_tags: false,
                guard_empty_reply: false,
                telemetry: self.current_snapshot().telemetry.clone(),
                turn_only: true,
                attempt_metadata: AttemptMetadataSource::Mapped(None),
            },
        )
    }

    pub(crate) fn context_limit(&self, model: &str, window: u64) -> u64 {
        if self.shared.flags.load(Ordering::Relaxed) & FLAG_HINTS == 0 {
            return window;
        }
        self.current_snapshot()
            .compiled
            .context_limits
            .get(model)
            .copied()
            .unwrap_or(window)
            .min(window)
    }

    pub(crate) fn preferred_fallback(&self, source: &str, options: &[String]) -> Option<usize> {
        if self.shared.flags.load(Ordering::Relaxed) & FLAG_HINTS == 0 {
            return None;
        }
        let snapshot = self.current_snapshot();
        let prefer = snapshot.compiled.preferred_fallbacks.get(source)?;
        options.iter().position(|m| m == prefer).map(|i| i + 1)
    }

    pub fn record_request_failure(
        &self,
        provider_id: &str,
        catalog_slug: &str,
        upstream_model_id: &str,
        http_status: Option<u16>,
        sanitized_reason: String,
    ) {
        if (self.shared.flags.load(Ordering::Relaxed) & FLAG_TELEMETRY) == 0 {
            return;
        }
        let snapshot = self.current_snapshot();
        let Some(hub) = &snapshot.telemetry else {
            return;
        };
        hub.emit(TelemetryEvent {
            subscription_only: false,
            turn_only: false,
            started_ms: now_ms(),
            redactions: Default::default(),
            usage_present: false,
            input_usage_present: false,
            cached_usage_present: false,
            turn: TurnTelemetry {
                timestamp_ms: now_ms(),
                provider_id: provider_id.to_owned(),
                catalog_slug: catalog_slug.to_owned(),
                upstream_model_id: upstream_model_id.to_owned(),
                http_status,
                error: Some(sanitized_reason),
                ..Default::default()
            },
            masked_delta: 0,
            restored_delta: 0,
        });
    }

    /// Resolve URL, headers and optional body patch from a fast-path provider
    /// plugin, caching credentials in memory until `cache_ttl_secs` expires so
    /// Rust handles all HTTP/2 + SSE streaming natively.
    pub async fn prepare_provider_request(
        &self,
        plugin_id: &str,
        provider_id: &str,
        model_id: &str,
        default_url: &str,
        force_refresh: bool,
    ) -> Result<PreparedUpstreamRequest, GatewayError> {
        let snapshot = self.current_snapshot();
        let plugin = snapshot
            .enabled_plugins
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| {
                GatewayError::Upstream(format!(
                    "native plugin `{plugin_id}` is not installed or is disabled"
                ))
            })?;
        let key = AuthCacheKey {
            plugin_id: plugin_id.to_owned(),
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
        };
        if !force_refresh && plugin.manifest.schema_version == 1 {
            let cache = self.shared.auth_cache.lock().await;
            if let Some(entry) = cache.get(&key)
                && entry.expires_at > Instant::now()
            {
                return Ok(entry.prepared.clone());
            }
        }
        let raw = SHARED_SIDECAR_POOL
            .call_plugin_with_timeout(
                &self.shared.root,
                &plugin,
                "provider.prepare_request",
                json!({
                    "provider_id": provider_id,
                    "model_id": model_id,
                    "default_url": default_url,
                    "force_refresh": force_refresh,
                }),
                AUTH_PREPARE_TIMEOUT,
            )
            .await
            .map_err(|error| {
                tracing::warn!(
                    plugin_id,
                    error = %error,
                    "native provider plugin failed to prepare upstream request"
                );
                GatewayError::Upstream(format!("plugin `{plugin_id}` auth preparation failed"))
            })?;
        let prepared: PreparedUpstreamRequest = serde_json::from_value(raw)
            .context("parse provider.prepare_request response")
            .map_err(|error| GatewayError::Upstream(error.to_string()))?;
        if prepared.cache_ttl_secs > 0 && plugin.manifest.schema_version == 1 {
            let ttl = Duration::from_secs(prepared.cache_ttl_secs.min(3600));
            self.shared.auth_cache.lock().await.insert(
                key,
                CachedPrepared {
                    prepared: prepared.clone(),
                    expires_at: Instant::now() + ttl,
                },
            );
        }
        Ok(prepared)
    }
}

fn build_snapshot(
    root: &Path,
    health_store: &Arc<HealthStore>,
) -> anyhow::Result<(PipelineSnapshot, u64)> {
    let plugins = load_installed_plugins(root).context("load native plugin registry")?;
    for p in plugins.iter().filter(|p| p.record.enabled) {
        crate::plugin_host::extensions::validate_settings(&p.manifest, &p.record.settings)?;
    }
    let compiled = CompiledDeclarative::compile(&plugins);
    let redaction_key = if compiled.redaction_plugins.is_empty() {
        [0u8; 32]
    } else {
        ensure_redaction_key(root).context("load or initialize native plugin redaction key")?
    };
    let sidecar_observers: Vec<LoadedPlugin> = plugins
        .iter()
        .filter(|plugin| {
            plugin.record.enabled
                && plugin.allows("observer.health@1")
                && plugin.manifest.runtime.kind == PluginRuntimeKind::NodeStdio
                && plugin
                    .manifest
                    .capabilities
                    .hooks
                    .contains(&HookStage::OnTurnFinished)
        })
        .cloned()
        .collect();
    let enabled_plugins: HashMap<String, LoadedPlugin> = plugins
        .into_iter()
        .filter(|plugin| plugin.record.enabled)
        .map(|plugin| (plugin.manifest.id.clone(), plugin))
        .collect();
    let extensions: Vec<_> = enabled_plugins
        .values()
        .filter(|p| !p.manifest.extensions.is_empty())
        .cloned()
        .collect();
    let has_turns = extensions.iter().any(|p| {
        p.manifest.extensions.iter().any(|e| {
            matches!(
                e.kind,
                Registration::Subscription {
                    event: Event::Turn,
                    ..
                }
            )
        })
    });
    let subscriptions = extensions.iter().any(|p| {
        p.manifest
            .extensions
            .iter()
            .any(|e| matches!(e.kind, Registration::Subscription { .. }))
    });
    let has_observers =
        !compiled.health_observers.is_empty() || !sidecar_observers.is_empty() || subscriptions;
    let needs_telemetry = has_observers
        || !extensions.is_empty()
        || !compiled.redaction_plugins.is_empty()
        || !sidecar_observers.is_empty();
    let telemetry = if needs_telemetry && tokio::runtime::Handle::try_current().is_ok() {
        Some(Arc::new(TelemetryHub::spawn(
            root.to_path_buf(),
            compiled.health_observers.clone(),
            sidecar_observers,
            extensions,
            Arc::clone(health_store),
        )))
    } else {
        None
    };
    let mut flags = if has_observers { FLAG_OBSERVER } else { 0 };
    if subscriptions {
        flags |= FLAG_SUBSCRIPTIONS
    }
    if has_turns {
        flags |= FLAG_TURN
    }
    if !compiled.context_limits.is_empty() || !compiled.preferred_fallbacks.is_empty() {
        flags |= FLAG_HINTS
    }
    if compiled.has_before_request() {
        flags |= FLAG_BEFORE_REQUEST;
    }
    if compiled.has_stream_filters() {
        flags |= FLAG_STREAM_FILTER;
    }
    if telemetry.is_some() {
        flags |= FLAG_TELEMETRY;
    }
    Ok((
        PipelineSnapshot {
            compiled,
            redaction_key,
            enabled_plugins,
            telemetry,
        },
        flags,
    ))
}

fn spawn_live_reload_watcher(
    shared: Arc<SharedState>,
    mut last_pipeline_gen: Option<String>,
    mut last_health_gen: Option<String>,
) {
    let weak = Arc::downgrade(&shared);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(RELOAD_POLL_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some(state) = weak.upgrade() else {
                break;
            };
            let root = state.root.clone();
            let (next_gen, next_health_gen) = tokio::task::spawn_blocking(move || {
                (
                    read_pipeline_generation(&root),
                    read_health_generation(&root),
                )
            })
            .await
            .unwrap_or_else(|_| (last_pipeline_gen.clone(), last_health_gen.clone()));

            if next_gen != last_pipeline_gen {
                reload_pipeline_snapshot(&state).await;
                last_pipeline_gen = next_gen;
            }
            if next_health_gen != last_health_gen {
                let root = state.root.clone();
                let store = Arc::clone(&state.health_store);
                let _ = tokio::task::spawn_blocking(move || store.reload_from_dir(&root)).await;
                last_health_gen = next_health_gen;
            }
        }
    });
}

async fn reload_pipeline_snapshot(state: &Arc<SharedState>) {
    let root = state.root.clone();
    let health = Arc::clone(&state.health_store);
    let rebuilt = tokio::task::spawn_blocking(move || build_snapshot(&root, &health)).await;
    let Ok(result) = rebuilt else {
        tracing::error!("plugin reload worker panicked or was cancelled");
        return;
    };
    commit_reloaded_snapshot(state, result).await;
}

async fn commit_reloaded_snapshot(
    state: &Arc<SharedState>,
    result: anyhow::Result<(PipelineSnapshot, u64)>,
) {
    let (snapshot, flags) = match result {
        Ok(pair) => pair,
        Err(error) => {
            tracing::error!(
                error = %format!("{error:#}"),
                "failed to reload native plugin pipeline; retaining previous snapshot"
            );
            return;
        }
    };
    if let Ok(mut guard) = state.snapshot.write() {
        *guard = Arc::new(snapshot);
    }
    state.flags.store(flags, Ordering::Relaxed);
    state.auth_cache.lock().await.clear();
}
