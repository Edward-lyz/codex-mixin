use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use bytes::Bytes;
use futures_util::{StreamExt, stream::BoxStream};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, JoinSet};

use super::{
    GatewayExecutor, UpstreamRouting,
    provider::{ProviderResponseRequest, stream_provider_response},
};
use crate::anthropic::{ContentBlock, Message, MessageRequest};
use crate::error::GatewayError;
use crate::gateway::{
    CacheShape, CacheShapeTracker, observe_upstream_cache_usage, record_provider_prefix,
};
use crate::protocol::sse::SseDecoder;
use crate::provider::ProviderRegistry;
use crate::upstream::UpstreamAccess;

// Keep the existing retry delay for busy AGY workers, not a global poll.
const AGY_DEFER_DELAY: Duration = Duration::from_secs(15);
// The tested contract keeps four slots: the AGY worker-yield test holds a seed
// target beside three busy sessions at once.
const MAX_SESSIONS: usize = 4;
/// Stored payloads are zstd-compressed, which keeps roughly 20-32 MiB of raw
/// request JSON in these 4 MiB.
const MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_RETAINED_STATUSES: usize = 8;
const WARMUP_PROMPT: &str = "Reply with exactly OK and do not use any tools.";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WarmupKind {
    ClaudeCode,
    Agy,
    Responses,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgyWarmupTransport {
    Cli,
    Http,
}

pub(crate) struct AgyWarmupRequest<'a> {
    pub(crate) request: Value,
    pub(crate) effort: Option<&'a str>,
    pub(crate) transport: AgyWarmupTransport,
}

pub(super) enum WarmupTerminal {
    Completed,
    Failed(String),
}

pub(super) struct WarmupStreamSummary {
    pub(super) terminal: WarmupTerminal,
    pub(super) cache_read: Option<u64>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct TargetKey {
    provider_id: String,
    model: String,
    kind: WarmupKind,
    session: String,
}

impl TargetKey {
    fn new(provider_id: &str, model: String, kind: WarmupKind, session: String) -> Self {
        Self {
            provider_id: provider_id.to_owned(),
            model,
            kind,
            session,
        }
    }
}

/// One request body serialized once and zstd-compressed. Keeping the parsed
/// AST would hold multi-megabyte `serde_json` trees (and their 640-byte map
/// nodes) for the whole warmup window; the live gateway only needs the bytes
/// again when a warmup job actually fires.
#[derive(Clone)]
struct EncodedPayload {
    compressed: Bytes,
    raw_len: usize,
}

impl EncodedPayload {
    fn compress(raw: Vec<u8>) -> Option<Self> {
        // Session selection still needs the original bytes, but an oversized
        // request will only retain its status. Avoid compressing it at all.
        let raw_len = raw.len();
        if raw_len > MAX_REQUEST_BYTES {
            return None;
        }
        // Keep level 1 for low latency on the real request path.
        let mut compressed = zstd::encode_all(raw.as_slice(), 1).ok()?;
        // The cache accounts for length, not spare capacity in the encoder.
        compressed.shrink_to_fit();
        Some(Self {
            compressed: Bytes::from(compressed),
            raw_len,
        })
    }

