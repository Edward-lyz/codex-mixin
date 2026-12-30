use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::Value;

use crate::gateway::UpstreamRouting;
use crate::protocol::sse::SseDecoder;

use super::super::cache_usage::{ProviderTokenUsage, TokenUsageAggregator, UpstreamCacheUsage};
use super::super::responses::MISSING_TERMINAL_RESPONSE;
use super::shape::{CacheShape, PrefixChanges, PrefixReport, PrefixState};
use crate::provider::ProviderProtocol;
use crate::usage::{ANONYMOUS_SESSION, TurnQuery, TurnStatus, TurnUsage, session_tag, unix_millis};

/// Sessions retained for prefix diagnostics. Codex drives one session per
/// conversation, so this only has to cover concurrently active threads.
pub(super) const TRACKED_SESSIONS: usize = 64;

/// Shapes retained per session. Fusion panels, judges and concurrent subagents
/// can share one session id while sending unrelated prompts, so a single slot
/// would report their interleaving as prefix loss.
pub(super) const TRACKED_SHAPES_PER_SESSION: usize = 4;

pub(super) struct TrackedSession {
    pub(super) seq: u64,
    /// Recently sent shapes, oldest first.
    pub(super) shapes: Vec<CacheShape>,
}

#[derive(Default)]
pub(super) struct TrackedSessions {
    pub(super) next_seq: u64,
    pub(super) entries: HashMap<String, TrackedSession>,
}

/// Recent provider-visible cache shapes per session, used to detect prefix loss
/// across turns on both the HTTP and WebSocket paths.
#[derive(Clone, Default)]
pub(crate) struct CacheShapeTracker {
    pub(super) sessions: Arc<Mutex<TrackedSessions>>,
    pub(super) usage: Arc<TokenUsageAggregator>,
    pub(crate) token_debit: Option<Arc<crate::config::devices::TokenDebit>>,
    pub(crate) grant_id: Option<String>,
    pub(crate) grant_agent: Option<String>,
}

/// One upstream request that failed before any reply streamed.
pub(crate) struct FailedTurn<'a> {
    pub(crate) provider_id: &'a str,
    pub(crate) catalog_slug: &'a str,
    pub(crate) upstream_model_id: &'a str,
    pub(crate) routing: Option<&'a UpstreamRouting>,
    pub(crate) client: &'a str,
    pub(crate) protocol: ProviderProtocol,
    pub(crate) error: String,
}

impl CacheShapeTracker {
    /// Records an upstream request that failed before any reply streamed, so
    /// the usage page can show it with its status instead of dropping it.
    pub(crate) fn record_failed_turn(&self, failed: FailedTurn<'_>) {
        let FailedTurn {
            provider_id,
            catalog_slug,
            upstream_model_id,
            routing,
            client,
            protocol,
            error,
        } = failed;
        self.usage.record_failure(provider_id, upstream_model_id);
        let protocol = match protocol {
            ProviderProtocol::AnthropicMessages => super::shape::ANTHROPIC_MESSAGES,
            ProviderProtocol::OpenAiChat => super::shape::OPENAI_CHAT,
            ProviderProtocol::OpenAiResponses => super::shape::OPENAI_RESPONSES,
            ProviderProtocol::GoogleGemini => super::shape::GOOGLE_GEMINI,
        };
        self.usage.record_turn(
            TurnUsage {
                grant_id: self.grant_id.clone(),
                at_ms: unix_millis(),
                session: session_tag(
                    routing.map_or(ANONYMOUS_SESSION, |routing| &routing.session_id),
                ),
                session_display: None,
                client: Some(self.grant_agent.as_deref().unwrap_or(client).to_owned()),
                provider_id: provider_id.to_owned(),
                catalog_slug: catalog_slug.to_owned(),
                upstream_model_id: upstream_model_id.to_owned(),
                returned_model: None,
                model_matches: None,
                protocol: protocol.to_owned(),
                prefix_state: PrefixState::ColdStart.as_str().to_owned(),
                input_tokens: None,
                cache_read_tokens: None,
                cache_creation_tokens: None,
                output_tokens: None,
                reasoning_tokens: None,
                reasoning_chars: 0,
                cache_hit_percent: None,
                ttft_ms: None,
                output_tps: None,
                status: TurnStatus::Failed,
                estimated_cost_usd: None,
                error: Some(error),
            }
            .finalize(),
        );
    }

    pub(crate) fn with_usage(usage: TokenUsageAggregator) -> Self {
        Self {
            sessions: Arc::default(),
            usage: Arc::new(usage),
            token_debit: None,
            grant_id: None,
            grant_agent: None,
        }
    }

    pub(crate) fn for_providers(
        &self,
        providers: &[&crate::provider::ProviderDefinition],
    ) -> anyhow::Result<Self> {
        Ok(Self {
            sessions: self.sessions.clone(),
            usage: Arc::new(self.usage.reconfigured(providers)?),
            token_debit: None,
            grant_id: None,
            grant_agent: None,
        })
    }

