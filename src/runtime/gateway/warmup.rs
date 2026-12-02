use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinSet};

use crate::anthropic::{ContentBlock, Message, MessageRequest};
use crate::error::GatewayError;
use crate::gateway::{
    CacheShape, CacheShapeTracker, observe_upstream_cache_usage, record_provider_prefix,
};
use crate::protocol::ResponseStream;
use crate::protocol::sse::SseDecoder;
use crate::provider::ProviderRegistry;
use crate::upstream::UpstreamAccess;

const TICK_INTERVAL: Duration = Duration::from_secs(15);
const MAX_SESSIONS: usize = 4;
const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_RETAINED_STATUSES: usize = 8;
const WARMUP_PROMPT: &str = "Reply with exactly OK and do not use any tools.";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WarmupKind {
    ClaudeCode,
    Agy,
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
    fn new(
        provider_id: &str,
        model: String,
        kind: WarmupKind,
        session: Option<&str>,
        request: &StoredRequest,
    ) -> Self {
        Self {
            provider_id: provider_id.to_owned(),
            model,
            kind,
            session: session_key(session, request),
        }
    }
}

#[derive(Clone)]
enum StoredRequest {
    Claude(Box<MessageRequest>),
    Agy(Value),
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

pub(crate) struct WarmupManager {
    providers: Arc<ProviderRegistry>,
    upstream: Arc<UpstreamAccess>,
    cache_shapes: Arc<CacheShapeTracker>,
    agy_warmup_active: AtomicBool,
    state: Mutex<WarmupState>,
}

pub(crate) struct RealRequestGuard {
    manager: Arc<WarmupManager>,
    key: TargetKey,
    generation: u64,
    started_at: Instant,
    completed: bool,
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
        providers: Arc<ProviderRegistry>,
        upstream: Arc<UpstreamAccess>,
        cache_shapes: Arc<CacheShapeTracker>,
    ) -> Self {
        Self {
            providers,
            upstream,
            cache_shapes,
            agy_warmup_active: AtomicBool::new(false),
            state: Mutex::new(WarmupState::default()),
        }
    }

    pub(crate) fn note_claude(
        self: &Arc<Self>,
        provider_id: &str,
        session: Option<&str>,
        request: &MessageRequest,
        started_at: Instant,
    ) -> Option<RealRequestGuard> {
        let stored = StoredRequest::Claude(Box::new(request.clone()));
        let key = TargetKey::new(
            provider_id,
            request.model.clone(),
            WarmupKind::ClaudeCode,
            session,
            &stored,
        );
        self.note(key, stored, None, None, started_at)
    }

    pub(crate) fn note_agy(
        self: &Arc<Self>,
        provider_id: &str,
        session: Option<&str>,
        model: &str,
        warmup: AgyWarmupRequest<'_>,
        started_at: Instant,
    ) -> Option<RealRequestGuard> {
        let stored = StoredRequest::Agy(warmup.request);
        let key = TargetKey::new(
            provider_id,
            model.to_owned(),
            WarmupKind::Agy,
            session,
            &stored,
        );
        self.note(
            key,
            stored,
            warmup.effort.map(str::to_owned),
            Some(warmup.transport),
            started_at,
        )
    }

