use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;

use axum::http::HeaderMap;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::GatewayExecutor;
use super::plan::RequestPlan;
use super::responses::StreamedResponseOutput;
use crate::context::ContextEngine;
use crate::context::TurnSample;
use crate::context::TurnView;
use crate::context::checkpoint;
use crate::context::client_tools::{ChainScope, CheckpointTools};
use crate::context::guidance::{GUIDANCE, GUIDANCE_WITHOUT_TOOLS};
use crate::context::types::{SESSION_SEPARATOR, TOOL_COMPRESS, TOOL_DECOMPRESS, is_context_tool};
use crate::error::GatewayError;
use crate::protocol::ResponseStream;
use crate::protocol::sse::{SseDecoder, encode_event, encode_raw_event, response_failed_payload};
use crate::usage::unix_millis;

const CLIENT_ACTION_TYPES: [&str; 7] = [
    "function_call",
    "custom_tool_call",
    "local_shell_call",
    "computer_call",
    "code_interpreter_call",
    "image_generation_call",
    "mcp_approval_request",
];

/// A request that participates in context management.
///
/// The run owns the session identity, the context engine and the limits for
/// internal continuation rounds. It replaces the client input with the
/// compressed view, injects the internal tools and keeps the whole exchange
/// hidden from the client.
#[derive(Clone)]
pub(crate) struct ContextRun {
    engine: Arc<ContextEngine>,
    lease: Arc<crate::context::engine::Lease>,
    session: String,
    codex_thread_id: Option<String>,
    checkpoint_tools: Option<Arc<CheckpointTools>>,
    window_tokens: u64,
    max_internal_rounds: usize,
    enabled: bool,
    guidance_only: bool,
}

/// Session-scoped Context Engine view held across a multi-model Fusion turn
/// (`Cascade` / `Critique`). Expands checkpoints, `previous_response_id`
/// chains, and compressed archives once up front so drafts and repaired finals
/// see the canonical history while read-only sidecars (`Judge`, `Critics`) and
/// internal feedback prompts stay isolated from `context.db`.
pub(crate) struct FusionContextTurn {
    run: ContextRun,
    pub(crate) view: TurnView,
    client_input_len: usize,
}

impl FusionContextTurn {
    pub(crate) async fn prepare(
        executor: &GatewayExecutor,
        body: &Value,
        headers: &HeaderMap,
    ) -> Result<Option<Self>, GatewayError> {
        let Some(run) = ContextRun::prepare(executor, body, headers).await? else {
            return Ok(None);
        };
        // Fusion reuses the client input across drafts, unlike a single request.
        let view = run.input(headers, ContextBody::Preserve(body)).await?;
        let client_input_len = match &body["input"] {
            Value::Array(items) => items.len(),
            Value::String(_) => 1,
            _ => 0,
        };
        Ok(Some(Self {
            run,
            view,
            client_input_len,
        }))
    }

    pub(crate) async fn stream(
        &mut self,
        executor: GatewayExecutor,
        mut plan: RequestPlan,
        headers: HeaderMap,
        provisional: bool,
    ) -> Result<ResponseStream, GatewayError> {
        // Fusion appends feedback after the original client input. Keep it
        // ephemeral across hidden rounds and derive tool declarations only
        // from the original request, never from the expanded archive.
        let advisory = provisional.then(|| {
            plan.body["input"]
                .as_array_mut()
                .map(|items| items.split_off(self.client_input_len.min(items.len())))
                .unwrap_or_default()
        });
        let view = if self.view.items.is_empty() {
            current_view_off_runtime(&self.run.engine, &self.run.session, self.run.window_tokens)
                .await?
        } else {
            TurnView {
                items: std::mem::take(&mut self.view.items),
                ..self.view.clone()
            }
        };
        self.run
            .clone()
            .stream_with_view(executor, plan, headers, view, advisory)
            .await
    }

    pub(crate) fn record_completed(&self, completed: &Value) {
        if !self.run.enabled {
            return;
        }
        self.run.record_completed(completed, None);
    }
}