    pub(crate) fn usage(&self) -> Arc<TokenUsageAggregator> {
        self.usage.clone()
    }

    pub(crate) fn usage_daily(
        &self,
        days: u64,
    ) -> anyhow::Result<Vec<super::super::cache_usage::DailyTokenUsage>> {
        self.usage.daily_series(days)
    }

    pub(crate) fn usage_turns(&self, query: &TurnQuery) -> Vec<TurnUsage> {
        self.usage.turns(query)
    }

    pub(crate) fn usage_series(
        &self,
        window: crate::usage::UsageSeriesWindow,
        provider_id: Option<&str>,
        by_provider: bool,
        published: impl Fn(&str, &str) -> bool,
    ) -> anyhow::Result<Vec<crate::usage::UsageSeriesBucket>> {
        self.usage.usage_series(
            window,
            provider_id,
            by_provider,
            self.grant_id.as_deref(),
            published,
        )
    }

    pub(crate) fn usage_snapshot(&self) -> Vec<ProviderTokenUsage> {
        self.usage.snapshot()
    }

    pub(crate) fn usage_snapshot_for_days(
        &self,
        days: u64,
    ) -> anyhow::Result<Vec<ProviderTokenUsage>> {
        self.usage.snapshot_for_days(days)
    }

    pub(crate) fn record(&self, session_key: &str, shape: CacheShape) -> PrefixReport {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let seq = sessions.next_seq;
        sessions.next_seq += 1;
        let tracked = sessions
            .entries
            .entry(session_key.to_owned())
            .or_insert_with(|| TrackedSession {
                seq,
                shapes: Vec::new(),
            });
        tracked.seq = seq;
        // Compare against every remembered lineage and keep the best match, so an
        // unrelated prompt sharing the session cannot look like prefix loss.
        // Matching tools and system come first: a subagent or second window in the
        // same session carries its own tool set, and comparing across those two
        // would report a tool drift that never happened.
        let report = tracked
            .shapes
            .iter()
            .map(|earlier| shape.compare(earlier))
            .max_by_key(|report| {
                (
                    !report.changes.tools,
                    !report.changes.system,
                    report.reused_turns,
                    !report.state.is_cache_loss(),
                )
            })
            .unwrap_or(PrefixReport {
                state: PrefixState::ColdStart,
                changes: PrefixChanges::default(),
                reused_turns: 0,
                reused_bytes: 0,
                stable_prefix_bytes: 0,
                total_bytes: shape.total_bytes(),
                message_prefix_turns: 0,
                previous_turns: 0,
                total_turns: shape.turns.len(),
                system_prefix_blocks: 0,
                previous_system_blocks: 0,
                system_blocks: shape.system.len(),
                tools_count: shape.tools_count(),
                previous_tools_count: 0,
            });
        tracked.shapes.retain(|earlier| earlier != &shape);
        tracked.shapes.push(shape);
        if tracked.shapes.len() > TRACKED_SHAPES_PER_SESSION {
            tracked.shapes.remove(0);
        }
        if sessions.entries.len() > TRACKED_SESSIONS {
            let stale = sessions
                .entries
                .iter()
                .min_by_key(|(_, tracked)| tracked.seq)
                .map(|(key, _)| key.clone());
            if let Some(stale) = stale {
                sessions.entries.remove(&stale);
            }
        }
        report
    }
}