    fn decode<T: serde::de::DeserializeOwned>(&self) -> Option<T> {
        // These frames are local and immutable. Decode into one bounded buffer.
        let raw = zstd::bulk::decompress(self.compressed.as_ref(), self.raw_len).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    fn len(&self) -> usize {
        self.compressed.len()
    }
}

#[derive(Clone)]
enum StoredRequest {
    Claude(EncodedPayload),
    Agy(EncodedPayload),
    Responses(Box<EncodedResponsesRequest>),
}

impl StoredRequest {
    fn stored_bytes(&self) -> usize {
        match self {
            Self::Claude(payload) | Self::Agy(payload) => payload.len(),
            Self::Responses(request) => request.payload.len(),
        }
    }
}

#[derive(Clone)]
struct EncodedResponsesRequest {
    /// Serialized `(body, native_messages)` pair for the Responses payload.
    payload: EncodedPayload,
    catalog_slug: String,
    routing: Option<UpstreamRouting>,
    headers: HeaderMap,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WarmupStatus {
    pub(crate) provider_id: String,
    pub(crate) model: String,
    pub(crate) kind: WarmupKind,
    pub(crate) session: String,
    pub(crate) request_bytes: usize,
    pub(crate) stored_bytes: usize,
    pub(crate) skipped_too_large: bool,
    pub(crate) in_flight: bool,
    pub(crate) real_request_in_flight: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stopped_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_due_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at_ms: Option<u64>,
    pub(crate) last_real_request_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_run_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_error: Option<String>,
}

struct WarmupTarget {
    kind: WarmupKind,
    transport: Option<AgyWarmupTransport>,
    request: Option<StoredRequest>,
    effort: Option<String>,
    interval: Duration,
    next_due: Instant,
    expires_at: Instant,
    last_real_at_ms: u64,
    request_bytes: usize,
    stored_bytes: usize,
    skipped_too_large: bool,
    in_flight: bool,
    real_request_in_flight: bool,
    stopped_reason: Option<String>,
    active: bool,
    last_run_at_ms: Option<u64>,
    last_cache_read_tokens: Option<u64>,
    last_error: Option<String>,
    generation: u64,
    last_touch: u64,
    abort: Option<AbortHandle>,
}

impl WarmupTarget {
    fn release_payload(&mut self) {
        self.request = None;
        self.stored_bytes = 0;
    }
}

struct RetainedStatus {
    status: WarmupStatus,
    last_touch: u64,
}

#[derive(Default)]
struct WarmupState {
    targets: HashMap<TargetKey, WarmupTarget>,
    retained: HashMap<TargetKey, RetainedStatus>,
    next_generation: u64,
    next_touch: u64,
}

struct WarmupJob {
    key: TargetKey,
    generation: u64,
    kind: WarmupKind,
    transport: Option<AgyWarmupTransport>,
    request: StoredRequest,
    effort: Option<String>,
    started_at: Instant,
    expires_at: Instant,
    interval: Duration,
}

enum WarmupRunResult {
    CacheRead(u64),
    CacheMiss,
    Unavailable(String),
    Failed(String),
    Expired,
    Deferred,
}

impl From<WarmupStreamSummary> for WarmupRunResult {
    fn from(summary: WarmupStreamSummary) -> Self {
        match summary.terminal {
            WarmupTerminal::Completed => match summary.cache_read {
                Some(0) => WarmupRunResult::CacheMiss,
                Some(tokens) => WarmupRunResult::CacheRead(tokens),
                None => WarmupRunResult::Unavailable(
                    "provider did not report cache usage for the warmup".to_owned(),
                ),
            },
            WarmupTerminal::Failed(error) => WarmupRunResult::Failed(error),
        }
    }
}

pub(crate) struct WarmupManager {
    config: Arc<crate::config::GatewayConfig>,
    providers: Arc<ProviderRegistry>,
    upstream: Arc<UpstreamAccess>,
    cache_shapes: Arc<CacheShapeTracker>,
    agy_warmup_active: Arc<AtomicBool>,
    schedule_changed: Arc<Notify>,
    state: Arc<Mutex<WarmupState>>,
}

pub(crate) struct RealRequestGuard {
    manager: Arc<WarmupManager>,
    key: TargetKey,
    generation: u64,
    started_at: Instant,
    completed: bool,
}

impl RealRequestGuard {
    pub(crate) fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for RealRequestGuard {
    fn drop(&mut self) {
        self.manager.finish_real_request(
            &self.key,
            self.generation,
            self.started_at,
            self.completed,
        );
    }
}

struct AgyWarmupRunGuard {
    manager: Arc<WarmupManager>,
}

impl Drop for AgyWarmupRunGuard {
    fn drop(&mut self) {
        self.manager
            .agy_warmup_active
            .store(false, Ordering::Release);
    }
}

impl WarmupManager {
    pub(crate) fn new(
        config: Arc<crate::config::GatewayConfig>,
        providers: Arc<ProviderRegistry>,
        upstream: Arc<UpstreamAccess>,
        cache_shapes: Arc<CacheShapeTracker>,
    ) -> Self {
        Self {
            config,
            providers,
            upstream,
            cache_shapes,
            agy_warmup_active: Arc::default(),
            schedule_changed: Arc::default(),
            state: Arc::default(),
        }
    }

    /// An opted-in replay may contain the entire original request. Only keep
    /// its timer, payload and outstanding real-turn guard when every possible
    /// replay owner and the global execution policy are unchanged.
    pub(super) fn inherit_compatible_targets(
        &mut self,
        old: &Self,
        unchanged: &std::collections::HashSet<String>,
    ) {
        fn global(config: &crate::config::GatewayConfig) -> crate::config::GatewayConfig {
            let mut view = config.clone();
            view.providers.clear();
            view
        }
        let owners_unchanged = self
            .config
            .providers
            .iter()
            .chain(&old.config.providers)
            .chain(self.config.default_openai_provider())
            .chain(old.config.default_openai_provider())
            .filter(|p| p.enabled && p.cache_warmup_policy().is_some_and(|w| w.enabled))
            .all(|p| unchanged.contains(&p.id));
        if owners_unchanged && global(&self.config) == global(&old.config) {
            self.state = old.state.clone();
            self.agy_warmup_active = old.agy_warmup_active.clone();
            // Outstanding real-request guards still notify the old manager.
            self.schedule_changed = old.schedule_changed.clone();
        } else {
            let count = old
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .targets
                .len();
            if count != 0 {
                tracing::info!(
                    targets = count,
                    "configuration changed; discarded pending cache warmups until the next real request"
                );
            }
        }
    }

    fn definition(&self, provider_id: &str) -> Option<&crate::provider::ProviderDefinition> {
        self.config
            .default_openai_provider()
            .filter(|provider| provider.id == provider_id)
            .or_else(|| {
                self.providers
                    .provider(provider_id)
                    .map(crate::provider::ProviderRuntime::definition)
            })
    }

    pub(crate) fn note_official(
        self: &Arc<Self>,
        body: &Value,
        upstream_model_id: &str,
        catalog_slug: &str,
        headers: &HeaderMap,
    ) -> Option<RealRequestGuard> {
        let definition = self.config.default_openai_provider()?;
        if !definition
            .cache_warmup_policy()
            .is_some_and(|policy| policy.enabled)
            || super::router::is_codex_thread_title(headers, body).unwrap_or_default()
        {
            return None;
        }
        let routing = super::stable_session_routing(headers, body).ok().flatten();
        self.store_responses(
            body,
            (&definition.id, upstream_model_id, catalog_slug),
            routing.as_ref(),
            headers,
            None,
        )
    }