impl ContextRun {
    /// Returns None when context management does not apply, so the caller keeps
    /// its existing request path.
    pub(crate) async fn prepare(
        executor: &GatewayExecutor,
        body: &Value,
        headers: &HeaderMap,
    ) -> Result<Option<Self>, GatewayError> {
        let Some(engine) = executor.context_engine() else {
            return Ok(None);
        };
        let items = body.get("input").and_then(Value::as_array);
        // A chained request may carry only the delta, so it still belongs to
        // the session even without an item array.
        let chained = body
            .get("previous_response_id")
            .is_some_and(Value::is_string);
        if items.is_none() && !chained {
            tracing::debug!("context engine skips a request whose input is not an item array");
            return Ok(None);
        }
        let enabled = engine.is_enabled();
        let checkpoint =
            items.is_some_and(|items| items.iter().any(checkpoint::is_checkpoint_item));
        if !enabled && !checkpoint {
            // With the feature off the client keeps the existing request path,
            // but a session that already holds checkpoints stays readable.
            tracing::debug!("context engine skips a request while the feature is off");
            return Ok(None);
        }
        let selecting = engine.selecting_session.read().await;
        let Some(session) = context_session(executor, headers, body)? else {
            tracing::debug!("context engine skips a request without a session identity");
            return Ok(None);
        };
        let lease = engine
            .acquire_lease(&session)
            .await
            .map_err(|error| GatewayError::BadRequest(error.to_string()))?;
        drop(selecting);
        let settings = engine.settings();
        let window_tokens = match settings.context_window_tokens {
            Some(window) => window,
            None => {
                let model = body
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                executor.catalog.context_window(model).await?
            }
        };
        let window_tokens = executor
            .plugins
            .context_limit(body["model"].as_str().unwrap_or_default(), window_tokens);
        let max_internal_rounds = settings.max_internal_rounds;
        let guidance_only = settings.guidance_only;
        // Routing keys include prompt namespaces and subagents, so their UUID
        // cannot in general be reversed to the desktop thread for display.
        let codex_thread_id = if executor.client_identity(headers) == "Codex" {
            super::stable_session_routing(headers, body)?.map(|routing| routing.session_id)
        } else {
            None
        };
        Ok(Some(Self {
            engine,
            lease: Arc::new(lease),
            session,
            codex_thread_id,
            checkpoint_tools: CheckpointTools::from_request(
                body,
                crate::upstream::uses_responses_lite(headers),
            )
            .map(Arc::new),
            window_tokens,
            max_internal_rounds,
            enabled,
            guidance_only,
        }))
    }

    async fn input(
        &self,
        headers: &HeaderMap,
        body: ContextBody<'_>,
    ) -> Result<TurnView, GatewayError> {
        let scope = self
            .checkpoint_tools
            .as_ref()
            .map(|t| t.chain_scope)
            .unwrap_or_default();
        context_input_scoped(
            &self.engine,
            &self.session,
            headers,
            body,
            self.window_tokens,
            scope,
        )
        .await
    }

    pub(crate) async fn stream(
        self,
        executor: GatewayExecutor,
        mut plan: RequestPlan,
        headers: HeaderMap,
    ) -> Result<ResponseStream, GatewayError> {
        // Preserve the client's Lite declarations before consuming the input.
        // Fusion derives them later from each draft's original client input.
        if self.enabled
            && plan.body.get("tools").is_none()
            && local_tool_conversion(&executor, &plan)
        {
            let declared = crate::protocol::convert::current_tool_declarations(&plan.body)?;
            if !declared.is_empty() {
                plan.body["tools"] = Value::Array(declared.to_owned());
            }
        }
        let view = self
            .input(&headers, ContextBody::Consume(&mut plan.body))
            .await?;
        self.stream_with_view(executor, plan, headers, view, None)
            .await
    }