/// Records the request shape for this session and logs where the provider
/// prompt cache stands. Cache loss is a warning because it is actionable;
/// append-only turns stay at debug.
pub(crate) fn record_provider_prefix(
    tracker: &CacheShapeTracker,
    provider_id: &str,
    catalog_slug: &str,
    upstream_model_id: &str,
    routing: Option<&UpstreamRouting>,
    client: &str,
    shape: CacheShape,
) -> Option<PrefixObservation> {
    let client = tracker.grant_agent.as_deref().unwrap_or(client);
    let Some(routing) = routing else {
        // No conversation identity (no session header and no user text to
        // derive one from): the request still counts toward usage, but its
        // prefix cannot be compared with any earlier request.
        tracing::debug!(
            provider_id,
            catalog_slug,
            upstream_model_id,
            protocol = shape.protocol,
            "provider request has no session key, so prefix cache tracking is unavailable"
        );
        return Some(PrefixObservation {
            session: session_tag(ANONYMOUS_SESSION),
            client: client.to_owned(),
            provider_id: provider_id.to_owned(),
            catalog_slug: catalog_slug.to_owned(),
            upstream_model_id: upstream_model_id.to_owned(),
            protocol: shape.protocol,
            state: PrefixState::ColdStart,
            changed_regions: String::new(),
            stable_prefix_bytes: 0,
            total_bytes: shape.total_bytes(),
            reused_turns: 0,
            total_turns: shape.turns.len(),
            usage: tracker.usage(),
            token_debit: tracker.token_debit.clone(),
            grant_id: tracker.grant_id.clone(),
            started_at: Instant::now(),
        });
    };
    // Fusion panels and judges share one Codex session while sending different
    // prompts, so the tracked key has to include the upstream model.
    let session_key = format!(
        "{}|{provider_id}|{catalog_slug}|{upstream_model_id}",
        routing.session_id
    );
    let protocol = shape.protocol;
    let shape_hash = shape.shape_hash();
    let system_hash = shape.system_hash();
    let tools_hash = shape.tools.hash;
    let report = tracker.record(&session_key, shape);
    let changed_regions = report.changes.as_list();
    if report.state.is_cache_loss()
        && tracker
            .usage
            .cache_metrics_available(provider_id, upstream_model_id)
    {
        tracing::warn!(
            provider_id,
            catalog_slug,
            upstream_model_id,
            protocol,
            prefix_state = report.state.as_str(),
            changed_regions = changed_regions.as_str(),
            reused_turns = report.reused_turns,
            reused_bytes = report.reused_bytes,
            message_prefix_turns = report.message_prefix_turns,
            previous_turns = report.previous_turns,
            total_turns = report.total_turns,
            system_prefix_blocks = report.system_prefix_blocks,
            previous_system_blocks = report.previous_system_blocks,
            system_blocks = report.system_blocks,
            tools_count = report.tools_count,
            previous_tools_count = report.previous_tools_count,
            shape_hash,
            system_hash,
            tools_hash,
            "provider prompt prefix cache was invalidated"
        );
    } else {
        tracing::debug!(
            provider_id,
            catalog_slug,
            upstream_model_id,
            protocol,
            prefix_state = report.state.as_str(),
            changed_regions = changed_regions.as_str(),
            reused_turns = report.reused_turns,
            reused_bytes = report.reused_bytes,
            message_prefix_turns = report.message_prefix_turns,
            previous_turns = report.previous_turns,
            total_turns = report.total_turns,
            system_prefix_blocks = report.system_prefix_blocks,
            previous_system_blocks = report.previous_system_blocks,
            system_blocks = report.system_blocks,
            shape_hash,
            system_hash,
            tools_hash,
            "provider prompt prefix cache shape"
        );
    }
    Some(PrefixObservation {
        session: session_tag(&routing.session_id),
        client: client.to_owned(),
        provider_id: provider_id.to_owned(),
        catalog_slug: catalog_slug.to_owned(),
        upstream_model_id: upstream_model_id.to_owned(),
        protocol,
        state: report.state,
        changed_regions,
        stable_prefix_bytes: report.stable_prefix_bytes,
        total_bytes: report.total_bytes,
        reused_turns: report.reused_turns,
        total_turns: report.total_turns,
        usage: tracker.usage(),
        token_debit: tracker.token_debit.clone(),
        grant_id: tracker.grant_id.clone(),
        started_at: Instant::now(),
    })
}

/// Prompts below this size are too small for provider caches to act on, so a
/// miss there says nothing about the request shape.
pub(super) const MIN_PROMPT_TOKENS_FOR_VERDICT: u64 = 8_192;

/// Fraction of the reusable prefix a provider has to serve from cache before the
/// turn counts as healthy. Well below 1.0 because the byte ratio and the tokenizer
/// never line up exactly, and because providers round cache hits down to a block.
pub(super) const MIN_SERVED_FRACTION_OF_REUSABLE: f64 = 0.5;

/// What this gateway sent for one request, kept so the provider usage counters
/// that arrive later can be judged against the prefix we know we preserved.
#[derive(Clone, Debug)]
pub(crate) struct PrefixObservation {
    grant_id: Option<String>,
    token_debit: Option<Arc<crate::config::devices::TokenDebit>>,
    pub(super) session: String,
    pub(super) client: String,
    pub(super) provider_id: String,
    pub(super) catalog_slug: String,
    pub(super) upstream_model_id: String,
    pub(super) protocol: &'static str,
    pub(super) state: PrefixState,
    pub(super) changed_regions: String,
    pub(super) stable_prefix_bytes: usize,
    pub(super) total_bytes: usize,
    pub(super) reused_turns: usize,
    pub(super) total_turns: usize,
    pub(super) usage: Arc<TokenUsageAggregator>,
    pub(super) started_at: Instant,
}

impl PrefixObservation {
    /// Tokens the provider could have served from cache on this request.
    ///
    /// Derived as the byte share of the stable prefix applied to the token count
    /// the provider itself reported, so the bytes-per-token rate cancels out. A
    /// fixed share of the whole prompt cannot work here: a turn that appends a
    /// large tool result legitimately reuses only half its prompt, while a turn
    /// that appends one line should reuse nearly all of it.
    pub(super) fn reusable_tokens(&self, prompt_tokens: u64) -> u64 {
        if self.total_bytes == 0 {
            return 0;
        }
        let share = self.stable_prefix_bytes as f64 / self.total_bytes as f64;
        (prompt_tokens as f64 * share) as u64
    }