    fn note(
        self: &Arc<Self>,
        key: TargetKey,
        request: StoredRequest,
        effort: Option<String>,
        transport: Option<AgyWarmupTransport>,
        started_at: Instant,
    ) -> Option<RealRequestGuard> {
        let policy = self
            .providers
            .provider(&key.provider_id)
            .and_then(|provider| provider.definition().cache_warmup_policy());
        let policy = policy.filter(|policy| policy.enabled);
        // Serialization can touch a large request body, so keep it out of the
        // shared warmup lock and skip it entirely when warmup is off.
        let request_bytes = policy.as_ref().map_or(0, |_| serialized_len(&request));
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.retained.remove(&key);
        let previous = state.targets.remove(&key);
        let abort = previous.as_ref().and_then(|target| target.abort.clone());
        if let Some(abort) = abort {
            abort.abort();
        }
        let policy = policy?;
        state.next_generation = state.next_generation.saturating_add(1);
        let generation = state.next_generation;
        state.next_touch = state.next_touch.saturating_add(1);
        let last_touch = state.next_touch;
        let interval = Duration::from_secs(policy.interval_seconds.max(1));
        let next_due = started_at.checked_add(interval).unwrap_or(started_at);
        let expires_at = started_at
            .checked_add(Duration::from_secs(policy.max_duration_seconds.max(1)))
            .unwrap_or(started_at);
        let mut target = WarmupTarget {
            kind: key.kind,
            transport,
            request: Some(request),
            effort,
            interval,
            next_due,
            expires_at,
            last_real_at_ms: unix_millis(),
            request_bytes,
            stored_bytes: request_bytes,
            skipped_too_large: false,
            in_flight: false,
            real_request_in_flight: true,
            stopped_reason: None,
            active: false,
            last_run_at_ms: None,
            last_cache_read_tokens: None,
            last_error: None,
            generation,
            last_touch,
            abort: None,
        };
        if request_bytes > MAX_REQUEST_BYTES {
            target.release_payload();
            target.skipped_too_large = true;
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

    pub(crate) fn track_real_stream(
        &self,
        stream: ResponseStream,
        guard: Option<RealRequestGuard>,
    ) -> ResponseStream {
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

    pub(crate) async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let mut tasks = JoinSet::new();
        loop {
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                _ = tokio::time::sleep(TICK_INTERVAL) => {}
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
            if *shutdown.borrow() {
                break;
            }
            while tasks.try_join_next().is_some() {}
            self.claim_due(&mut tasks);
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }

    fn claim_due(self: &Arc<Self>, tasks: &mut JoinSet<()>) {
        let now = Instant::now();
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
            let provider = self.providers.provider(&key.provider_id);
            if provider.is_none_or(|provider| {
                !provider.definition().enabled
                    || provider
                        .definition()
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
            let abort = tasks.spawn(async move {
                manager.run_job(job).await;
            });
            target.abort = Some(abort);
        }
        drop(state);
        for (key, generation) in retired {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            retire_target(&mut state, &key, generation);
        }
    }

    async fn run_job(self: Arc<Self>, job: WarmupJob) {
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
        let result = match tokio::time::timeout_at(deadline, self.execute_job(&job)).await {
            Ok(result) => result,
            Err(_) => WarmupRunResult::Expired,
        };
        self.finish_job(job, result);
    }

    async fn execute_job(&self, job: &WarmupJob) -> WarmupRunResult {
        let Some(provider) = self.providers.provider(&job.key.provider_id) else {
            return WarmupRunResult::Failed("provider is no longer available".to_owned());
        };
        let (stream, observation) = match (&job.request, job.kind) {
            (StoredRequest::Claude(request), WarmupKind::ClaudeCode) => {
                let mut replay = request.as_ref().clone();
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
                    request.model.as_str(),
                    request.model.as_str(),
                    None,
                    "cache-warmup",
                    CacheShape::from_anthropic(&replay),
                );
                (stream, observation)
            }
            (StoredRequest::Agy(request), WarmupKind::Agy) => {
                let mut replay = request.clone();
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
                        self.upstream
                            .send_resumed_gemini_reserved(
                                provider,
                                job.key.model.as_str(),
                                replay.clone(),
                                job.effort.as_deref(),
                                permit,
                            )
                            .await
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
                target.next_due = now.checked_add(TICK_INTERVAL).unwrap_or(now);
                false
            }
        };
        if retire {
            drop(state);
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            retire_target(&mut state, &job.key, job.generation);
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
                    "cache_read_input_tokens" | "cachedContentTokenCount" | "cache_read_tokens"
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

fn serialized_len(request: &StoredRequest) -> usize {
    let value = match request {
        StoredRequest::Claude(request) => serde_json::to_vec(request),
        StoredRequest::Agy(request) => serde_json::to_vec(request),
    };
    value.map_or(MAX_REQUEST_BYTES.saturating_add(1), |bytes| bytes.len())
}

fn session_key(session: Option<&str>, request: &StoredRequest) -> String {
    if let Some(session) = session.filter(|session| !session.is_empty()) {
        return session.to_owned();
    }
    let serialized = match request {
        StoredRequest::Claude(request) => serde_json::to_vec(request),
        StoredRequest::Agy(request) => serde_json::to_vec(request),
    };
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