    pub(crate) fn note_claude(
        self: &Arc<Self>,
        provider_id: &str,
        session: Option<&str>,
        request: &MessageRequest,
        started_at: Instant,
    ) -> Option<RealRequestGuard> {
        let kind = WarmupKind::ClaudeCode;
        if !self.warmup_enabled(provider_id) {
            self.retire_disabled(provider_id, &request.model, kind, session);
            return None;
        }
        // Serialize once: the bytes select the anonymous session and carry the
        // payload, so a disabled warmup never clones the request AST and an
        // enabled one only keeps the compressed copy.
        let raw = serde_json::to_vec(request);
        let request_bytes = raw
            .as_ref()
            .map_or(MAX_REQUEST_BYTES.saturating_add(1), Vec::len);
        let key = TargetKey::new(
            provider_id,
            request.model.clone(),
            kind,
            session_key(session, raw.as_ref().ok().map(Vec::as_slice)),
        );
        let stored = raw
            .ok()
            .and_then(EncodedPayload::compress)
            .map(StoredRequest::Claude);
        self.note(key, stored, request_bytes, None, None, started_at)
    }

    pub(crate) fn note_agy(
        self: &Arc<Self>,
        provider_id: &str,
        session: Option<&str>,
        model: &str,
        warmup: AgyWarmupRequest<'_>,
        started_at: Instant,
    ) -> Option<RealRequestGuard> {
        let kind = WarmupKind::Agy;
        if !self.warmup_enabled(provider_id) {
            self.retire_disabled(provider_id, model, kind, session);
            return None;
        }
        let raw = serde_json::to_vec(&warmup.request);
        let request_bytes = raw
            .as_ref()
            .map_or(MAX_REQUEST_BYTES.saturating_add(1), Vec::len);
        let key = TargetKey::new(
            provider_id,
            model.to_owned(),
            kind,
            session_key(session, raw.as_ref().ok().map(Vec::as_slice)),
        );
        let stored = raw
            .ok()
            .and_then(EncodedPayload::compress)
            .map(StoredRequest::Agy);
        self.note(
            key,
            stored,
            request_bytes,
            warmup.effort.map(str::to_owned),
            Some(warmup.transport),
            started_at,
        )
    }

    pub(crate) fn note_responses(
        self: &Arc<Self>,
        request: &ProviderResponseRequest<'_>,
    ) -> Option<RealRequestGuard> {
        self.store_responses(
            request.body,
            (
                request.provider_id,
                request.upstream_model_id,
                request.catalog_slug,
            ),
            request.routing,
            request.headers,
            request.native_messages,
        )
    }

    fn store_responses(
        self: &Arc<Self>,
        body: &Value,
        (provider_id, model, catalog_slug): (&str, &str, &str),
        routing: Option<&UpstreamRouting>,
        request_headers: &HeaderMap,
        native_messages: Option<&(MessageRequest, Value)>,
    ) -> Option<RealRequestGuard> {
        if body
            .get("previous_response_id")
            .is_some_and(|id| !id.is_null())
        {
            return None;
        }
        let started_at = Instant::now();
        let session = routing
            .map(|routing| routing.session_id.as_str())
            .filter(|session| !session.is_empty());
        if !self.warmup_enabled(provider_id) {
            self.retire_disabled(provider_id, model, WarmupKind::Responses, session);
            return None;
        }
        let raw = serde_json::to_vec(&(body, native_messages));
        let request_bytes = raw
            .as_ref()
            .map_or(MAX_REQUEST_BYTES.saturating_add(1), Vec::len);
        let key = TargetKey::new(
            provider_id,
            model.to_owned(),
            WarmupKind::Responses,
            session_key(session, raw.as_ref().ok().map(Vec::as_slice)),
        );
        let stored = raw.ok().and_then(EncodedPayload::compress).map(|payload| {
            let mut headers = HeaderMap::new();
            for name in [
                "thread-id",
                "session-id",
                "session_id",
                "x-session-id",
                "anthropic-beta",
            ] {
                for value in request_headers.get_all(name) {
                    headers.append(name, value.clone());
                }
            }
            StoredRequest::Responses(Box::new(EncodedResponsesRequest {
                payload,
                catalog_slug: catalog_slug.to_owned(),
                routing: routing.cloned(),
                headers,
            }))
        });
        self.note(key, stored, request_bytes, None, None, started_at)
    }

    fn warmup_enabled(&self, provider_id: &str) -> bool {
        self.definition(provider_id)
            .and_then(crate::provider::ProviderDefinition::cache_warmup_policy)
            .is_some_and(|policy| policy.enabled)
    }

    /// Drops a payload kept for this session while warmup was still enabled.
    /// The fast path returns without scanning when nothing is retained.
    fn retire_disabled(
        &self,
        provider_id: &str,
        model: &str,
        kind: WarmupKind,
        session: Option<&str>,
    ) {
        let session = session.filter(|session| !session.is_empty());
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.targets.is_empty() {
            return;
        }
        let stale = state
            .targets
            .keys()
            .filter(|key| {
                let session_matches = match session {
                    Some(session) => key.session == session,
                    None => key.session.starts_with("anonymous:"),
                };
                key.provider_id == provider_id
                    && key.model == model
                    && key.kind == kind
                    && session_matches
            })
            .cloned()
            .collect::<Vec<_>>();
        for key in stale {
            if let Some(target) = state.targets.remove(&key)
                && let Some(abort) = target.abort
            {
                abort.abort();
            }
        }
    }