    /// True when this gateway kept a substantial prefix byte-identical and the
    /// provider still recomputed most of it.
    ///
    /// The verdict uses the provider's own token counters rather than a
    /// byte-to-token estimate: bytes per token swings by more than 3x between
    /// ASCII code and CJK prose, which is enough to score a 98% cache hit as a
    /// miss.
    pub(super) fn discarded_by_provider(&self, usage: &UpstreamCacheUsage) -> bool {
        if !self
            .usage
            .cache_metrics_available(&self.provider_id, &self.upstream_model_id)
        {
            return false;
        }
        // A provider that never reports cache counters at all cannot be judged:
        // Baidu OneAPI's Opus route caches but omits the fields, so treating a
        // missing counter as a miss would report every turn as a finding.
        let (Some(cache_read_tokens), Some(uncached_tokens)) =
            (usage.cache_read_tokens, usage.input_tokens)
        else {
            return false;
        };
        let prompt_tokens = cache_read_tokens.saturating_add(uncached_tokens);
        // A cold start has no prefix to reuse, so an uncached prompt is expected.
        if self.state.is_cache_loss()
            || self.stable_prefix_bytes == 0
            || prompt_tokens < MIN_PROMPT_TOKENS_FOR_VERDICT
        {
            return false;
        }
        let reusable = self.reusable_tokens(prompt_tokens);
        if reusable < MIN_PROMPT_TOKENS_FOR_VERDICT {
            return false;
        }
        (cache_read_tokens as f64) < reusable as f64 * MIN_SERVED_FRACTION_OF_REUSABLE
    }

    /// Logs the provider cache counters next to the prefix this gateway
    /// preserved. A provider that recomputes a prefix we kept byte-identical is
    /// the only case that warrants a warning, because nothing on this side can
    /// fix it and it otherwise looks like a gateway bug.
    fn report_upstream_cache(
        &self,
        usage: &UpstreamCacheUsage,
        completed: bool,
        returned_model: Option<&str>,
        served: Option<&crate::provider::ModelOrigin>,
    ) -> Option<f64> {
        let cost = self.usage.record(
            &self.provider_id,
            &self.upstream_model_id,
            usage,
            completed,
            returned_model,
            served,
        );
        let cache_read_tokens = usage.cache_read_tokens.unwrap_or(0);
        let uncached_input_tokens = usage.input_tokens.unwrap_or(0);
        let prompt_tokens = cache_read_tokens.saturating_add(uncached_input_tokens);
        let reusable_tokens = self.reusable_tokens(prompt_tokens);
        if self.discarded_by_provider(usage) {
            tracing::warn!(
                provider_id = self.provider_id,
                catalog_slug = self.catalog_slug,
                upstream_model_id = self.upstream_model_id,
                protocol = self.protocol,
                prefix_state = self.state.as_str(),
                reused_turns = self.reused_turns,
                total_turns = self.total_turns,
                stable_prefix_bytes = self.stable_prefix_bytes,
                reusable_tokens,
                prompt_tokens,
                cache_read_tokens,
                uncached_input_tokens,
                cache_creation_tokens = usage.cache_creation_tokens.unwrap_or(0),
                "provider recomputed a prompt prefix this gateway kept byte-identical"
            );
            return cost;
        }
        tracing::debug!(
            provider_id = self.provider_id,
            catalog_slug = self.catalog_slug,
            upstream_model_id = self.upstream_model_id,
            protocol = self.protocol,
            prefix_state = self.state.as_str(),
            changed_regions = self.changed_regions.as_str(),
            reused_turns = self.reused_turns,
            total_turns = self.total_turns,
            stable_prefix_bytes = self.stable_prefix_bytes,
            reusable_tokens,
            prompt_tokens,
            cache_read_tokens,
            uncached_input_tokens,
            cache_creation_tokens = usage.cache_creation_tokens.unwrap_or(0),
            "provider prompt cache usage"
        );
        cost
    }
}

/// Holds the counters until the upstream stream is done with them. Anthropic
/// upstreams send a partial `usage` frame before the final one, so a verdict
/// taken on the first non-zero counter scores a cache hit as a miss. Reporting
/// from `Drop` covers both endings that occur in practice: the stream running to
/// completion, and a downstream mapper stopping once it sees the terminal event.
pub(crate) struct UpstreamCacheObserver {
    observation: PrefixObservation,
    usage: UpstreamCacheUsage,
    first_token_at: Option<Instant>,
    returned_model: Option<String>,
    remote_target: Option<crate::provider::remote::RouteReceipt>,
    reasoning_tokens: Option<u64>,
    reasoning_chars: u64,
    /// Upstream error reported inside the stream, or a broken transport.
    failure: Option<String>,
    /// Dropping a mapper after a terminal event is normal; dropping it before
    /// that event is cancellation (including an outer failover timeout).
    terminal: bool,
    /// The native WebSocket relay observes counters before writing the frame.
    /// Its terminal event must also be successfully sent to the downstream.
    awaiting_terminal_delivery: bool,
}