    async fn stream_with_view(
        self,
        executor: GatewayExecutor,
        mut plan: RequestPlan,
        headers: HeaderMap,
        view: TurnView,
        stage_advisory: Option<Vec<Value>>,
    ) -> Result<ResponseStream, GatewayError> {
        let provisional = stage_advisory.is_some();
        let appended = stage_advisory.unwrap_or_default();
        // Apply only after the context engine verifies the checkpoint owner
        // and anchor. The projection changes only this outbound view.
        let mut view = view;
        if let Some(tools) = &self.checkpoint_tools {
            tools.apply(&mut view.items);
        }
        if !self.enabled {
            view.items.extend(appended);
            return self.stream_read_only(executor, plan, headers, view).await;
        }
        tracing::info!(
            session = %crate::context::types::session_display_name(&self.session),
            revision = view.revision,
            estimated_view_tokens = view.estimated_tokens,
            window_tokens = view.window_tokens,
            "prepared context view"
        );
        let mut template = std::mem::take(&mut plan.body);
        // Derive the client snapshot before throwing away the input or adding
        // context tools. The latter must not replace a Lite user's current
        // developer declaration, nor authorize tools found only in the archive.
        if template.get("input").is_some()
            && template.get("tools").is_none()
            && local_tool_conversion(&executor, &plan)
        {
            let declared = crate::protocol::convert::current_tool_declarations(&template)?;
            if !declared.is_empty() {
                template["tools"] = Value::Array(declared.to_owned());
            }
        }
        // Every round rebuilds input from the view; templates must not retain
        // another full history for the lifetime of the upstream stream.
        if let Some(fields) = template.as_object_mut() {
            fields.remove("input");
        }
        // The model can only time its own compression when the request says how
        // full the view is, so every round carries the current pressure.
        let mut note = pressure_note(&self.engine, &self.session, &view, self.guidance_only)?;
        // The first round runs before the response starts, so an upstream status
        // or transport error keeps its own status instead of reaching the client
        // as a successful stream that only carries a failure event.
        plan.body = compose_body(
            &template,
            view.items,
            &appended,
            &self.engine,
            !self.guidance_only,
            &note,
            plan.native_messages.is_some(),
        );
        let (first, _) = executor.send_round(&mut plan, &headers).await?;
        let cache_metrics_available = plan.target.native_responses.is_some()
            || executor
                .cache_shapes
                .usage()
                .cache_metrics_available(&plan.target.provider_id, &plan.target.upstream_model_id);
        let turn_engine = Arc::clone(&self.engine);
        let turn_session = self.session.clone();
        let window_tokens = self.window_tokens;
        let stream = async_stream::stream! {
            // The lease lives exactly as long as the client consumes this turn.
            let _lease = self.lease.clone();
            let mut base = Vec::new();
            let mut appended = appended;
            let mut revision = view.revision;
            let mut internal_rounds = 0usize;
            let mut failed_signatures = HashSet::new();
            let mut pending = Some(first);
            let mut client = ContextEvents::default();
            loop {
                let mut upstream = match pending.take() {
                    Some(outcome) => outcome,
                    None => {
                        let body = compose_body(
                            &template,
                            std::mem::take(&mut base),
                            &appended,
                            &self.engine,
                            !self.guidance_only,
                            &note,
                            plan.native_messages.is_some(),
                        );
                        plan.body = body;
                        match executor.send_round(&mut plan, &headers).await {
                            Ok((stream, _)) => stream,
                            Err(error) => {
                                yield Ok::<Bytes, Infallible>(client.failure(
                                    &template,
                                    error.to_string(),
                                ));
                                return;
                            }
                        }
                    }
                };
                client.begin_round();
                let mut decoder = SseDecoder::default();
                let mut completed = None;
                while completed.is_none() {
                    let Some(chunk) = upstream.next().await else { break };
                    let bytes = match chunk { Ok(bytes) => bytes, Err(never) => match never {} };
                    for mut event in decoder.push(&bytes) {
                        // Responses providers may send data-only SSE carrying
                        // the event type in JSON instead of an event line.
                        if event.data == "[DONE]" { continue; }
                        let Ok(mut payload) = serde_json::from_str::<Value>(&event.data) else { continue; };
                        if matches!(event.event.as_deref(), None | Some("message"))
                            && let Some(kind) = payload["type"].as_str()
                        {
                            event.event = Some(kind.to_owned());
                        }
                        if event.event.as_deref() == Some("response.completed") {
                            completed = payload.get_mut("response").map(Value::take);
                            break;
                        }
                        match client.render(&event, payload, &template) {
                            Ok(Some(bytes)) => yield Ok::<Bytes, Infallible>(bytes),
                            Ok(None) => {},
                            Err(error) => {
                                yield Ok(client.failure(&template, error.to_string()));
                                return;
                            }
                        }
                        if matches!(event.event.as_deref(), Some("response.failed" | "response.incomplete")) {
                            return;
                        }
                    }
                }
                let Some(mut completed) = completed else {
                    yield Ok(client.failure(&template, "context upstream ended without a completed response".to_owned()));
                    return;
                };
                if let Err(error) = std::mem::take(&mut client.round_output).fill(&mut completed) {
                    yield Ok(client.failure(&template, error.to_string()));
                    return;
                }
                let output = completed
                    .get_mut("output")
                    .and_then(Value::as_array_mut)
                    .map(std::mem::take)
                    .unwrap_or_default();
                self.record_usage(&completed, cache_metrics_available);
                let internal = output
                    .iter()
                    .filter_map(|item| internal_tool_name(item).map(|name| (item, name)))
                    .collect::<Vec<_>>();
                let internal_count = internal.len();
                let finish_turn = internal_count == 0 || output.iter().any(is_client_action);
                if !finish_turn { internal_rounds += 1; }
                let mut outputs: Vec<Value> = Vec::new();
                let mut broken = None;
                let mut failed_mutations = 0usize;
                let mut repeated_failure = false;
                for (item, name) in internal {
                    let Some(call_id) = item.get("call_id").and_then(Value::as_str) else {
                        broken = Some(format!("context tool {name} call has no call_id"));
                        break;
                    };
                    let arguments = tool_arguments(item);
                    let execution = self
                        .engine
                        .execute_tool(&self.session, revision, name, &arguments, self.window_tokens);
                    let (content, next_revision) = match execution {
                        Ok(execution) => (execution.content, execution.revision),
                        Err(error) => {
                            if matches!(name, TOOL_COMPRESS | TOOL_DECOMPRESS) {
                                failed_mutations += 1;
                                let signature = (name.to_owned(), arguments.to_string());
                                repeated_failure |= !failed_signatures.insert(signature);
                            }
                            if finish_turn {
                                tracing::warn!(
                                    tool = name,
                                    error = %error,
                                    "context tool failed while the model also asked for client work"
                                );
                            }
                            (
                                json!({"ok": false, "error": error.to_string()}).to_string(),
                                revision,
                            )
                        }
                    };
                    let call = normalized_call(item, call_id);
                    outputs.push(tool_output_item(&call, content));
                    revision = next_revision;
                }
                if let Some(message) = broken {
                    yield Ok::<Bytes, Infallible>(client.failure(&template, message));
                    return;
                }
                let limit_reached = !finish_turn && internal_rounds >= self.max_internal_rounds;
                if limit_reached {
                    tracing::warn!(internal_rounds, "context loop limit reached; completing gracefully");
                }
                let failure_loop = !finish_turn && repeated_failure && failed_mutations == internal_count;
                if failure_loop {
                    tracing::warn!(internal_rounds, "repeated identical context mutation failure; completing gracefully");
                }
                if finish_turn || limit_reached || failure_loop {
                    // Client actions become visible only after internal commits.
                    client.output.extend(output.into_iter().filter(|item| internal_tool_name(item).is_none()));
                    client.complete(&mut completed, &template);
                    if !provisional { self.record_completed(&completed, Some(revision)); }
                    // Encode on demand: a slow client should not pin a second
                    // copy of every held action in a batch of wire frames.
                    // The turn is committed; a framing failure ends delivery
                    // with response.failed rather than replaying the turn.
                    client.pending_bytes = 0;
                    for (name, action) in std::mem::take(&mut client.pending_actions) {
                        match client.encode(name.as_deref(), action) {
                            Ok(chunk) => yield Ok(chunk),
                            Err(error) => {
                                yield Ok(client.failure(&template, error.to_string()));
                                return;
                            }
                        }
                    }
                    let mut payload = json!({"type":"response.completed"});
                    payload["response"] = completed;
                    match client.encode(Some("response.completed"), payload) {
                        Ok(chunk) => yield Ok(chunk),
                        Err(error) => yield Ok(client.failure(&template, error.to_string())),
                    }
                    return;
                }
                let view = match current_view_off_runtime(&turn_engine, &turn_session, window_tokens)
                    .await
                {
                    Ok(view) => view,
                    Err(error) => {
                        yield Ok::<Bytes, Infallible>(client.failure(&template, error.to_string()));
                        return;
                    }
                };
                note = match pressure_note(&self.engine, &self.session, &view, self.guidance_only) {
                    Ok(note) => note,
                    Err(error) => { yield Ok(client.failure(&template, error.to_string())); return; }
                };
                base = view.items;
                if let Some(tools) = &self.checkpoint_tools {
                    tools.apply(&mut base);
                }
                revision = view.revision;
                // Only continuing rounds need both a visible copy and the
                // original interleaved order for upstream replay.
                client.output.extend(output.iter().filter(|item| internal_tool_name(item).is_none()).cloned());
                appended.extend(output);
                appended.extend(outputs);
            }
        };
        Ok(stream.boxed())
    }