    fn note(
        self: &Arc<Self>,
        key: TargetKey,
        request: Option<StoredRequest>,
        request_bytes: usize,
        effort: Option<String>,
        transport: Option<AgyWarmupTransport>,
        started_at: Instant,
    ) -> Option<RealRequestGuard> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.retained.remove(&key);
        let previous = state.targets.remove(&key);
        let abort = previous.as_ref().and_then(|target| target.abort.clone());
        if let Some(abort) = abort {
            abort.abort();
        }
        // Re-check under the lock: configuration may have changed while the
        // payload was being compressed outside it.
        let policy = self
            .definition(&key.provider_id)
            .and_then(crate::provider::ProviderDefinition::cache_warmup_policy)
            .filter(|policy| policy.enabled)?;
        state.next_generation = state.next_generation.saturating_add(1);
        let generation = state.next_generation;
        state.next_touch = state.next_touch.saturating_add(1);
        let last_touch = state.next_touch;
        let interval = Duration::from_secs(policy.interval_seconds.max(1));
        let next_due = started_at.checked_add(interval).unwrap_or(started_at);
        let expires_at = started_at
            .checked_add(Duration::from_secs(policy.max_duration_seconds.max(1)))
            .unwrap_or(started_at);
        // Enforce the admission limit here too, independently of the encoder.
        let request = request.filter(|_| request_bytes <= MAX_REQUEST_BYTES);
        let skipped_too_large = request.is_none();
        let stored_bytes = request.as_ref().map_or(0, StoredRequest::stored_bytes);
        let mut target = WarmupTarget {
            kind: key.kind,
            transport,
            stored_bytes,
            request,
            effort,
            interval,
            next_due,
            expires_at,
            last_real_at_ms: unix_millis(),
            request_bytes,
            skipped_too_large,
            in_flight: false,
            real_request_in_flight: !skipped_too_large,
            stopped_reason: None,
            active: false,
            last_run_at_ms: None,
            last_cache_read_tokens: None,
            last_error: None,
            generation,
            last_touch,
            abort: None,
        };
        if skipped_too_large {
            target.release_payload();
            target.real_request_in_flight = false;
            target.last_error = Some(format!(
                "request exceeds the {} MiB warmup limit",
                MAX_REQUEST_BYTES / (1024 * 1024)
            ));
            retain_target(&mut state, key, target);
            return None;
        }
        insert_target(&mut state, key.clone(), target);
        if state
            .targets
            .get(&key)
            .is_some_and(|target| target.request.is_some() && target.real_request_in_flight)
        {
            Some(RealRequestGuard {
                manager: Arc::clone(self),
                key,
                generation,
                started_at,
                completed: false,
            })
        } else {
            None
        }
    }

    pub(crate) fn track_real_stream<E: Send + 'static>(
        &self,
        stream: BoxStream<'static, Result<Bytes, E>>,
        guard: Option<RealRequestGuard>,
    ) -> BoxStream<'static, Result<Bytes, E>> {
        if guard.is_none() {
            return stream;
        }
        Box::pin(async_stream::stream! {
            let mut guard = guard;
            let mut decoder = SseDecoder::default();
            let mut terminal = None;
            tokio::pin!(stream);
            while let Some(item) = stream.next().await {
                if let Ok(bytes) = &item {
                    for event in decoder.push(bytes) {
                        if event.data == "[DONE]" {
                            if terminal.is_none() {
                                terminal = Some(WarmupTerminal::Completed);
                            }
                            continue;
                        }
                        let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
                            continue;
                        };
                        if let Some(status) = terminal_status(event.event.as_deref(), &value) {
                            apply_terminal(&mut terminal, status);
                        }
                    }
                }
                if let Some(guard) = guard.as_mut() {
                    guard.completed = matches!(terminal, Some(WarmupTerminal::Completed));
                }
                yield item;
            }
        })
    }