impl UpstreamCacheObserver {
    pub(crate) fn new(observation: PrefixObservation) -> Self {
        Self {
            observation,
            usage: UpstreamCacheUsage::default(),
            first_token_at: None,
            returned_model: None,
            remote_target: None,
            reasoning_tokens: None,
            reasoning_chars: 0,
            failure: None,
            terminal: false,
            awaiting_terminal_delivery: false,
        }
    }

    pub(crate) fn new_requiring_terminal_delivery(observation: PrefixObservation) -> Self {
        let mut observer = Self::new(observation);
        observer.awaiting_terminal_delivery = true;
        observer
    }

    pub(crate) fn terminal_delivered(&mut self) {
        self.awaiting_terminal_delivery = false;
    }

    // Only the paired peer's first valid receipt can name the serving target.
    // An unknown ID must fit the same bound as a vendor-reported model ID.
    pub(crate) fn observe_route(&mut self, data: &str) {
        use crate::provider::remote::{MAX_DIRECTORY_BYTES, ROUTE_EVENT, RouteReceipt};
        let usage = &self.observation.usage;
        let owner = &self.observation.provider_id;
        if self.remote_target.is_some()
            || !usage.is_remote(owner)
            || data.len() > MAX_DIRECTORY_BYTES
        {
            return;
        }
        let Ok(receipt) = serde_json::from_str::<RouteReceipt>(data) else {
            return;
        };
        if receipt.kind != ROUTE_EVENT {
            return;
        }
        let model = if let Some(origin) = &receipt.origin {
            if origin.validate_target(&receipt.model).is_err() {
                return;
            }
            &origin.model_id
        } else {
            &receipt.model
        };
        if crate::protocol::openai_events::bounded_reported_model(model).is_some()
            || usage.remote_origin(owner, &receipt.model).is_some()
        {
            self.remote_target = Some(receipt);
        }
    }

    pub(crate) fn needs_event(&self, data: &[u8]) -> bool {
        event_needs_observation(
            data,
            self.first_token_at.is_none(),
            self.returned_model.is_none(),
        )
    }

    pub(crate) fn record_stream_failure(&mut self, message: &str) {
        if self.failure.is_none() {
            self.failure = Some(message.to_owned());
        }
    }

    pub(crate) fn observe_value(&mut self, value: &Value) {
        // AGY envelopes Gemini content in `response`; inspect the same payload
        // for timing, reasoning and usage rather than only unwrapping counters.
        let payload = value.get("response").unwrap_or(value);
        self.terminal |= matches!(
            value.get("type").and_then(Value::as_str),
            Some("message_stop" | "response.completed" | "response.incomplete")
        ) || payload
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                choices.iter().any(|choice| {
                    choice
                        .get("finish_reason")
                        .is_some_and(|reason| !reason.is_null())
                })
            })
            || payload
                .get("candidates")
                .and_then(Value::as_array)
                .is_some_and(|candidates| {
                    candidates.iter().any(|candidate| {
                        candidate
                            .get("finishReason")
                            .is_some_and(|reason| !reason.is_null())
                    })
                });
        if self.failure.is_none() {
            self.failure = stream_failure(value);
        }
        if self.first_token_at.is_none() && contains_output_delta(payload) {
            self.first_token_at = Some(Instant::now());
        }
        self.reasoning_chars = self
            .reasoning_chars
            .saturating_add(reasoning_delta_chars(payload));
        for path in [
            value,
            value.get("message").unwrap_or(&Value::Null),
            value.get("response").unwrap_or(&Value::Null),
        ] {
            if let Some(model) = path
                .get("model")
                .and_then(Value::as_str)
                .filter(|model| !model.is_empty())
            {
                self.returned_model = Some(model.to_owned());
            }
            if let Some(metadata) = path.get("usageMetadata")
                && let Some(thoughts) = self.usage.absorb_gemini(metadata)
            {
                self.reasoning_tokens = Some(thoughts);
            }
            if let Some(model) = path
                .get("modelVersion")
                .and_then(Value::as_str)
                .filter(|model| !model.is_empty())
            {
                self.returned_model = Some(model.to_owned());
            }
            if let Some(usage) = path.get("usage") {
                self.usage.absorb(usage);
                if let Some(reasoning) = ["output_tokens_details", "completion_tokens_details"]
                    .into_iter()
                    .find_map(|details| {
                        let details = usage.get(details)?;
                        details
                            .get("reasoning_tokens")
                            .or_else(|| details.get("thinking_tokens"))?
                            .as_u64()
                    })
                {
                    self.reasoning_tokens = Some(reasoning);
                }
            }
        }
        // A streaming client may immediately send its next request on
        // another connection as soon as it receives the final usage frame.
        if self.terminal && !self.awaiting_terminal_delivery {
            self.settle_budget();
        }
    }

    fn settle_budget(&self) {
        if self.terminal
            && self.failure.is_none()
            && let Some(debit) = &self.observation.token_debit
            && let (Some(input), Some(output)) = (self.usage.input_tokens, self.usage.output_tokens)
        {
            debit.settle(
                input
                    .saturating_add(output)
                    .saturating_add(self.usage.cache_read_tokens.unwrap_or_default())
                    .saturating_add(self.usage.cache_creation_tokens.unwrap_or_default()),
            );
        }
    }

    fn turn_usage(&self) -> TurnUsage {
        let usage = &self.usage;
        let observation = &self.observation;
        let output_tps = match (usage.output_tokens, usage.generation_micros) {
            (Some(tokens), Some(micros)) if micros > 0 && tokens > 0 => {
                Some(tokens as f64 * 1_000_000.0 / micros as f64)
            }
            _ => None,
        };
        TurnUsage {
            grant_id: observation.grant_id.clone(),
            at_ms: unix_millis(),
            session: observation.session.clone(),
            session_display: None,
            client: Some(observation.client.clone()),
            provider_id: observation.provider_id.clone(),
            catalog_slug: observation.catalog_slug.clone(),
            upstream_model_id: observation.upstream_model_id.clone(),
            returned_model: self.returned_model.clone(),
            model_matches: None,
            protocol: observation.protocol.to_owned(),
            prefix_state: observation.state.as_str().to_owned(),
            input_tokens: usage.input_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_creation_tokens: usage.cache_creation_tokens,
            output_tokens: usage.output_tokens,
            reasoning_tokens: self.reasoning_tokens,
            reasoning_chars: self.reasoning_chars,
            cache_hit_percent: None,
            ttft_ms: usage.ttft_micros.map(|micros| micros as f64 / 1_000.0),
            output_tps,
            status: if self.failure.is_some() {
                TurnStatus::Failed
            } else {
                TurnStatus::Completed
            },
            estimated_cost_usd: None,
            error: self.failure.clone(),
        }
        .finalize()
    }
}