    /// Serves a session whose checkpoints still have to be expanded while the
    /// feature is off. The view is read from the archive, no internal tools are
    /// injected, nothing is recorded and the model gets a single round.
    async fn stream_read_only(
        self,
        executor: GatewayExecutor,
        plan: RequestPlan,
        headers: HeaderMap,
        view: crate::context::TurnView,
    ) -> Result<ResponseStream, GatewayError> {
        tracing::info!(
            session = %crate::context::types::session_display_name(&self.session),
            revision = view.revision,
            "expanded a context checkpoint with the feature off"
        );
        let mut read_plan = plan;
        // Like the enabled path, preserve the current client's declaration
        // before translating an expanded archive. Unlike that path, this is
        // restricted to the live, unambiguous Lite inventory verified above.
        if read_plan.body.get("tools").is_none()
            && local_tool_conversion(&executor, &read_plan)
            && let Some(tools) = self
                .checkpoint_tools
                .as_ref()
                .and_then(|scope| scope.read_only_leading_tools())
        {
            read_plan.body["tools"] = tools.clone();
        }
        read_plan.body = compose_read_only_body(read_plan.body, view.items);
        let (mut upstream, _) = executor.send_round(&mut read_plan, &headers).await?;
        Ok(async_stream::stream! {
            let _lease = self.lease;
            while let Some(chunk) = upstream.next().await {
                yield chunk;
            }
        }
        .boxed())
    }