    pub(crate) fn snapshot(&self) -> Vec<WarmupStatus> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let mut statuses = state
            .targets
            .iter()
            .map(|(key, target)| status_for(key, target, now))
            .collect::<Vec<_>>();
        statuses.extend(state.retained.values().map(|entry| entry.status.clone()));
        statuses.sort_by(|left, right| {
            (
                left.provider_id.as_str(),
                left.kind.as_str(),
                left.session.as_str(),
                left.model.as_str(),
            )
                .cmp(&(
                    right.provider_id.as_str(),
                    right.kind.as_str(),
                    right.session.as_str(),
                    right.model.as_str(),
                ))
        });
        statuses
    }

    pub(crate) async fn run(
        self: Arc<Self>,
        executor: Arc<GatewayExecutor>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut tasks = JoinSet::new();
        loop {
            if *shutdown.borrow() {
                break;
            }
            while tasks.try_join_next().is_some() {}
            // Always scan on startup: a reconfigured scheduler shares Notify
            // with its predecessor, which may have consumed the last permit.
            let next = self.claim_due(&executor, &mut tasks);
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                _ = self.schedule_changed.notified() => {}
                _ = async {
                    if let Some(deadline) = next {
                        tokio::time::sleep_until(deadline.into()).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        // Only the outgoing timer owned jobs; its successor starts after this
        // join. A cancelled replay must not remain in flight or be sent twice.
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for target in state.targets.values_mut().filter(|t| t.in_flight) {
            target.in_flight = false;
            target.next_due = now.checked_add(target.interval).unwrap_or(now);
        }
    }

    fn claim_due(
        self: &Arc<Self>,
        executor: &Arc<GatewayExecutor>,
        tasks: &mut JoinSet<()>,
    ) -> Option<Instant> {
        let now = Instant::now();
        let mut next = None;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut retired = Vec::new();
        for (key, target) in &mut state.targets {
            if !target.active
                || target.request.is_none()
                || target.in_flight
                || target.real_request_in_flight
            {
                continue;
            }
            if target.stopped_reason.is_some() {
                continue;
            }
            let provider = self.definition(&key.provider_id);
            if provider.is_none_or(|provider| {
                !provider.enabled
                    || provider
                        .cache_warmup_policy()
                        .is_none_or(|policy| !policy.enabled)
            }) {
                target.release_payload();
                target.stopped_reason = Some("provider unavailable".to_owned());
                retired.push((key.clone(), target.generation));
                continue;
            }
            if now >= target.expires_at {
                target.release_payload();
                target.stopped_reason = Some("warmup duration elapsed".to_owned());
                retired.push((key.clone(), target.generation));
                continue;
            }
            if now < target.next_due {
                let deadline = target.next_due.min(target.expires_at);
                next = Some(next.map_or(deadline, |other: Instant| other.min(deadline)));
                continue;
            }
            let Some(request) = target.request.clone() else {
                continue;
            };
            target.in_flight = true;
            let job = WarmupJob {
                key: key.clone(),
                generation: target.generation,
                kind: target.kind,
                transport: target.transport,
                request,
                effort: target.effort.clone(),
                started_at: now,
                expires_at: target.expires_at,
                interval: target.interval,
            };
            let manager = Arc::clone(self);
            let executor = Arc::clone(executor);
            let abort = tasks.spawn(async move {
                manager.run_job(&executor, job).await;
            });
            target.abort = Some(abort);
        }
        drop(state);
        for (key, generation) in retired {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            retire_target(&mut state, &key, generation);
        }
        next
    }

    async fn run_job(self: Arc<Self>, executor: &GatewayExecutor, job: WarmupJob) {
        let _agy_guard = if job.kind == WarmupKind::Agy {
            if self
                .agy_warmup_active
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                self.finish_job(job, WarmupRunResult::Deferred);
                return;
            }
            Some(AgyWarmupRunGuard {
                manager: Arc::clone(&self),
            })
        } else {
            None
        };
        let deadline = tokio::time::Instant::from_std(job.expires_at);
        let result = match tokio::time::timeout_at(deadline, self.execute_job(executor, &job)).await
        {
            Ok(result) => result,
            Err(_) => WarmupRunResult::Expired,
        };
        self.finish_job(job, result);
    }

    async fn execute_job(&self, executor: &GatewayExecutor, job: &WarmupJob) -> WarmupRunResult {
        if let StoredRequest::Responses(request) = &job.request {
            let Some((mut body, mut native_messages)) = request
                .payload
                .decode::<(Value, Option<(MessageRequest, Value)>)>()
            else {
                return WarmupRunResult::Failed(
                    "stored warmup request could not be decoded".to_owned(),
                );
            };
            if let Some(Value::String(input)) = body.get("input") {
                body["input"] =
                    serde_json::json!([{"type":"message","role":"user","content":input}]);
            }
            let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
                return WarmupRunResult::Failed("warmup request has no input array".to_owned());
            };
            input.push(serde_json::json!({
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": WARMUP_PROMPT}]
            }));
            body["stream"] = Value::Bool(true);
            body["store"] = Value::Bool(false);
            body["max_output_tokens"] = serde_json::json!(16);
            if body
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| !tools.is_empty())
            {
                body["tool_choice"] = serde_json::json!("none");
            }
            if let Some((native, original)) = native_messages.as_mut() {
                native.tool_choice = Some(serde_json::json!({"type":"none"}));
                original["tool_choice"] = serde_json::json!({"type":"none"});
            }
            let stream = if self
                .config
                .default_openai_provider()
                .is_some_and(|provider| provider.id == job.key.provider_id)
            {
                match executor.default_responses_endpoint() {
                    Ok(endpoint) => executor
                        .stream_official(&endpoint, &job.key.model, &request.headers, body)
                        .await
                        .map(|(stream, _)| stream),
                    Err(error) => Err(error),
                }
            } else {
                stream_provider_response(
                    executor,
                    ProviderResponseRequest {
                        body: &mut body,
                        catalog_slug: &request.catalog_slug,
                        provider_id: &job.key.provider_id,
                        upstream_model_id: &job.key.model,
                        routing: request.routing.as_ref(),
                        downstream_model: None,
                        headers: &request.headers,
                        native_messages: native_messages.as_ref(),
                        authorized_control_plane: true,
                    },
                )
                .await
            };
            return match stream {
                Ok(stream) => WarmupRunResult::from(consume_warmup_stream(stream).await),
                Err(error) => WarmupRunResult::Failed(error_text(error)),
            };
        }
        let Some(provider) = self.providers.provider(&job.key.provider_id) else {
            return WarmupRunResult::Failed("provider is no longer available".to_owned());
        };
        let (stream, observation) = match (&job.request, job.kind) {
            (StoredRequest::Claude(payload), WarmupKind::ClaudeCode) => {
                let Some(mut replay) = payload.decode::<MessageRequest>() else {
                    return WarmupRunResult::Failed(
                        "stored warmup request could not be decoded".to_owned(),
                    );
                };
                replay.messages.push(Message {
                    role: "user".to_owned(),
                    content: vec![ContentBlock::Text {
                        text: WARMUP_PROMPT.to_owned(),
                    }],
                });
                replay.max_tokens = 16;
                let stream = match self
                    .upstream
                    .send_claude_code(provider, &replay, None)
                    .await
                {
                    Ok(stream) => stream,
                    Err(error) => return WarmupRunResult::Failed(error_text(error)),
                };
                let observation = record_provider_prefix(
                    &self.cache_shapes,
                    provider.id(),
                    replay.model.as_str(),
                    replay.model.as_str(),
                    None,
                    "cache-warmup",
                    CacheShape::from_anthropic(&replay),
                );
                (stream, observation)
            }
            (StoredRequest::Agy(payload), WarmupKind::Agy) => {
                let Some(mut replay) = payload.decode::<Value>() else {
                    return WarmupRunResult::Failed(
                        "stored warmup request could not be decoded".to_owned(),
                    );
                };
                // The live-session path submits WARMUP_PROMPT through the TUI,
                // so it needs the request as the client sent it.
                let original = replay.clone();
                let has_wrapped_request = replay.get("request").is_some_and(Value::is_object);
                let contents = if has_wrapped_request {
                    replay["request"].get_mut("contents")
                } else {
                    replay.get_mut("contents")
                }
                .and_then(Value::as_array_mut);
                let Some(contents) = contents else {
                    return WarmupRunResult::Failed(
                        "AGY warmup request has no contents array".to_owned(),
                    );
                };
                contents.push(serde_json::json!({
                    "role": "user",
                    "parts": [{"text": WARMUP_PROMPT}]
                }));
                let generation_config = if has_wrapped_request {
                    &mut replay["request"]["generationConfig"]
                } else {
                    &mut replay["generationConfig"]
                };
                if !generation_config.is_object() {
                    *generation_config = serde_json::json!({});
                }
                if let Some(generation_config) = generation_config.as_object_mut() {
                    generation_config.insert("maxOutputTokens".to_owned(), serde_json::json!(16));
                }
                let stream = match job.transport {
                    Some(AgyWarmupTransport::Cli) => {
                        let Some(permit) = self.upstream.reserve_agy_warmup() else {
                            return WarmupRunResult::Deferred;
                        };
                        match self
                            .upstream
                            .warm_resumed_gemini_reserved(
                                provider,
                                job.key.model.as_str(),
                                &original,
                                job.effort.as_deref(),
                                &job.key.session,
                                WARMUP_PROMPT,
                                permit,
                            )
                            .await
                        {
                            Some(result) => result,
                            None => {
                                // No matching resident session: fall back to
                                // the historical new-session replay.
                                let Some(permit) = self.upstream.reserve_agy_warmup() else {
                                    return WarmupRunResult::Deferred;
                                };
                                self.upstream
                                    .send_resumed_gemini_reserved(
                                        provider,
                                        job.key.model.as_str(),
                                        replay.clone(),
                                        job.effort.as_deref(),
                                        None,
                                        permit,
                                    )
                                    .await
                            }
                        }
                    }
                    Some(AgyWarmupTransport::Http) => self
                        .upstream
                        .send_gemini_http(
                            provider,
                            job.key.model.as_str(),
                            job.key.model.as_str(),
                            None,
                            replay.clone(),
                        )
                        .await
                        .map(|response| response.bytes_stream().boxed()),
                    None => {
                        return WarmupRunResult::Failed(
                            "AGY warmup request has no transport".to_owned(),
                        );
                    }
                };
                let stream = match stream {
                    Ok(stream) => stream,
                    Err(error) => return WarmupRunResult::Failed(error_text(error)),
                };
                let observation = record_provider_prefix(
                    &self.cache_shapes,
                    provider.id(),
                    job.key.model.as_str(),
                    job.key.model.as_str(),
                    None,
                    "cache-warmup",
                    CacheShape::from_gemini(replay.get("request").unwrap_or(&replay)),
                );
                (stream, observation)
            }
            _ => {
                return WarmupRunResult::Failed(
                    "warmup request kind does not match provider".to_owned(),
                );
            }
        };
        let summary =
            consume_warmup_stream(observe_upstream_cache_usage(stream, observation)).await;
        WarmupRunResult::from(summary)
    }

    fn finish_job(&self, job: WarmupJob, result: WarmupRunResult) {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(target) = state.targets.get_mut(&job.key) else {
            return;
        };
        if target.generation != job.generation {
            return;
        }
        target.in_flight = false;
        target.abort = None;
        target.last_run_at_ms = Some(unix_millis());
        let retire = match result {
            WarmupRunResult::CacheRead(cache_read) => {
                target.last_cache_read_tokens = Some(cache_read);
                target.last_error = None;
                target.stopped_reason = None;
                if now >= target.expires_at {
                    target.release_payload();
                    target.stopped_reason = Some("warmup duration elapsed".to_owned());
                    true
                } else {
                    target.next_due = job
                        .started_at
                        .checked_add(job.interval)
                        .unwrap_or(now)
                        .max(now);
                    false
                }
            }
            WarmupRunResult::CacheMiss => {
                target.last_cache_read_tokens = Some(0);
                target.last_error = None;
                target.stopped_reason =
                    Some("cache miss; waiting for the next real request".to_owned());
                target.release_payload();
                true
            }
            WarmupRunResult::Unavailable(reason) => {
                target.last_error = Some(reason);
                target.next_due = now.checked_add(target.interval).unwrap_or(now);
                false
            }
            WarmupRunResult::Failed(reason) => {
                target.last_error = Some(reason);
                target.next_due = now.checked_add(target.interval).unwrap_or(now);
                false
            }
            WarmupRunResult::Expired => {
                target.last_error = Some("warmup duration elapsed".to_owned());
                target.stopped_reason = Some("warmup duration elapsed".to_owned());
                target.release_payload();
                true
            }
            WarmupRunResult::Deferred => {
                target.last_error = Some("postponed while real AGY workers are busy".to_owned());
                target.next_due = now.checked_add(AGY_DEFER_DELAY).unwrap_or(now);
                false
            }
        };
        if retire {
            drop(state);
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            retire_target(&mut state, &job.key, job.generation);
        } else {
            // Publish the new deadline independently of task cleanup.
            drop(state);
            self.schedule_changed.notify_one();
        }
    }

    fn finish_real_request(
        &self,
        key: &TargetKey,
        generation: u64,
        started_at: Instant,
        completed: bool,
    ) {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(target) = state.targets.get_mut(key) else {
            return;
        };
        if target.generation != generation {
            return;
        }
        if completed {
            target.real_request_in_flight = false;
            target.active = true;
            target.next_due = started_at
                .checked_add(target.interval)
                .unwrap_or(now)
                .max(now);
            if now >= target.expires_at {
                target.release_payload();
                target.stopped_reason = Some("warmup duration elapsed".to_owned());
                drop(state);
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                retire_target(&mut state, key, generation);
            } else {
                // One scheduler scans every target. A permit also covers a
                // completion between its scan and awaiting the next deadline.
                self.schedule_changed.notify_one();
            }
        } else {
            target.release_payload();
            target.stopped_reason = Some("real request did not complete successfully".to_owned());
            drop(state);
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            retire_target(&mut state, key, generation);
        }
    }
}