/// Error events that end a stream without a usable reply: Responses
/// `error`/`response.failed`, Anthropic `error`, and Chat Completions chunks
/// that carry an `error` object.
pub(crate) fn stream_failure(value: &Value) -> Option<String> {
    let message = |error: &Value| {
        error
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.as_str())
            .filter(|message| !message.is_empty())
            .map(crate::protocol::sse::public_stream_message)
            .unwrap_or("upstream stream error")
            .to_owned()
    };
    match value.get("type").and_then(Value::as_str) {
        Some("error") => Some(message(value.get("error").unwrap_or(value))),
        Some("response.failed") => Some(
            value
                .pointer("/response/error")
                .map_or_else(|| "response failed".to_owned(), message),
        ),
        _ => value
            .get("error")
            .filter(|error| !error.is_null())
            .map(message),
    }
}

/// Characters of reasoning text in one streamed event, across the Chat
/// Completions, Anthropic Messages, and Responses delta shapes.
fn reasoning_delta_chars(value: &Value) -> u64 {
    let text_chars = |text: Option<&Value>| {
        text.and_then(Value::as_str)
            .map_or(0, |text| text.chars().count() as u64)
    };
    if let Some(kind) = value.get("type").and_then(Value::as_str)
        && kind.starts_with("response.reasoning")
        && kind.ends_with(".delta")
    {
        return text_chars(value.get("delta"));
    }
    if let Some(delta) = value.get("delta")
        && delta.get("type").and_then(Value::as_str) == Some("thinking_delta")
    {
        return text_chars(delta.get("thinking"));
    }
    if let Some(candidates) = value.get("candidates").and_then(Value::as_array) {
        return candidates
            .iter()
            .filter_map(|candidate| candidate.pointer("/content/parts")?.as_array())
            .flatten()
            .filter(|part| part.get("thought").and_then(Value::as_bool) == Some(true))
            .map(|part| text_chars(part.get("text")))
            .sum();
    }
    value
        .get("choices")
        .and_then(Value::as_array)
        .map_or(0, |choices| {
            choices
                .iter()
                .filter_map(|choice| choice.get("delta"))
                .map(|delta| {
                    text_chars(
                        delta
                            .get("reasoning_content")
                            .or_else(|| delta.get("reasoning")),
                    )
                })
                .sum()
        })
}