    /// Records the billed usage of one upstream round. A round without usage is
    /// skipped instead of being counted as a free round.
    fn record_usage(&self, completed: &Value, cache_metrics_available: bool) {
        let Some(usage) = completed.get("usage") else {
            return;
        };
        let Some(input_tokens) = usage.get("input_tokens").and_then(Value::as_u64) else {
            return;
        };
        let sample = TurnSample {
            codex_thread_id: self.codex_thread_id.clone(),
            cache_metrics_available,
            at_ms: unix_millis() as i64,
            input_tokens,
            cached_tokens: usage
                .pointer("/input_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            output_tokens: usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        };
        if let Err(error) = self.engine.record_turn(&self.session, sample) {
            tracing::warn!(error = %error, "failed to record context turn usage");
        }
    }

    /// Store only the output visible to chained follow-ups. Fusion may pass
    /// mixed output that still contains internal calls, unlike ContextEvents.
    fn record_completed(&self, completed: &Value, revision: Option<i64>) {
        let Some(response_id) = completed.get("id").and_then(Value::as_str) else {
            return;
        };
        let output = completed
            .get("output")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let visible: Cow<'_, [Value]> =
            if output.iter().any(|item| internal_tool_name(item).is_some()) {
                Cow::Owned(
                    output
                        .iter()
                        .filter(|item| internal_tool_name(item).is_none())
                        .cloned()
                        .collect(),
                )
            } else {
                Cow::Borrowed(output)
            };
        if let Err(error) =
            self.engine
                .record_response(&self.session, response_id, revision, &visible)
        {
            tracing::warn!(
                response_id,
                error = %error,
                "failed to record the context response mapping"
            );
        }
    }
}

// Only execution-triggering tool completions wait for internal commits.
// Reasoning summaries, tool starts and argument deltas remain incremental.
// Bound the combined wire payload held across all rounds of this stream.
const MAX_PENDING_TOOL_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct ContextEvents {
    response_id: Option<String>,
    started: bool,
    sequence: u64,
    next_index: u64,
    indices: HashMap<u64, u64>,
    hidden_items: HashSet<String>,
    hidden_calls: HashSet<String>,
    action_items: HashSet<String>,
    action_calls: HashSet<String>,
    pub(super) pending_actions: Vec<(Option<String>, Value)>,
    pending_bytes: usize,
    pub(super) round_output: StreamedResponseOutput,
    pub(super) output: Vec<Value>,
    pub(super) web_tools: Vec<&'static str>,
}

impl ContextEvents {
    pub(super) fn for_web(web_tools: Vec<&'static str>) -> Self {
        Self {
            web_tools,
            ..Default::default()
        }
    }

    pub(super) fn begin_round(&mut self) {
        self.indices.clear();
        self.hidden_items.clear();
        self.hidden_calls.clear();
        self.action_items.clear();
        self.action_calls.clear();
        // Held actions and their byte count both survive until final delivery.
    }

    pub(super) fn complete(&mut self, response: &mut Value, template: &Value) {
        if let Some(id) = &self.response_id {
            response["id"] = json!(id);
        }
        response["output"] = Value::Array(std::mem::take(&mut self.output));
        if let Some(tools) = response.get_mut("tools").and_then(Value::as_array_mut) {
            tools.retain(|tool| {
                !tool_name(tool)
                    .is_some_and(|name| is_context_tool(name) || self.web_tools.contains(&name))
            });
        }
        if response.get("instructions").is_some() {
            response["instructions"] = template.get("instructions").cloned().unwrap_or(Value::Null);
        }
    }

    pub(super) fn render(
        &mut self,
        event: &crate::protocol::sse::SseEvent,
        payload: Value,
        template: &Value,
    ) -> Result<Option<Bytes>, GatewayError> {
        if event.event.as_deref() == Some("response.output_item.done") {
            // Capture before filtering: internal context tools also need
            // their real calls when the upstream completion is empty.
            self.round_output.observe(&payload, event.data.len());
        }
        let Some(mut payload) = visible_payload(
            payload,
            template,
            &mut self.hidden_items,
            &mut self.hidden_calls,
            &self.web_tools,
        ) else {
            return Ok(None);
        };
        if event.event.as_deref() == Some("response.created") {
            if self.started {
                return Ok(None);
            }
            self.started = true;
        }
        if let Some(response) = payload.get_mut("response").and_then(Value::as_object_mut) {
            if self.response_id.is_none() {
                self.response_id = response
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            if let Some(id) = &self.response_id {
                response.insert("id".to_owned(), json!(id));
            }
        }
        if payload.get("response_id").is_some()
            && let Some(id) = &self.response_id
        {
            payload["response_id"] = json!(id);
        }
        self.remap_index(&mut payload);
        let action = payload.get("item").is_some_and(is_client_action);
        if action && let Some(item) = payload.get("item") {
            remember_hidden_item(item, &mut self.action_items, &mut self.action_calls);
        }
        let held = action
            || payload
                .get("item_id")
                .and_then(Value::as_str)
                .is_some_and(|id| self.action_items.contains(id))
            || payload
                .get("call_id")
                .and_then(Value::as_str)
                .is_some_and(|id| self.action_calls.contains(id));
        if held
            && event
                .event
                .as_deref()
                .is_some_and(|kind| kind.ends_with(".done"))
        {
            self.reserve_pending(event.data.len())?;
            self.pending_actions.push((event.event.clone(), payload));
            return Ok(None);
        }
        self.encode(event.event.as_deref(), payload).map(Some)
    }

    fn reserve_pending(&mut self, len: usize) -> Result<(), GatewayError> {
        self.pending_bytes = self.pending_bytes.saturating_add(len);
        if self.pending_bytes > MAX_PENDING_TOOL_BYTES {
            return Err(GatewayError::Other(anyhow::anyhow!(
                "context held events exceed the buffer limit"
            )));
        }
        Ok(())
    }

    fn remap_index(&mut self, payload: &mut Value) {
        let Some(index) = payload.get("output_index").and_then(Value::as_u64) else {
            return;
        };
        let next = self.indices.entry(index).or_insert_with(|| {
            let next = self.next_index;
            self.next_index += 1;
            next
        });
        payload["output_index"] = json!(next);
    }

    pub(super) fn failure(&mut self, body: &Value, message: String) -> Bytes {
        let model = body.get("model").and_then(Value::as_str);
        let mut payload =
            response_failed_payload(self.response_id.clone(), model, message, "server_error");
        payload["sequence_number"] = json!(self.sequence);
        self.sequence += 1;
        encode_raw_event("response.failed", &payload.to_string())
    }

    pub(super) fn encode(
        &mut self,
        event: Option<&str>,
        mut payload: Value,
    ) -> Result<Bytes, GatewayError> {
        payload["sequence_number"] = json!(self.sequence);
        let frame = match event {
            Some(name) => encode_event(name, &payload)?,
            None => {
                let mut encoded = b"data: ".to_vec();
                serde_json::to_writer(&mut encoded, &payload)?;
                encoded.extend_from_slice(b"\n\n");
                Bytes::from(encoded)
            }
        };
        self.sequence += 1;
        Ok(frame)
    }
}

fn visible_payload(
    mut payload: Value,
    template: &Value,
    hidden_items: &mut HashSet<String>,
    hidden_calls: &mut HashSet<String>,
    web_tools: &[&str],
) -> Option<Value> {
    if let Some(item) = payload.get("item")
        && (internal_tool_name(item).is_some() || web_tool_call(item, web_tools))
    {
        remember_hidden_item(item, hidden_items, hidden_calls);
        return None;
    }
    let hidden_item = payload
        .get("item_id")
        .and_then(Value::as_str)
        .is_some_and(|id| hidden_items.contains(id));
    let hidden_call = payload
        .get("call_id")
        .and_then(Value::as_str)
        .is_some_and(|id| hidden_calls.contains(id));
    if hidden_item || hidden_call {
        return None;
    }
    if let Some(response) = payload.get_mut("response").and_then(Value::as_object_mut) {
        if let Some(output) = response.get_mut("output").and_then(Value::as_array_mut) {
            output.retain(|item| {
                internal_tool_name(item).is_none() && !web_tool_call(item, web_tools)
            });
        }
        if let Some(tools) = response.get_mut("tools").and_then(Value::as_array_mut) {
            tools.retain(|tool| {
                !tool_name(tool)
                    .is_some_and(|name| is_context_tool(name) || web_tools.contains(&name))
            });
        }
        if response.contains_key("instructions") {
            let instructions = template.get("instructions").cloned().unwrap_or(Value::Null);
            response.insert("instructions".to_owned(), instructions);
        }
    }
    Some(payload)
}

pub(super) fn web_tool_call(item: &Value, web_tools: &[&str]) -> bool {
    item["type"] == "function_call" && tool_name(item).is_some_and(|name| web_tools.contains(&name))
}

fn remember_hidden_item(
    item: &Value,
    hidden_items: &mut HashSet<String>,
    hidden_calls: &mut HashSet<String>,
) {
    if let Some(id) = item.get("id").and_then(Value::as_str) {
        hidden_items.insert(id.to_owned());
    }
    if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
        hidden_calls.insert(call_id.to_owned());
    }
}

fn local_tool_conversion(executor: &GatewayExecutor, plan: &RequestPlan) -> bool {
    plan.target.native_responses.is_none()
        && executor
            .providers
            .provider(&plan.target.provider_id)
            .is_some_and(|p| {
                let id = &plan.target.upstream_model_id;
                p.protocol_for_model(id) != crate::provider::ProviderProtocol::OpenAiResponses
                    || p.definition()
                        .cached_models
                        .iter()
                        .any(|m| m.id == *id && p.bridges_client_search(m))
            })
}

fn compose_body(
    template: &Value,
    mut input: Vec<Value>,
    appended: &[Value],
    engine: &ContextEngine,
    inject_tools: bool,
    note: &str,
    native_messages: bool,
) -> Value {
    let mut body = template.clone();
    input.extend(appended.iter().cloned());
    // The state rides at the end of the input instead of the instructions: an
    // instruction that changes every round would invalidate the provider prefix
    // cache, while an appended message only extends it.
    if !note.is_empty() {
        let text = format!("<context_state>\n{note}</context_state>");
        input.push(super::internal_message(
            if native_messages { "user" } else { "developer" },
            text,
        ));
    }
    body["input"] = Value::Array(input);
    let guidance = if inject_tools {
        GUIDANCE
    } else {
        GUIDANCE_WITHOUT_TOOLS
    };
    // Guidance is Mixin's own text: hand it over separately so a provider that
    // replaces the client system prompt keeps it while passthrough providers
    // receive the historical merged `instructions` value.
    body[super::INTERNAL_INSTRUCTIONS_FIELD] = Value::String(guidance.to_owned());
    if let Some(object) = body.as_object_mut() {
        object.remove("previous_response_id");
    }
    // The round already owns its template copy, including the tool schemas.
    let mut tools = body
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    tools.retain(|tool| !tool_name(tool).is_some_and(is_context_tool));
    if inject_tools {
        tools.extend(engine.tool_definitions());
    }
    body["tools"] = Value::Array(tools);
    body
}

/// Reports how full the view is and which range is safe to fold next.
fn pressure_note(
    engine: &ContextEngine,
    session: &str,
    view: &crate::context::TurnView,
    guidance_only: bool,
) -> Result<String, GatewayError> {
    engine
        .pressure_note(session, view, !guidance_only)
        .map_err(Into::into)
}

/// Replaces the input with a view read from the archive without injecting the
/// internal tools, so a disabled session keeps its compressed history.
fn compose_read_only_body(mut body: Value, items: Vec<Value>) -> Value {
    body["input"] = Value::Array(items);
    if let Some(object) = body.as_object_mut() {
        object.remove("previous_response_id");
    }
    body
}

fn tool_name(tool: &Value) -> Option<&str> {
    tool.get("name")
        .and_then(Value::as_str)
        .or_else(|| tool.pointer("/function/name").and_then(Value::as_str))
}

fn is_tool_call(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("function_call" | "custom_tool_call")
    )
}

fn internal_tool_name(item: &Value) -> Option<&str> {
    if !is_tool_call(item) {
        return None;
    }
    item.get("name")
        .and_then(Value::as_str)
        .filter(|name| is_context_tool(name))
}

pub(super) fn is_client_action(item: &Value) -> bool {
    if item["type"] == "tool_search_call" {
        return item["execution"] == "client";
    }
    if internal_tool_name(item).is_some() {
        return false;
    }
    item.get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| CLIENT_ACTION_TYPES.contains(&kind))
}

