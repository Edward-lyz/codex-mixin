//! Online native-plugin pipeline for the gateway data plane.
//!
//! Keeps the hot path lock-free and zero-allocation when no hooks are active
//! (single atomic bitmask check), fails closed if plugin state or redaction
//! keys cannot be loaded, live-reloads compiled hooks and health records when
//! CLI commands mutate plugin state or run probes, and caches fast-path
//! provider auth headers with TTL in memory.

mod checkin;
mod extensions;
mod gateway_hooks;
mod privacy;
pub(crate) use gateway_hooks::{AttemptDecision, GatewayHooks};
mod health;
mod request_hook;
mod stream;
mod telemetry;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
use crate::plugin_host::sidecar::ReportActivation;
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
const FLAG_REQUEST_HOOK: u64 = 1 << 7;
const FLAG_GATEWAY_HOOKS: u64 = 1 << 8;
const FLAG_AGENT_ATTRIBUTION: u64 = 1 << 9;
const FLAG_USAGE_CALLBACK: u64 = 1 << 10;
const FLAG_CUSTOM_FETCH: u64 = 1 << 11;
const AUTH_PREPARE_TIMEOUT: Duration = Duration::from_secs(20);
const RELOAD_POLL_INTERVAL: Duration = Duration::from_secs(1);
const REPORT_ACTIVATION_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const REPORT_ACTIVATION_RESTART_LIMIT: u32 = 3;
const REPORT_ACTIVATION_RESTART_BACKOFF_MS: u64 = 250;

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
    privacy: Vec<privacy::Detector>,
    compiled: CompiledDeclarative,
    redaction_key: [u8; 32],
    enabled_plugins: HashMap<String, LoadedPlugin>,
    request_hooks: Vec<LoadedPlugin>,
    gateway_hooks: Vec<LoadedPlugin>,
    usage_callbacks: Vec<tokio::sync::mpsc::Sender<Arc<Value>>>,
    finish_budget: Arc<tokio::sync::Semaphore>,
    telemetry: Option<Arc<TelemetryHub>>,
}