impl Drop for UpstreamCacheObserver {
    fn drop(&mut self) {
        self.settle_budget();
        let receipt = self.remote_target.take();
        let observation = &mut self.observation;
        let served = receipt
            .as_ref()
            .map_or(observation.upstream_model_id.as_str(), |r| r.model.as_str());
        let received = receipt.as_ref().and_then(|r| r.origin.as_deref());
        let source = received.or_else(|| {
            observation
                .usage
                .remote_origin(&observation.provider_id, served)
        });
        // A gateway echoes the requested alias even after failover. Keep it
        // in catalog_slug without flagging a false vendor substitution.
        if (source.is_some() || receipt.is_some())
            && self
                .returned_model
                .as_deref()
                .is_some_and(|name| name == served || name == observation.upstream_model_id)
        {
            self.returned_model = None;
        }
        if let Some(source) = source {
            observation.provider_id = format!("{}/{}", observation.provider_id, source.provider_id);
            observation.upstream_model_id.clone_from(&source.model_id);
        } else if let Some(legacy) = &receipt {
            // A slug-only receipt for a newly published target identifies
            // the public model but cannot justify charging the original one.
            observation.upstream_model_id.clone_from(&legacy.model);
        }
        if self.failure.is_none() {
            if !self.terminal {
                self.failure = Some(
                    "upstream stream cancelled or timed out before a terminal response".to_owned(),
                );
            } else if self.awaiting_terminal_delivery {
                self.failure = Some("terminal response not delivered to client".to_owned());
            }
        }
        if self.failure.is_some() {
            self.observation.usage.record_failure(
                &self.observation.provider_id,
                &self.observation.upstream_model_id,
            );
            if !self.usage.observed() {
                self.observation.usage.record_turn(self.turn_usage());
                return;
            }
        }
        if self.usage.observed() {
            if let Some(first_token_at) = self.first_token_at {
                self.usage.ttft_micros = Some(
                    first_token_at
                        .duration_since(self.observation.started_at)
                        .as_micros() as u64,
                );
                self.usage.generation_micros =
                    Some(first_token_at.elapsed().as_micros().max(1) as u64);
            }
            let completed = self.failure.is_none();
            let cost = self.observation.report_upstream_cache(
                &self.usage,
                completed,
                self.returned_model.as_deref(),
                received,
            );
            let mut turn = self.turn_usage();
            turn.estimated_cost_usd = cost.filter(|_| completed);
            self.observation.usage.record_turn(turn);
        } else if let Some(pipeline) = self.observation.usage.unmetered_observer() {
            // A valid reply with no counters still contributes a routing
            // outcome. Do not fabricate zero-priced rows on the billing ledger.
            pipeline.observe_usage(&self.turn_usage());
        }
    }
}

pub(crate) fn contains_output_delta(value: &Value) -> bool {
    if value
        .get("delta")
        .and_then(Value::as_str)
        .is_some_and(|delta| !delta.is_empty())
    {
        return true;
    }
    if value
        .get("delta")
        .and_then(|delta| delta.get("text").or_else(|| delta.get("thinking")))
        .and_then(Value::as_str)
        .is_some_and(|delta| !delta.is_empty())
    {
        return true;
    }
    // Gemini streams text, including thought parts, inside candidates.
    if value
        .get("candidates")
        .and_then(Value::as_array)
        .is_some_and(|candidates| {
            candidates
                .iter()
                .filter_map(|candidate| candidate.pointer("/content/parts")?.as_array())
                .flatten()
                .any(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.is_empty())
                })
        })
    {
        return true;
    }
    value
        .get("choices")
        .and_then(Value::as_array)
        .is_some_and(|choices| {
            choices.iter().any(|choice| {
                choice
                    .get("delta")
                    .and_then(|delta| {
                        delta
                            .get("content")
                            .or_else(|| delta.get("reasoning_content"))
                    })
                    .and_then(Value::as_str)
                    .is_some_and(|delta| !delta.is_empty())
            })
        })
}

struct ObservationNeedles {
    usage: memchr::memmem::Finder<'static>,
    error: memchr::memmem::Finder<'static>,
    failed: memchr::memmem::Finder<'static>,
    finish_reason: memchr::memmem::Finder<'static>,
    finish_reason_camel: memchr::memmem::Finder<'static>,
    message_stop: memchr::memmem::Finder<'static>,
    response_completed: memchr::memmem::Finder<'static>,
    response_incomplete: memchr::memmem::Finder<'static>,
    reasoning: memchr::memmem::Finder<'static>,
    thinking: memchr::memmem::Finder<'static>,
    thought: memchr::memmem::Finder<'static>,
    model: memchr::memmem::Finder<'static>,
}

fn observation_needles() -> &'static ObservationNeedles {
    static NEEDLES: std::sync::OnceLock<ObservationNeedles> = std::sync::OnceLock::new();
    NEEDLES.get_or_init(|| ObservationNeedles {
        usage: memchr::memmem::Finder::new(b"usage"),
        error: memchr::memmem::Finder::new(b"error"),
        failed: memchr::memmem::Finder::new(b"failed"),
        finish_reason: memchr::memmem::Finder::new(b"finish_reason"),
        finish_reason_camel: memchr::memmem::Finder::new(b"finishReason"),
        message_stop: memchr::memmem::Finder::new(b"message_stop"),
        response_completed: memchr::memmem::Finder::new(b"response.completed"),
        response_incomplete: memchr::memmem::Finder::new(b"response.incomplete"),
        reasoning: memchr::memmem::Finder::new(b"reasoning"),
        thinking: memchr::memmem::Finder::new(b"thinking"),
        thought: memchr::memmem::Finder::new(b"thought"),
        model: memchr::memmem::Finder::new(b"model"),
    })
}