impl WarmupKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Agy => "agy",
            Self::Responses => "responses",
        }
    }
}

pub(super) async fn consume_warmup_stream<S, E>(stream: S) -> WarmupStreamSummary
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, E>>,
{
    tokio::pin!(stream);
    let mut decoder = SseDecoder::default();
    let mut response_bytes = 0_usize;
    let mut cache_read = None;
    let mut terminal = None;
    loop {
        let Some(chunk) = stream.next().await else {
            break;
        };
        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(_) => {
                terminal = Some(WarmupTerminal::Failed(
                    "warmup stream was interrupted".to_owned(),
                ));
                break;
            }
        };
        response_bytes = response_bytes.saturating_add(bytes.len());
        if response_bytes > MAX_RESPONSE_BYTES {
            terminal = Some(WarmupTerminal::Failed(
                "warmup response exceeds 1 MiB".to_owned(),
            ));
            break;
        }
        for event in decoder.push(&bytes) {
            if event.data == "[DONE]" {
                if terminal.is_none() {
                    terminal = Some(WarmupTerminal::Completed);
                }
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
                continue;
            };
            if let Some(tokens) = cache_read_tokens(&value) {
                cache_read = Some(cache_read.map_or(tokens, |current: u64| current.max(tokens)));
            }
            if let Some(status) = terminal_status(event.event.as_deref(), &value) {
                apply_terminal(&mut terminal, status);
            }
        }
    }
    WarmupStreamSummary {
        terminal: terminal.unwrap_or_else(|| {
            WarmupTerminal::Failed("warmup stream ended before a terminal response".to_owned())
        }),
        cache_read,
    }
}