pub(super) fn tool_arguments(item: &Value) -> Value {
    match item.get("arguments").or_else(|| item.get("input")) {
        Some(Value::String(value)) if value.trim().is_empty() => Value::Null,
        Some(Value::String(value)) => serde_json::from_str(value).unwrap_or(Value::Null),
        Some(value) => value.clone(),
        None => Value::Null,
    }
}

pub(super) fn normalized_call(item: &Value, call_id: &str) -> Value {
    let mut call = json!({
        "type": item.get("type").cloned().unwrap_or(Value::Null),
        "call_id": call_id,
        "name": item.get("name").cloned().unwrap_or(Value::Null),
    });
    if let Some(arguments) = item.get("arguments") {
        call["arguments"] = arguments.clone();
    }
    if let Some(input) = item.get("input") {
        call["input"] = input.clone();
    }
    call
}

pub(super) fn tool_output_item(call: &Value, content: String) -> Value {
    let kind = match call.get("type").and_then(Value::as_str) {
        Some("custom_tool_call") => "custom_tool_call_output",
        _ => "function_call_output",
    };
    json!({
        "type": kind,
        "call_id": call.get("call_id").cloned().unwrap_or(Value::Null),
        "output": content,
    })
}

/// Routing needs the original body. Only callers that still use the client
/// history after replay need a copy of `input`, never the entire request.
pub(crate) enum ContextBody<'a> {
    Consume(&'a mut Value),
    Preserve(&'a Value),
}

/// Restores the same client-visible history for ordinary turns and compaction.
/// A checkpoint must be authenticated and expanded before syncing the archive.
///
/// Syncing and rendering hold the store lock and walk the whole history. On a
/// large session that runs for many seconds, so it leaves the tokio worker or
/// `/healthz` and the log timers stall with it.
pub(crate) async fn context_input(
    engine: &Arc<ContextEngine>,
    session: &str,
    headers: &HeaderMap,
    request: ContextBody<'_>,
    window_tokens: u64,
) -> Result<TurnView, GatewayError> {
    // Compaction only reconstructs history; it never invokes the client's tools.
    context_input_scoped(
        engine,
        session,
        headers,
        request,
        window_tokens,
        ChainScope::Ready,
    )
    .await
}

async fn context_input_scoped(
    engine: &Arc<ContextEngine>,
    session: &str,
    headers: &HeaderMap,
    request: ContextBody<'_>,
    window_tokens: u64,
    scope: ChainScope,
) -> Result<TurnView, GatewayError> {
    let body: &Value = match &request {
        ContextBody::Consume(body) => body,
        ContextBody::Preserve(body) => body,
    };
    // Desktop forks have their own explicit thread ID and no parent hint.
    // Other session identifiers keep the existing checkpoint binding.
    let allow_desktop_fork = headers
        .get("thread-id")
        .is_some_and(|value| !value.is_empty());
    let parent_session = super::stable_session_routing(headers, body)?
        .filter(|routing| routing.hash_key != routing.context_hash_key)
        .and_then(|routing| {
            session
                .split_once(SESSION_SEPARATOR)
                .map(|(client, _)| format!("{client}{SESSION_SEPARATOR}{}", routing.hash_key))
        });
    let engine = Arc::clone(engine);
    let session = session.to_owned();
    let previous = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let input = match request {
        ContextBody::Consume(body) => body
            .as_object_mut()
            .and_then(|fields| fields.remove("input")),
        ContextBody::Preserve(body) => body.get("input").cloned(),
    };
    tokio::task::spawn_blocking(move || {
        prepare_context_input(
            &engine,
            &session,
            parent_session.as_deref(),
            allow_desktop_fork,
            input,
            previous.as_deref().map(|id| (id, scope)),
            window_tokens,
        )
    })
    .await
    .map_err(|error| {
        GatewayError::Other(anyhow::anyhow!("join context view preparation: {error}"))
    })?
}

/// Internal rounds only refresh committed segments, which still renders the
/// whole view under the store lock.
async fn current_view_off_runtime(
    engine: &Arc<ContextEngine>,
    session: &str,
    window_tokens: u64,
) -> Result<TurnView, GatewayError> {
    let engine = Arc::clone(engine);
    let session = session.to_owned();
    tokio::task::spawn_blocking(move || engine.current_view(&session, window_tokens, None))
        .await
        .map_err(|error| {
            GatewayError::Other(anyhow::anyhow!("join context view preparation: {error}"))
        })?
        .map_err(GatewayError::Other)
}

fn prepare_context_input(
    engine: &ContextEngine,
    session: &str,
    parent_session: Option<&str>,
    allow_desktop_fork: bool,
    input: Option<Value>,
    previous: Option<(&str, ChainScope)>,
    window_tokens: u64,
) -> Result<TurnView, GatewayError> {
    let incoming = match input {
        Some(Value::Array(mut items)) => {
            items.retain(|item| {
                item.get("type").and_then(Value::as_str) != Some("compaction_trigger")
            });
            items
        }
        Some(Value::String(text)) => vec![json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": text}],
        })],
        None if previous.is_some() => Vec::new(),
        _ => {
            return Err(GatewayError::BadRequest(
                "context input must be a string or array".to_owned(),
            ));
        }
    };
    if incoming.iter().any(checkpoint::is_checkpoint_item) {
        let secret = crate::config::ensure_compaction_secret().map_err(GatewayError::Other)?;
        return engine
            .begin_checkpoint_turn(
                session,
                parent_session,
                allow_desktop_fork,
                &incoming,
                &secret,
                window_tokens,
            )
            .map_err(|error| GatewayError::BadRequest(error.to_string()));
    }
    match previous {
        Some((previous, scope)) => engine
            .begin_chained_turn(session, previous, incoming, window_tokens, scope)
            .map_err(|error| GatewayError::BadRequest(error.to_string())),
        None => engine
            .current_view(session, window_tokens, Some(Cow::Owned(incoming)))
            .map_err(|error| GatewayError::BadRequest(error.to_string())),
    }
}