/// Returns true if any occurrence of `finder` in `data` is NOT a JSON property
/// whose immediate value is `null` (e.g. skips `"usage":null` and
/// `"finish_reason":null` on every chat delta chunk).
fn has_non_null_field(
    data: &[u8],
    finder: &memchr::memmem::Finder<'static>,
    needle_len: usize,
) -> bool {
    let mut offset = 0;
    while offset < data.len() {
        let Some(pos) = finder.find(&data[offset..]) else {
            return false;
        };
        let after = offset + pos + needle_len;
        if data.get(after) != Some(&b'"') {
            return true;
        }
        let mut cursor = after + 1;
        while data.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        if data.get(cursor) != Some(&b':') {
            return true;
        }
        cursor += 1;
        while data.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        if !data[cursor..].starts_with(b"null") {
            return true;
        }
        offset = cursor + 4;
    }
    false
}

fn event_needs_observation(data: &[u8], need_first_token: bool, need_model: bool) -> bool {
    if need_first_token {
        return true;
    }
    let needles = observation_needles();
    if has_non_null_field(data, &needles.usage, 5)
        || has_non_null_field(data, &needles.finish_reason, 13)
        || has_non_null_field(data, &needles.finish_reason_camel, 12)
        || needles.error.find(data).is_some()
        || needles.failed.find(data).is_some()
        || needles.message_stop.find(data).is_some()
        || needles.response_completed.find(data).is_some()
        || needles.response_incomplete.find(data).is_some()
        || needles.reasoning.find(data).is_some()
        || needles.thinking.find(data).is_some()
        || needles.thought.find(data).is_some()
        || super::super::responses::escaped_terminal_event(data)
    {
        return true;
    }
    need_model && needles.model.find(data).is_some()
}

/// Passes an upstream SSE byte stream through untouched while collecting the
/// prompt cache counters, then reports them against the recorded prefix. Reading
/// the counters here keeps the downstream event mappers unaware of diagnostics
/// and works for every protocol this gateway speaks upstream.
pub(crate) fn observe_upstream_cache_usage<S>(
    upstream: S,
    observation: Option<PrefixObservation>,
) -> impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    observe_provider_stream(upstream, observation, false)
}

pub(crate) fn observe_provider_stream<S>(
    upstream: S,
    observation: Option<PrefixObservation>,
    translated_anthropic: bool,
) -> impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    async_stream::stream! {
        let mut decoder = SseDecoder::default();
        let mut report = observation.map(UpstreamCacheObserver::new);
        tokio::pin!(upstream);
        while let Some(chunk) = upstream.next().await {
            if let Err(error) = &chunk
                && let Some(report) = report.as_mut()
                && report.failure.is_none()
            {
                report.failure = Some(if error.is_timeout() {
                    "upstream stream timed out".to_owned()
                } else {
                    "upstream stream interrupted".to_owned()
                });
            }
            if let Ok(bytes) = &chunk
                && let Some(report) = report.as_mut()
            {
                for event in decoder.push(bytes) {
                    let named_failure = translated_anthropic
                        && crate::protocol::openai_events::anthropic_error_name(&event);
                    if !named_failure && event.data == "[DONE]" {
                        report.terminal = true;
                        report.settle_budget();
                        continue;
                    }
                    // The truncating delta can omit usage, even after the
                    // first token. Escaped JSON names are valid too.
                    if event.event.as_deref() == Some(crate::provider::remote::ROUTE_EVENT) {
                        report.observe_route(&event.data);
                        continue;
                    }
                    let possible_stop = translated_anthropic
                        && (event.data.contains("message_delta") || event.data.contains(r"\u"));
                    if !named_failure && !possible_stop && !report.needs_event(event.data.as_bytes()) {
                        continue;
                    }
                    let parsed = if translated_anthropic {
                        crate::protocol::openai_events::anthropic_event_data(&event)
                    } else {
                        serde_json::from_str::<Value>(&event.data)
                    };
                    let Ok(data) = parsed else {
                        continue;
                    };
                    report.observe_value(&data);
                    if translated_anthropic
                        && (matches!(data["type"].as_str(), Some("error" | "message_stop"))
                            || crate::protocol::openai_events::anthropic_output_truncated(&data))
                    {
                        // The mapper returns at this event. Never count a
                        // later, unconsumed frame from the same network read.
                        report.terminal = true;
                        report.settle_budget();
                        break;
                    }
                }
            }
            yield chunk;
        }
        if let Some(report) = report.as_mut()
            && !report.terminal
            && report.failure.is_none()
        {
            report.failure = Some(MISSING_TERMINAL_RESPONSE.to_owned());
        }
    }
}