fn apply_terminal(terminal: &mut Option<WarmupTerminal>, status: WarmupTerminal) {
    match status {
        WarmupTerminal::Failed(_) => *terminal = Some(status),
        WarmupTerminal::Completed if !matches!(terminal, Some(WarmupTerminal::Failed(_))) => {
            *terminal = Some(status);
        }
        WarmupTerminal::Completed => {}
    }
}

fn terminal_status(event: Option<&str>, value: &Value) -> Option<WarmupTerminal> {
    let event_type = value.get("type").and_then(Value::as_str);
    let is = |kind: &str| event == Some(kind) || event_type == Some(kind);
    if is("error") || is("response.failed") {
        return Some(WarmupTerminal::Failed(
            value
                .pointer("/error/message")
                .or_else(|| value.pointer("/response/error/message"))
                .and_then(Value::as_str)
                .unwrap_or("warmup stream reported an error")
                .to_owned(),
        ));
    }
    if is("response.incomplete") {
        if value
            .pointer("/response/incomplete_details/reason")
            .and_then(Value::as_str)
            == Some("max_output_tokens")
        {
            return Some(WarmupTerminal::Completed);
        }
        return Some(WarmupTerminal::Failed(
            value
                .pointer("/error/message")
                .or_else(|| value.pointer("/response/error/message"))
                .and_then(Value::as_str)
                .unwrap_or("warmup response did not complete")
                .to_owned(),
        ));
    }
    if is("message_stop") || is("response.completed") {
        return Some(WarmupTerminal::Completed);
    }
    value
        .get("candidates")
        .and_then(Value::as_array)
        .is_some_and(|candidates| {
            candidates.iter().any(|candidate| {
                candidate
                    .get("finishReason")
                    .is_some_and(|reason| !reason.is_null())
            })
        })
        .then_some(WarmupTerminal::Completed)
}