/// Like [`context_session`], but only for clients that named their session.
/// Checkpoints are bound to the session that issued them, so an identity derived
/// from the conversation text must never issue or resolve one.
pub(crate) fn explicit_context_session(
    executor: &GatewayExecutor,
    headers: &HeaderMap,
    body: &Value,
) -> Result<Option<String>, GatewayError> {
    if super::stable_session_routing(headers, body)?.is_none_or(|routing| routing.derived) {
        return Ok(None);
    }
    context_session(executor, headers, body)
}

/// Session identity is the authenticated client plus the explicit thread or
/// session the client sent. Backend account affinity must not merge archives.
pub(crate) fn context_session(
    executor: &GatewayExecutor,
    headers: &HeaderMap,
    body: &Value,
) -> Result<Option<String>, GatewayError> {
    let Some(routing) = super::stable_session_routing(headers, body)? else {
        return Ok(None);
    };
    let client = executor.client_identity(headers);
    let base = format!("{client}{SESSION_SEPARATOR}{}", routing.context_hash_key);
    let Some(engine) = executor.context_engine() else {
        return Ok(Some(base));
    };
    // One client session id can carry several personas; the engine keeps the
    // main conversation on the raw key and forks auxiliary ones away from it.
    let instructions = body.get("instructions").and_then(Value::as_str);
    let previous = body.get("previous_response_id").and_then(Value::as_str);
    let items: &[Value] = body
        .get("input")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    engine
        .session_identity(&base, instructions, items, previous)
        .map(Some)
        .map_err(|error| {
            if error.is::<crate::context::AmbiguousResponseId>() {
                GatewayError::BadRequest(error.to_string())
            } else {
                GatewayError::Other(error)
            }
        })
}