struct SharedState {
    root: PathBuf,
    flags: AtomicU64,
    snapshot: RwLock<Arc<PipelineSnapshot>>,
    health_store: Arc<HealthStore>,
    auth_cache: Mutex<HashMap<AuthCacheKey, CachedPrepared>>,
    report_activations: std::sync::Mutex<HashMap<String, ActiveReportActivation>>,
    report_activation_enabled: AtomicBool,
    report_reconcile: Mutex<()>,
    account_maintenance: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

pub struct PluginPipeline {
    shared: Arc<SharedState>,
}

struct ActiveReportActivation {
    revision: String,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl ActiveReportActivation {
    async fn stop(self) {
        let _ = self.stop.send(());
        let mut task = self.task;
        if tokio::time::timeout(Duration::from_secs(8), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for SharedState {
    fn drop(&mut self) {
        if let Some(task) = self
            .account_maintenance
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
        let tasks: Vec<ActiveReportActivation> = self
            .report_activations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(_, task)| task)
            .collect();
        for task in tasks {
            let _ = task.stop.send(());
            task.task.abort();
        }
    }
}

impl SharedState {
    fn current_snapshot(&self) -> Arc<PipelineSnapshot> {
        self.snapshot
            .read()
            .map(|guard| Arc::clone(&guard))
            .unwrap_or_else(|poisoned| Arc::clone(&poisoned.into_inner()))
    }
}

impl PluginPipeline {
    pub(crate) fn root(&self) -> &std::path::Path {
        &self.shared.root
    }

    /// Label traffic from a configured agent. User-Agent claims are used
    /// only when a single plugin recognizes the product.
    pub(crate) fn usage_agent(
        &self,
        client: Option<&str>,
        user_agent: Option<&str>,
    ) -> Option<String> {
        let snapshot = self.shared.current_snapshot();
        let mut agents = snapshot.enabled_plugins.values().filter_map(|plugin| {
            (plugin.manifest.schema_version == 1 || plugin.allows("agent.patches@1"))
                .then_some(plugin.manifest.capabilities.agent.as_ref())
                .flatten()
        });
        if let Some(client) = client {
            return agents
                .find(|agent| agent.id == client)
                .map(|agent| agent.id.clone());
        }
        let user_agent = user_agent?;
        let mut matches = agents.filter(|agent| {
            user_agent
                .split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '-' | '_'))
                .any(|word| {
                    agent
                        .user_agents
                        .iter()
                        .any(|product| word.eq_ignore_ascii_case(product))
                })
        });
        let agent = matches.next()?;
        matches.next().is_none().then(|| agent.id.clone())
    }

    pub(crate) fn has_usage_agents(&self) -> bool {
        self.shared.flags.load(Ordering::Relaxed) & FLAG_AGENT_ATTRIBUTION != 0
    }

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
            report_activations: std::sync::Mutex::new(HashMap::new()),
            report_activation_enabled: AtomicBool::new(false),
            report_reconcile: Mutex::new(()),
            account_maintenance: std::sync::Mutex::new(None),
        });
        if tokio::runtime::Handle::try_current().is_ok() {
            spawn_live_reload_watcher(Arc::clone(&shared), initial_gen, initial_health_gen);
        }
        Ok(Self { shared })
    }

    /// The formal gateway explicitly enables reporting activation after its
    /// pipeline is loaded; staging and one-shot CLI callers never call this.
    pub(crate) fn enable_report_activations(&self) -> anyhow::Result<()> {
        let handle = tokio::runtime::Handle::try_current()
            .context("plugin report activation requires a tokio runtime")?;
        if self
            .shared
            .report_activation_enabled
            .swap(true, Ordering::AcqRel)
        {
            return Ok(());
        }
        let state = Arc::clone(&self.shared);
        *self
            .shared
            .account_maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(handle.spawn(checkin::keep_accounts(Arc::downgrade(&self.shared))));
        handle.spawn(async move {
            reconcile_report_activations(&state).await;
        });
        Ok(())
    }

    /// Stop reporting for this gateway generation before a reload starts the next
    /// one. In-flight requests may keep the old pipeline alive, so relying on
    /// Drop to abort report tasks would let old and new generations race for the
    /// same shared sidecar activation binding.
    pub(crate) async fn disable_report_activations(&self) {
        self.shared
            .report_activation_enabled
            .store(false, Ordering::Release);
        let maintenance = self
            .shared
            .account_maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(task) = maintenance {
            task.abort();
            let _ = task.await;
        }
        let tasks: Vec<ActiveReportActivation> = {
            let _reconcile = self.shared.report_reconcile.lock().await;
            let mut active = self
                .shared
                .report_activations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active.drain().map(|(_, task)| task).collect()
        };
        for task in tasks {
            task.stop().await;
        }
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

    pub(crate) fn has_gateway_request_hooks(&self) -> bool {
        (self.shared.flags.load(Ordering::Relaxed) & FLAG_REQUEST_HOOK) != 0
    }

    pub(crate) fn exposes_client_context(&self) -> bool {
        self.shared.flags.load(Ordering::Acquire) & (FLAG_GATEWAY_HOOKS | FLAG_CUSTOM_FETCH) != 0
    }

    pub(crate) fn has_gateway_hooks(&self) -> bool {
        self.shared.flags.load(Ordering::Acquire) & FLAG_GATEWAY_HOOKS != 0
    }

    pub(crate) fn gateway_hooks(&self) -> Option<GatewayHooks> {
        self.has_gateway_hooks()
            .then(|| GatewayHooks::new(&self.shared))
    }

    pub(crate) fn observes_usage(&self) -> bool {
        self.shared.flags.load(Ordering::Relaxed) & FLAG_USAGE_CALLBACK != 0
    }

    pub(crate) fn observe_usage(&self, turn: &crate::usage::TurnUsage) {
        if !self.observes_usage() {
            return;
        }
        // Deliberate projection: error diagnostics, client keys, session ids,
        // local paths and message text are not part of the usage grant.
        let row = Arc::new(json!({
            "time":turn.at_ms,"provider_id":turn.provider_id,"model_id":turn.upstream_model_id,
            "requested":turn.catalog_slug,"reported_model":turn.returned_model,
            "protocol":turn.protocol,"agent":turn.client,"status":turn.status,
            "input_tokens":turn.input_tokens,"output_tokens":turn.output_tokens,
            "cache_read_tokens":turn.cache_read_tokens,"cache_creation_tokens":turn.cache_creation_tokens,
            "reasoning_tokens":turn.reasoning_tokens,"ttft_ms":turn.ttft_ms,"cost_usd":turn.estimated_cost_usd
        }));
        let snapshot = self.current_snapshot();
        for callback in &snapshot.usage_callbacks {
            if callback.try_send(row.clone()).is_err() {
                tracing::debug!("usage callback at capacity");
            }
        }
    }

    /// Run accepted API 1.1 `gateway.on_request` hooks in plugin-id order.
    /// The flag check keeps the hook-free hot path free of allocation and serialization.
    pub(crate) async fn apply_gateway_request_hooks(
        &self,
        provider_id: &str,
        model_id: &str,
        body: &mut Value,
    ) -> Result<(), GatewayError> {
        if !self.has_gateway_request_hooks() {
            return Ok(());
        }
        let snapshot = self.current_snapshot();
        request_hook::apply(
            &self.shared.root,
            &snapshot.request_hooks,
            provider_id,
            model_id,
            body,
        )
        .await
    }

    fn current_snapshot(&self) -> Arc<PipelineSnapshot> {
        self.shared.current_snapshot()
    }

    /// Whether native Messages must use the shared data path or only best-effort telemetry.
    pub(crate) fn native_policy(&self, provider: &str, model: &str) -> (bool, bool) {
        let flags = self.shared.flags.load(Ordering::Relaxed);
        if flags == 0 {
            return (false, false);
        }
        let snapshot = self.current_snapshot();
        (
            flags & (FLAG_REQUEST_HOOK | FLAG_GATEWAY_HOOKS) != 0
                || snapshot.compiled.changes(provider, model)
                || snapshot
                    .privacy
                    .iter()
                    .any(|detector| detector.applies_to(provider)),
            flags & FLAG_OBSERVER != 0,
        )
    }
    pub(crate) fn redacts(&self, provider: &str) -> bool {
        if !self.has_before_request_hooks() {
            return false;
        }
        let snapshot = self.current_snapshot();
        snapshot.compiled.redacts(provider)
            || snapshot
                .privacy
                .iter()
                .any(|detector| detector.applies_to(provider))
    }
    pub(crate) fn permits_privacy_failover(&self, source: &str, target: &str) -> bool {
        self.current_snapshot()
            .privacy
            .iter()
            .all(|detector| !detector.applies_to(source) || detector.applies_to(target))
    }

    pub(crate) fn uses_privacy_model(&self, provider: &str) -> bool {
        self.has_before_request_hooks()
            && self
                .current_snapshot()
                .privacy
                .iter()
                .any(|detector| detector.applies_to(provider))
    }

    pub async fn before_request(
        &self,
        provider_id: &str,
        model_id: &str,
        session_id: &str,
        body: &mut Value,
    ) -> Result<Option<Arc<RedactionSession>>, GatewayError> {
        self.before_request_with_replay(provider_id, model_id, session_id, body, &mut [])
            .await
    }
    pub(crate) async fn before_request_with_replay(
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
        self.apply_redaction(provider_id, model_id, session_id, body, replay, false)
            .await
    }

    pub(crate) fn upstream_attempt_metadata(
        &self,
    ) -> Option<crate::protocol::openai_events::UpstreamAttemptMetadata> {
        (self.shared.flags.load(Ordering::Relaxed) & FLAG_OBSERVER != 0)
            .then(crate::protocol::openai_events::UpstreamAttemptMetadata::default)
    }

    pub(crate) fn requires_request_policy(&self, provider: &str) -> bool {
        if self.has_gateway_request_hooks() {
            return true;
        }
        if !self.has_before_request_hooks() {
            return false;
        }
        let snapshot = self.current_snapshot();
        snapshot.compiled.has_required_policy(provider)
            || snapshot
                .privacy
                .iter()
                .any(|detector| detector.applies_to(provider))
    }

    pub(crate) fn requires_official_plan(&self, provider: &str, model: &str) -> bool {
        if self.has_gateway_request_hooks() {
            return true;
        }
        if self.shared.flags.load(Ordering::Relaxed) & (FLAG_BEFORE_REQUEST | FLAG_STREAM_FILTER)
            == 0
        {
            return false;
        }
        let snapshot = self.current_snapshot();
        snapshot.compiled.requires_official_plan(provider, model)
            || snapshot
                .privacy
                .iter()
                .any(|detector| detector.applies_to(provider))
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

    pub(crate) async fn before_official_request(
        &self,
        provider: &str,
        session: &str,
        body: &mut Value,
    ) -> Result<Option<Arc<RedactionSession>>, GatewayError> {
        let model = body["model"].as_str().unwrap_or_default().to_owned();
        self.apply_redaction(provider, &model, session, body, &mut [], true)
            .await
    }

    async fn apply_redaction(
        &self,
        provider: &str,
        model: &str,
        session: &str,
        body: &mut Value,
        replay: &mut [&mut Value],
        required_only: bool,
    ) -> Result<Option<Arc<RedactionSession>>, GatewayError> {
        let snapshot = self.current_snapshot();
        let privacy_required = snapshot
            .privacy
            .iter()
            .any(|detector| detector.applies_to(provider));
        let policy_error = |error| {
            if privacy_required {
                privacy::denied()
            } else {
                GatewayError::BadRequest(error)
            }
        };
        let mut rules = snapshot
            .compiled
            .prepare_redaction(provider, model, body, required_only)
            .map_err(policy_error)?;
        let detected =
            privacy::detect(&self.shared.root, &snapshot.privacy, provider, body, replay).await?;
        rules.extend(detected);
        crate::plugin_host::declarative::redaction_result(
            crate::plugin::redaction::redact_request_parts(
                std::iter::once(body).chain(replay.iter_mut().map(|part| &mut **part)),
                &rules,
                &snapshot.redaction_key,
                session,
            ),
        )
        .map(|session| session.map(Arc::new))
        .map_err(policy_error)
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

    pub(crate) fn has_custom_fetch(&self, id: &str) -> bool {
        self.current_snapshot()
            .enabled_plugins
            .get(id)
            .and_then(|p| p.activation().ok())
            .is_some_and(|a| a.accepted.contains("provider.fetch@1"))
    }

    // Transport ownership is a separate opt-in grant. Legacy plugins report
    // allows() for every capability, so require a negotiated activation here.
    pub(crate) fn custom_fetch(&self, id: &str) -> Option<(PathBuf, LoadedPlugin)> {
        let snapshot = self.current_snapshot();
        let p = snapshot.enabled_plugins.get(id)?;
        p.activation().ok()?.permits("provider.fetch@1").ok()?;
        Some((self.shared.root.clone(), p.clone()))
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
        self.prepare_provider_request_for_account(
            plugin_id,
            provider_id,
            model_id,
            default_url,
            force_refresh,
            None,
        )
        .await
    }

    pub(crate) async fn account_seats(
        &self,
        plugin_id: &str,
        provider_id: &str,
    ) -> Result<Vec<Value>, GatewayError> {
        let snapshot = self.current_snapshot();
        // A manifest's bare provider name can also be an unrelated user's
        // route id. Use only the resolved provider's recorded owner and slug.
        let Some(plugin) = snapshot
            .enabled_plugins
            .get(plugin_id)
            .filter(|plugin| plugin.record.mixin_provider_id.as_deref() == Some(provider_id))
            .filter(|plugin| {
                plugin
                    .activation()
                    .is_ok_and(|activation| activation.accepted.contains("provider.account_pool@1"))
            })
            .cloned()
        else {
            return Ok(Vec::new());
        };
        let root = self.shared.root.clone();
        tokio::task::spawn_blocking(move || {
            plugin.check_current(&root)?;
            let method = if plugin.allows("provider.fetch@1") {
                "provider.fetch"
            } else {
                "provider.prepare_request"
            };
            crate::plugin_host::store::provider_account_seats(&root, &plugin, method)
        })
        .await
        .map_err(|_| GatewayError::Upstream("account seat lookup failed".into()))?
        .map_err(|_| GatewayError::Upstream("account seats are unavailable".into()))
    }

    pub(crate) async fn validate_account_seat(
        &self,
        plugin_id: &str,
        method: &str,
        account: &str,
    ) -> Result<(), GatewayError> {
        let snapshot = self.current_snapshot();
        let plugin = snapshot
            .enabled_plugins
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| GatewayError::Upstream("account seat is unavailable".into()))?;
        let (root, method, account) = (
            self.shared.root.clone(),
            method.to_owned(),
            account.to_owned(),
        );
        tokio::task::spawn_blocking(move || {
            plugin.check_current(&root)?;
            let seat = crate::plugin_host::store::resolve_seat(&root, &plugin, &method, &account)?;
            anyhow::ensure!(
                seat.snapshot.expires_at_ms.is_none_or(|at| at > now_ms()),
                "account seat credential is expired"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(|_| GatewayError::Upstream("account seat lookup failed".into()))?
        .map_err(|_| GatewayError::Upstream("account seat is unavailable".into()))
    }

    pub(crate) async fn prepare_provider_request_for_account(
        &self,
        plugin_id: &str,
        provider_id: &str,
        model_id: &str,
        default_url: &str,
        force_refresh: bool,
        account: Option<&str>,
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
        if plugin.manifest.schema_version == 2
            && plugin.activation().is_ok_and(|a| a.api.minor >= 1)
            && plugin.manifest.capabilities.provider.is_none()
        {
            return Err(GatewayError::Upstream(format!(
                "plugin `{plugin_id}` does not declare provider capability"
            )));
        }
        let key = AuthCacheKey {
            plugin_id: plugin_id.to_owned(),
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
        };
        if account.is_none() && !force_refresh && plugin.manifest.schema_version == 1 {
            let cache = self.shared.auth_cache.lock().await;
            if let Some(entry) = cache.get(&key)
                && entry.expires_at > Instant::now()
            {
                return Ok(entry.prepared.clone());
            }
        }
        let mut payload = json!({
            "provider_id": provider_id,
            "model_id": model_id,
            "default_url": default_url,
            "force_refresh": force_refresh,
        });
        if let Some(account) = account {
            payload["account_ref"] = json!(account);
        }
        let raw = SHARED_SIDECAR_POOL
            .call_plugin_with_timeout(
                &self.shared.root,
                &plugin,
                "provider.prepare_request",
                payload,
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
        let mut prepared: PreparedUpstreamRequest = serde_json::from_value(raw)
            .context("parse provider.prepare_request response")
            .map_err(|error| GatewayError::Upstream(error.to_string()))?;
        if plugin.manifest.schema_version == 1 {
            prepared.account_ref = None;
        }
        if account.is_none() && prepared.cache_ttl_secs > 0 && plugin.manifest.schema_version == 1 {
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
    let privacy = privacy::Detector::collect(&plugins)?;
    let redaction_key = if compiled.redaction_plugins.is_empty() && privacy.is_empty() {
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
    let mut request_hooks: Vec<LoadedPlugin> = plugins
        .iter()
        .filter(|plugin| request_hook::is_active(plugin))
        .cloned()
        .collect();
    request_hooks.sort_by(|left, right| left.manifest.id.cmp(&right.manifest.id));
    let mut gateway_hooks: Vec<_> = plugins
        .iter()
        .filter(|plugin| gateway_hooks::is_active(plugin))
        .cloned()
        .collect();
    gateway_hooks.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    let usage_callbacks = gateway_hooks::usage_callbacks(root, &plugins);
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
    if enabled_plugins
        .values()
        .any(|plugin| plugin.manifest.capabilities.agent.is_some())
    {
        flags |= FLAG_AGENT_ATTRIBUTION;
    }
    if subscriptions {
        flags |= FLAG_SUBSCRIPTIONS
    }
    if has_turns {
        flags |= FLAG_TURN
    }
    if !compiled.context_limits.is_empty() || !compiled.preferred_fallbacks.is_empty() {
        flags |= FLAG_HINTS
    }
    if compiled.has_before_request() || !privacy.is_empty() {
        flags |= FLAG_BEFORE_REQUEST;
    }
    if compiled.has_stream_filters() {
        flags |= FLAG_STREAM_FILTER;
    }
    if !request_hooks.is_empty() {
        flags |= FLAG_REQUEST_HOOK;
    }
    if !gateway_hooks.is_empty() {
        flags |= FLAG_GATEWAY_HOOKS;
    }
    if enabled_plugins.values().any(|p| {
        p.activation()
            .is_ok_and(|a| a.accepted.contains("provider.fetch@1"))
    }) {
        flags |= FLAG_CUSTOM_FETCH;
    }
    if !usage_callbacks.is_empty() {
        flags |= FLAG_USAGE_CALLBACK;
    }
    if telemetry.is_some() {
        flags |= FLAG_TELEMETRY;
    }
    Ok((
        PipelineSnapshot {
            compiled,
            redaction_key,
            privacy,
            enabled_plugins,
            request_hooks,
            gateway_hooks,
            usage_callbacks,
            // Completion is best effort. Bound the number of retained prompt/reply pairs.
            finish_budget: Arc::new(tokio::sync::Semaphore::new(8)),
            telemetry,
        },
        flags,
    ))
}

fn report_activation_revision(root: &Path, plugin: &LoadedPlugin) -> Option<String> {
    if !plugin.record.enabled
        || plugin.manifest.schema_version != 2
        || plugin.manifest.runtime.kind != PluginRuntimeKind::NodeStdio
    {
        return None;
    }
    let activation = plugin.activation().ok()?;
    if activation.api.minor < 1
        || !plugin
            .manifest
            .capabilities
            .provider
            .as_ref()
            .is_some_and(|provider| !provider.provider_id.trim().is_empty())
        || !crate::plugin::negotiation::REPORT_CAPABILITIES
            .iter()
            .any(|capability| activation.accepted.contains(*capability))
    {
        return None;
    }
    let accounts = if plugin.allows("host.reports.accounts@1") {
        let scope = crate::plugin_host::store::account_report_scope(root, plugin).ok()?;
        crate::plugin_host::sha256_hex(&serde_json::to_vec(&scope).ok()?)
    } else {
        String::new()
    };
    Some(format!(
        "{}:{}:{accounts}",
        activation.install_revision, activation.grant_revision
    ))
}

async fn reconcile_report_activations(shared: &Arc<SharedState>) {
    if !shared.report_activation_enabled.load(Ordering::Acquire) {
        return;
    }
    // Serialize reconciliation so an older snapshot can never insert an
    // activation over a newer one; read the snapshot only after locking.
    let _reconcile = shared.report_reconcile.lock().await;
    if !shared.report_activation_enabled.load(Ordering::Acquire) {
        return;
    }
    let snapshot = shared.current_snapshot();
    let root = shared.root.clone();
    let Ok(desired) = tokio::task::spawn_blocking(move || {
        snapshot
            .enabled_plugins
            .iter()
            .filter_map(|(id, plugin)| {
                report_activation_revision(&root, plugin)
                    .map(|revision| (id.clone(), (plugin.clone(), revision)))
            })
            .collect::<HashMap<_, _>>()
    })
    .await
    else {
        return;
    };
    let stop: Vec<ActiveReportActivation> = {
        let mut active = shared
            .report_activations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stale: Vec<String> = active
            .iter()
            .filter(|(id, task)| {
                task.task.is_finished()
                    || desired
                        .get(*id)
                        .is_none_or(|(_, revision)| task.revision != *revision)
            })
            .map(|(id, _)| id.clone())
            .collect();
        stale
            .into_iter()
            .filter_map(|id| active.remove(&id))
            .collect()
    };
    for task in stop {
        task.stop().await;
    }
    for (id, (plugin, revision)) in desired {
        let mut active = shared
            .report_activations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let std::collections::hash_map::Entry::Vacant(entry) = active.entry(id) {
            let (stop, stop_rx) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(run_report_activation(shared.root.clone(), plugin, stop_rx));
            entry.insert(ActiveReportActivation {
                revision,
                stop,
                task,
            });
        }
    }
}

fn report_activation_still_current(root: &Path, plugin: &LoadedPlugin) -> bool {
    plugin.check_current(root).is_ok()
}

fn report_activation_restart_delay(restarts: u32) -> Duration {
    let shift = restarts.saturating_sub(1).min(3);
    Duration::from_millis(REPORT_ACTIVATION_RESTART_BACKOFF_MS.saturating_mul(1u64 << shift))
}

enum ActiveReportExit {
    Stopped,
    ProcessExited,
}

enum ReportActivationStep {
    Stopped,
    Restart,
}

async fn monitor_report_activation(
    root: &Path,
    plugin: &LoadedPlugin,
    activation: &ReportActivation,
    stop: &mut tokio::sync::oneshot::Receiver<()>,
) -> ActiveReportExit {
    let mut check = tokio::time::interval(REPORT_ACTIVATION_CHECK_INTERVAL);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    check.tick().await;
    loop {
        tokio::select! {
            _ = &mut *stop => return ActiveReportExit::Stopped,
            _ = check.tick() => {
                if !activation.is_alive().await {
                    return ActiveReportExit::ProcessExited;
                }
                let current_root = root.to_path_buf();
                let current_plugin = plugin.clone();
                let current = tokio::task::spawn_blocking(move || {
                    current_plugin.check_current(&current_root)
                })
                .await;
                if !matches!(current, Ok(Ok(()))) {
                    return ActiveReportExit::Stopped;
                }
            }
        }
    }
}

async fn run_report_activation_once(
    root: &Path,
    plugin: &LoadedPlugin,
    stop: &mut tokio::sync::oneshot::Receiver<()>,
) -> ReportActivationStep {
    if !report_activation_still_current(root, plugin) {
        return ReportActivationStep::Stopped;
    }
    let activation = match SHARED_SIDECAR_POOL.start_reporting(root, plugin).await {
        Ok(activation) => activation,
        Err(error) => {
            tracing::warn!(
                plugin_id = %plugin.manifest.id,
                error = %error,
                "native plugin reporting activation failed"
            );
            return if report_activation_still_current(root, plugin) {
                ReportActivationStep::Restart
            } else {
                ReportActivationStep::Stopped
            };
        }
    };
    let exit = monitor_report_activation(root, plugin, &activation, stop).await;
    let stale = !report_activation_still_current(root, plugin);
    SHARED_SIDECAR_POOL.stop_reporting(activation).await;
    if stale || matches!(exit, ActiveReportExit::Stopped) {
        // Stopped by shutdown or superseded by a newer installation/grant
        // revision: never restart over newer state.
        ReportActivationStep::Stopped
    } else {
        // Same installation and grant revision, but the child exited:
        // restart the activation a bounded number of times with backoff.
        ReportActivationStep::Restart
    }
}

async fn run_report_activation(
    root: PathBuf,
    plugin: LoadedPlugin,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    let mut restarts: u32 = 0;
    loop {
        if matches!(
            run_report_activation_once(&root, &plugin, &mut stop).await,
            ReportActivationStep::Stopped
        ) {
            break;
        }
        restarts = restarts.saturating_add(1);
        if restarts > REPORT_ACTIVATION_RESTART_LIMIT {
            break;
        }
        tokio::select! {
            _ = &mut stop => break,
            _ = tokio::time::sleep(report_activation_restart_delay(restarts)) => {}
        }
    }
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
    reconcile_report_activations(state).await;
}