fn cache_read_tokens(value: &Value) -> Option<u64> {
    let mut found = None;
    visit_cache_tokens(value, &mut found);
    found
}

fn visit_cache_tokens(value: &Value, found: &mut Option<u64>) {
    match value {
        Value::Object(object) => {
            for (name, value) in object {
                if matches!(
                    name.as_str(),
                    "cache_read_input_tokens"
                        | "cachedContentTokenCount"
                        | "cache_read_tokens"
                        | "cached_tokens"
                ) && let Some(tokens) = value.as_u64()
                {
                    *found = Some(found.map_or(tokens, |current| current.max(tokens)));
                }
                visit_cache_tokens(value, found);
            }
        }
        Value::Array(values) => {
            for value in values {
                visit_cache_tokens(value, found);
            }
        }
        _ => {}
    }
}

fn insert_target(state: &mut WarmupState, key: TargetKey, target: WarmupTarget) {
    while state.targets.len() >= MAX_SESSIONS {
        evict_oldest(state);
    }
    let mut total = state
        .targets
        .values()
        .map(|target| target.stored_bytes)
        .sum::<usize>();
    while total.saturating_add(target.stored_bytes) > MAX_TOTAL_BYTES && !state.targets.is_empty() {
        evict_oldest(state);
        total = state
            .targets
            .values()
            .map(|target| target.stored_bytes)
            .sum::<usize>();
    }
    state.targets.insert(key, target);
}

fn status_for(key: &TargetKey, target: &WarmupTarget, now: Instant) -> WarmupStatus {
    let due = target.active
        && target.request.is_some()
        && target.stopped_reason.is_none()
        && !target.real_request_in_flight;
    WarmupStatus {
        provider_id: key.provider_id.clone(),
        model: key.model.clone(),
        kind: key.kind,
        session: session_display(&key.session),
        request_bytes: target.request_bytes,
        stored_bytes: target.stored_bytes,
        skipped_too_large: target.skipped_too_large,
        in_flight: target.in_flight,
        real_request_in_flight: target.real_request_in_flight,
        stopped_reason: target.stopped_reason.clone(),
        next_due_at_ms: due.then(|| wall_ms_after(now, target.next_due)),
        expires_at_ms: due.then(|| wall_ms_after(now, target.expires_at)),
        last_real_request_at_ms: target.last_real_at_ms,
        last_run_at_ms: target.last_run_at_ms,
        last_cache_read_tokens: target.last_cache_read_tokens,
        last_error: target.last_error.clone(),
    }
}

fn retain_target(state: &mut WarmupState, key: TargetKey, target: WarmupTarget) {
    let status = status_for(&key, &target, Instant::now());
    while state.retained.len() >= MAX_RETAINED_STATUSES {
        let Some(oldest) = state
            .retained
            .iter()
            .min_by_key(|(_, entry)| entry.last_touch)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        state.retained.remove(&oldest);
    }
    state.retained.insert(
        key,
        RetainedStatus {
            status,
            last_touch: target.last_touch,
        },
    );
}

fn retire_target(state: &mut WarmupState, key: &TargetKey, generation: u64) {
    let Some(target) = state.targets.get(key) else {
        return;
    };
    if target.generation != generation {
        return;
    }
    let Some(mut target) = state.targets.remove(key) else {
        return;
    };
    if let Some(abort) = target.abort.take() {
        abort.abort();
    }
    retain_target(state, key.clone(), target);
}

fn evict_oldest(state: &mut WarmupState) {
    let Some(oldest) = state
        .targets
        .iter()
        .min_by_key(|(_, target)| target.last_touch)
        .map(|(key, _)| key.clone())
    else {
        return;
    };
    if let Some(target) = state.targets.remove(&oldest)
        && let Some(abort) = target.abort
    {
        abort.abort();
    }
}

fn session_key(session: Option<&str>, serialized: Option<&[u8]>) -> String {
    if let Some(session) = session.filter(|session| !session.is_empty()) {
        return session.to_owned();
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serialized.unwrap_or_default().hash(&mut hasher);
    format!("anonymous:{:016x}", hasher.finish())
}

fn session_display(session: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    session.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn wall_ms_after(now: Instant, target: Instant) -> u64 {
    let remaining = target.saturating_duration_since(now).as_millis() as u64;
    unix_millis().saturating_add(remaining)
}

fn error_text(error: GatewayError) -> String {
    error.to_string()
}
