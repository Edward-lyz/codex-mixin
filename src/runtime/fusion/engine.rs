use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::future::join_all;

use crate::config::{FusionEffort, FusionWorkflowPattern};
use crate::error::{ErrorReason, client_message};
use crate::gateway::FusionContextTurn;

use super::analysis::*;
use super::health::{rank_healthy_single, resolve_fast_model};
use super::policy::{TurnPlan, plan_turn};
use super::prompts::*;
use super::render::*;
use super::scorer::score_turn;
use super::session::{DeferredTurnGate, FusionRuntime, PendingStep, TurnProbes};
use super::types::*;
use super::*;

#[derive(Clone)]
pub struct FusionEngine {
    executor: GatewayExecutor,
    profile: FusionProfile,
    downstream_model: String,
    headers: HeaderMap,
    runtime: Arc<FusionRuntime>,
}

impl FusionEngine {
    fn progress_event(&self, delta: &str) -> Bytes {
        progress_event(
            &self.downstream_model,
            self.profile.show_intermediate_results,
            delta,
        )
    }

    pub(crate) fn new(
        executor: &GatewayExecutor,
        profile: &FusionProfile,
        requested_model: Option<&str>,
    ) -> Self {
        // Keep profile identity stable for ownership and policy, but reply to
        // slash-free clients under the exact model ID they selected.
        let downstream_model = requested_model
            .filter(|model| crate::provider::unflatten_model_id(model).is_some())
            .map_or_else(|| profile.model_slug(), str::to_owned);
        Self {
            executor: executor.clone(),
            profile: profile.clone(),
            downstream_model,
            headers: HeaderMap::new(),
            runtime: Arc::default(),
        }
    }

    pub(crate) fn with_headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }

    pub(crate) fn with_runtime(mut self, runtime: Arc<FusionRuntime>) -> Self {
        self.runtime = runtime;
        self
    }

    pub(crate) async fn stream_final_continuation(
        &self,
        body: Value,
        routing: Option<&UpstreamRouting>,
    ) -> Result<ResponseStream, GatewayError> {
        self.stream_final_continuation_and_body(body, routing)
            .await
            .map(|(stream, _)| stream)
    }

    /// Routes tool continuations within an active turn to the exact model that
    /// emitted the referenced tool call or response (handling interleaved or
    /// sessionless turns cleanly), falling back to the session's sticky root
    /// model and then the profile's active model. When a Cascade or Critique
    /// review gate was deferred during intermediate tool execution, evaluates
    /// that gate once when the model emits its final answer (no tool calls).
    pub(crate) async fn stream_final_continuation_and_body(
        &self,
        body: Value,
        routing: Option<&UpstreamRouting>,
    ) -> Result<(ResponseStream, Value), GatewayError> {
        let fusion_model = self.downstream_model.clone();
        let active_model = self.continuation_model(&body, routing);
        if self.profile.mode == FusionMode::Orchestration {
            let previous_response_id = body.get("previous_response_id").and_then(Value::as_str);
            let call_ids = extract_continuation_call_ids(&body);
            // A repair can itself call tools. Reattach only the review for
            // this exact step, after preparing the unmodified client history.
            if let Some(route) = routing.filter(|r| !r.derived)
                && let Some(state) = self
                    .runtime
                    .session_state(&self.profile.id, &route.session_id)
                && let Some(PendingStep::Repair {
                    client,
                    context_hash_key,
                    task_id,
                    plan,
                    feedback,
                }) = state.pending
                && plan.root_model == active_model
                && context_hash_key == route.context_hash_key
                && client == self.executor.client_identity(&self.headers)
                && let Some((_, call_id, task)) = replayed_task_prefix(&body)
                && state.pending_calls.iter().any(|id| id == call_id)
                && task_id == uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, task.as_bytes())
            {
                let context =
                    FusionContextTurn::prepare(&self.executor, &body, &self.headers).await?;
                let mut repair_body = body.clone();
                continue_repair(&mut repair_body, &feedback);
                let stream = self.clone().stream_repaired_final(
                    (*plan).clone(),
                    repair_body,
                    routing.cloned(),
                    Vec::new(),
                    context,
                    // Consume the one continuation reminder. Re-arming it here
                    // would repeat the same critique on every later tool call.
                    None,
                );
                return Ok((stream, body));
            }
            let pending = self.runtime.deferred_gate_for_continuation(
                &self.profile.id,
                previous_response_id,
                &call_ids,
                routing.map(|r| r.session_id.as_str()),
            );
            let review = if let Some(gate) = pending {
                Some((gate.to_final_plan(), gate))
            } else if let Some(routing) = routing
                && !routing.derived
                && previous_response_id.is_none()
                && self
                    .runtime
                    .owner_for_continuation(&self.profile.id, None, &call_ids)
                    .is_none()
                && let Some((prefix, call_id, task)) = replayed_task_prefix(&body)
                && let Some(spent) = self.runtime.take_pending_replay(
                    &self.profile.id,
                    &routing.session_id,
                    call_id,
                    &task,
                )
            {
                // Live reload may have invalidated all old credential bindings.
                // Plan from the replayed prompt and current access only. A
                // continuation with a known owner must never be re-reviewed.
                let signals = score_turn(&body, Some(prefix));
                let mut plan = plan_turn(
                    &self.executor,
                    &self.runtime,
                    &self.profile,
                    signals,
                    Some(routing),
                )
                .await?;
                if plan.pattern == FusionWorkflowPattern::Single {
                    None
                } else {
                    plan.rule_id.push_str("+replay");
                    let gate = Arc::new(DeferredTurnGate::from_plan(&plan, task));
                    gate.draft_elapsed_ms.store(spent, Ordering::Relaxed);
                    tracing::info!(profile_id = %self.profile.id, rule_id = %plan.rule_id,
                        "fusion recovered pending review from replayed tool turn");
                    Some((plan, gate))
                }
            } else {
                None
            };
            if let Some((plan, gate)) = review {
                let context =
                    FusionContextTurn::prepare(&self.executor, &body, &self.headers).await?;
                let returned_body = body.clone();
                let stream = match plan.pattern {
                    FusionWorkflowPattern::Cascade => self.clone().stream_cascade_workflow(
                        plan,
                        body,
                        routing.cloned(),
                        context,
                        Some(gate),
                    ),
                    FusionWorkflowPattern::Critique => self.clone().stream_critique_workflow(
                        plan,
                        body,
                        routing.cloned(),
                        context,
                        Some(gate),
                    ),
                    FusionWorkflowPattern::Single => {
                        self.clone()
                            .stream_single_workflow(plan, body, routing.cloned(), context)
                    }
                };
                return Ok((stream, returned_body));
            }
        }
        let plan = fusion_request_plan(
            &self.executor,
            &active_model,
            body,
            routing,
            Some(fusion_model),
        )?;
        let (stream, returned_body) = self
            .executor
            .stream_and_return_body(plan, &self.headers)
            .await?;
        let observed = observe_response_owners(
            stream,
            Arc::clone(&self.runtime),
            self.profile.id.clone(),
            active_model,
            || {},
        );
        Ok((observed, returned_body))
    }

    fn continuation_model(&self, body: &Value, routing: Option<&UpstreamRouting>) -> String {
        if self.profile.mode == FusionMode::Orchestration {
            let referenced = self.profile.referenced_models();
            let previous_response_id = body.get("previous_response_id").and_then(Value::as_str);
            let call_ids = extract_continuation_call_ids(body);
            if let Some(owner) = self.runtime.owner_for_continuation(
                &self.profile.id,
                previous_response_id,
                &call_ids,
            ) && referenced.iter().any(|model| *model == owner)
            {
                return owner;
            }
            if let Some(routing) = routing
                && let Some(sticky_root) = self
                    .runtime
                    .active_root_model(&self.profile.id, &routing.session_id)
                && referenced.iter().any(|model| *model == sticky_root)
            {
                return sticky_root;
            }
        }
        self.profile.active_model_now().to_owned()
    }

    fn finish_gate(&self, gate: Option<&Arc<DeferredTurnGate>>, routing: Option<&UpstreamRouting>) {
        if let Some(gate) = gate {
            gate.mark_done();
        }
        if let Some(routing) = routing {
            self.runtime
                .clear_session_gate(&self.profile.id, &routing.session_id);
        }
    }

    pub(crate) fn stream_with_routing(
        self,
        body: Value,
        routing: Option<UpstreamRouting>,
    ) -> ResponseStream {
        if self.profile.mode == FusionMode::TimeRotation {
            return self.stream_time_rotation(body, routing);
        }
        if let Some(r) = routing.as_ref() {
            // Always clear any leftover deferred gate from a previously aborted
            // or failed turn before planning a new user turn.
            self.runtime
                .clear_session_gate(&self.profile.id, &r.session_id);
        }
        let stream = async_stream::stream! {
            let context = match FusionContextTurn::prepare(&self.executor, &body, &self.headers).await {
                Ok(context) => context,
                Err(error) => {
                    yield Ok(failed_event(&self.downstream_model, &client_message(&error)));
                    return;
                }
            };
            let signals = score_turn(&body, context.as_ref().map(|turn| turn.view.items.as_slice()));
            let plan = match plan_turn(
                &self.executor, &self.runtime, &self.profile, signals, routing.as_ref(),
            ).await {
                Ok(plan) => plan,
                Err(error) => {
                    yield Ok(failed_event(&self.downstream_model, &client_message(&error)));
                    return;
                }
            };
            let mut workflow = match plan.pattern {
                FusionWorkflowPattern::Single => self.stream_single_workflow(plan, body, routing, context),
                FusionWorkflowPattern::Cascade => self.stream_cascade_workflow(plan, body, routing, context, None),
                FusionWorkflowPattern::Critique => self.stream_critique_workflow(plan, body, routing, context, None),
            };
            while let Some(chunk) = workflow.next().await {
                yield chunk;
            }
        };
        stream.boxed()
    }

    fn record_root_success_with_step(
        &self,
        model: &str,
        pattern: FusionWorkflowPattern,
        plan: &TurnPlan,
        routing: Option<&UpstreamRouting>,
        pending: Option<PendingStep>,
        call_ids: &[String],
    ) {
        self.runtime.record_model_success(model);
        if let Some(routing) = routing {
            self.runtime.record_session_turn(
                &self.profile,
                &routing.session_id,
                model,
                pattern,
                plan.signals.complexity,
                plan.signals.context_tokens_est,
                pending,
                call_ids,
            );
        }
    }

    fn record_root_success(
        &self,
        model: &str,
        pattern: FusionWorkflowPattern,
        plan: &TurnPlan,
        routing: Option<&UpstreamRouting>,
    ) {
        self.record_root_success_with_step(model, pattern, plan, routing, None, &[]);
    }

    fn stream_time_rotation(self, body: Value, routing: Option<UpstreamRouting>) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.downstream_model.clone();
            let active_model = self.profile.active_model_now().to_owned();
            match stream_fusion_response(
                &self.executor,
                &active_model,
                body,
                &self.headers,
                routing.as_ref(),
                Some(&fusion_model),
                None,
            )
            .await
            {
                Ok(mut active_stream) => {
                    while let Some(chunk) = active_stream.next().await {
                        yield chunk;
                    }
                }
                Err(error) => {
                    // Provider details stay hidden, so a relayed failure needs its own text.
                    let (message, reason) = if is_recoverable_upstream_error(&error) {
                        ("upstream request failed".to_owned(), Some(ErrorReason::ProviderUnavailable))
                    } else {
                        (error.to_string(), None)
                    };
                    tracing::warn!(model = active_model, error = %message, "fusion time route failed");
                    let text = match ErrorReason::of(&error).or(reason) {
                        Some(reason) => reason.describe(&message),
                        None => message,
                    };
                    yield Ok(failed_event(&fusion_model, &text));
                }
            }
        };
        stream.boxed()
    }

    fn stream_single_workflow(
        self,
        plan: TurnPlan,
        body: Value,
        routing: Option<UpstreamRouting>,
        context: Option<FusionContextTurn>,
    ) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.downstream_model.clone();
            if let Some(note) = single_progress_note(&plan, self.profile.show_intermediate_results) {
                yield Ok::<Bytes, Infallible>(self.progress_event(&note));
            }
            let mut single_body = body.clone();
            single_body["model"] = Value::String(plan.root_model.clone());
            single_body["stream"] = Value::Bool(true);
            apply_planned_effort(
                &self.executor,
                &plan.root_model,
                &mut single_body,
                plan.root_effort.as_deref(),
                true,
            );

            match stream_fusion_response(
                &self.executor,
                &plan.root_model,
                single_body,
                &self.headers,
                routing.as_ref(),
                Some(&fusion_model),
                context,
            )
            .await
            {
                Ok(active_stream) => {
                    let engine = self.clone();
                    let success_plan = plan.clone();
                    let success_routing = routing.clone();
                    let mut observed = observe_response_owners(
                        active_stream,
                        Arc::clone(&self.runtime),
                        self.profile.id.clone(),
                        plan.root_model.clone(),
                        move || engine.record_root_success(
                            &success_plan.root_model,
                            FusionWorkflowPattern::Single,
                            &success_plan,
                            success_routing.as_ref(),
                        ),
                    );
                    while let Some(chunk) = observed.next().await {
                        yield chunk;
                    }
                }
                Err(primary_error) => {
                    if is_transient_gateway_error(&primary_error) {
                        self.runtime
                            .record_transient_failure(&plan.root_model, primary_error.to_string());
                    }
                    let mut probes = TurnProbes::default();
                    let fallback = if is_recoverable_upstream_error(&primary_error) {
                        let fast_model = resolve_fast_model(
                            &self.executor, &self.runtime, &self.profile, &mut probes,
                        );
                        let mut skipped = plan.skipped_models.clone();
                        rank_healthy_single(
                            &self.executor,
                            &self.runtime,
                            &self.profile,
                            &fast_model,
                            None,
                            Some(&plan.root_model),
                            plan.signals,
                            &plan.image_capabilities,
                            &mut skipped,
                            &mut probes,
                        )
                    } else {
                        None
                    };
                    if let Some((fallback, _)) = fallback {
                        probes.retain_models(&[&fallback]);
                        self.runtime.metrics().record_runtime_fallback();
                        tracing::warn!(
                            profile_id = %self.profile.id,
                            failed_model = %plan.root_model,
                            fallback_model = %fallback,
                            error = %primary_error,
                            "fusion single model failed; falling back to healthy single"
                        );
                        yield Ok(self.progress_event(
                            &format!(
                                "Fusion fallback: {} failed; switching to {}...",
                                plan.root_model, fallback
                            ),
                        ));
                        let mut fallback_body = body;
                        fallback_body["model"] = Value::String(fallback.clone());
                        fallback_body["stream"] = Value::Bool(true);
                        apply_planned_effort(
                            &self.executor,
                            &fallback,
                            &mut fallback_body,
                            plan.root_effort.as_deref(),
                            true,
                        );
                        match stream_fusion_response(
                            &self.executor,
                            &fallback,
                            fallback_body,
                            &self.headers,
                            routing.as_ref(),
                            Some(&fusion_model),
                            None,
                        )
                        .await
                        {
                            Ok(fallback_stream) => {
                                let success_model = fallback.clone();
                                let mut observed = observe_response_owners(
                                    fallback_stream,
                                    Arc::clone(&self.runtime),
                                    self.profile.id.clone(),
                                    fallback,
                                    move || self.record_root_success(
                                        &success_model,
                                        FusionWorkflowPattern::Single,
                                        &plan,
                                        routing.as_ref(),
                                    ),
                                );
                                while let Some(chunk) = observed.next().await {
                                    yield chunk;
                                }
                                return;
                            }
                            Err(fallback_error) => {
                                if is_transient_gateway_error(&fallback_error) {
                                    self.runtime.record_transient_failure(
                                        &fallback,
                                        fallback_error.to_string(),
                                    );
                                }
                                tracing::warn!(
                                    model = %fallback,
                                    error = %fallback_error,
                                    "fusion fallback single model failed"
                                );
                                yield Ok(failed_event(&fusion_model, &client_message(&fallback_error)));
                                return;
                            }
                        }
                    }
                    tracing::warn!(
                        model = %plan.root_model,
                        error = %primary_error,
                        "fusion single model request failed"
                    );
                    yield Ok(failed_event(&fusion_model, &client_message(&primary_error)));
                }
            }
        };
        stream.boxed()
    }

    fn stream_cascade_workflow(
        self,
        plan: TurnPlan,
        body: Value,
        routing: Option<UpstreamRouting>,
        mut context: Option<FusionContextTurn>,
        deferred_gate: Option<Arc<DeferredTurnGate>>,
    ) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.downstream_model.clone();
            let Some(draft_model) = plan.draft_model.clone() else {
                yield Ok(failed_event(&fusion_model, "Cascade plan has no draft model"));
                return;
            };
            let judge_model = plan
                .judge_model
                .clone()
                .unwrap_or_else(|| self.profile.judge_model.clone());
            let is_continuation = deferred_gate.is_some();
            // Capture task & execution evidence BEFORE `collect_fusion_response`
            // because `FusionContextTurn::stream` takes `context.view.items`.
            let history_before_draft = context
                .as_ref()
                .map(|turn| turn.view.items.as_slice())
                .unwrap_or_else(|| {
                    body["input"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                });
            let mut task = extract_user_task(&body, Some(history_before_draft));
            if let Some(gate) = deferred_gate.as_ref()
                && task.trim_end().ends_with("<CURRENT_REQUEST>\n\n</CURRENT_REQUEST>")
                && !gate.task_snapshot.trim().is_empty()
            {
                task = gate.task_snapshot.clone();
            }
            let turn_evidence = is_continuation
                .then(|| extract_turn_execution_evidence(history_before_draft))
                .flatten();

            if !is_continuation {
                yield Ok::<Bytes, Infallible>(self.progress_event(
                    &format!(
                        "Fusion [{} \u{00b7} {}]: Cascade drafting with {}...",
                        plan.effort.as_str(),
                        plan.rule_id,
                        draft_model
                    ),
                ));
            }

            let mut draft_body = body.clone();
            draft_body["model"] = Value::String(draft_model.clone());
            draft_body["stream"] = Value::Bool(true);
            apply_planned_effort(
                &self.executor,
                &draft_model,
                &mut draft_body,
                plan.draft_effort.as_deref(),
                false,
            );

            // A fast model must not get a fresh full timeout on every tool
            // continuation. Keep the judge and the repair call independent.
            let spent = deferred_gate.as_ref()
                .map_or(0, |gate| gate.draft_elapsed_ms.load(Ordering::Relaxed));
            let remaining = self.profile.timeout_ms.saturating_sub(spent);
            let started = tokio::time::Instant::now();
            let draft_result = if remaining == 0 {
                None
            } else {
                tokio::time::timeout(
                    Duration::from_millis(remaining),
                    collect_fusion_response(
                        &self.executor,
                        &draft_model,
                        draft_body,
                        &self.headers,
                        routing.as_ref(),
                        context.as_mut(),
                    ),
                ).await.ok()
            };
            let attempt_ms = if draft_result.is_some() {
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX).min(remaining)
            } else {
                remaining
            };
            if let Some(gate) = &deferred_gate {
                gate.draft_elapsed_ms.fetch_add(attempt_ms, Ordering::Relaxed);
            }

            let collected_draft = match draft_result {
                Some(Ok(collected)) if is_incomplete_response(&collected) => {
                    self.runtime.record_model_success(&draft_model);
                    self.runtime.metrics().record_cascade_repaired();
                    let draft_summary = summarize_collected_response(&collected);
                    tracing::warn!(
                        profile_id = %self.profile.id,
                        draft_model = %draft_model,
                        "fusion cascade draft was truncated (incomplete); escalating to strong model"
                    );
                    yield Ok(self.progress_event(
                        &format!(
                            "Cascade draft from {} was truncated; escalating to {}...",
                            draft_model, plan.root_model
                        ),
                    ));
                    self.finish_gate(deferred_gate.as_ref(), routing.as_ref());
                    let mut repair_body = body;
                    let feedback = (!draft_summary.trim().is_empty()).then(|| {
                        inject_cascade_repair_context(
                            &mut repair_body,
                            &draft_model,
                            &draft_summary,
                            None,
                            &["initial draft was truncated (max_output_tokens)".to_owned()],
                            "Complete the answer cleanly without truncation.",
                        ).into()
                    });
                    let mut repair_stream =
                        self.stream_repaired_final(plan, repair_body, routing, Vec::new(), context, feedback);
                    while let Some(chunk) = repair_stream.next().await {
                        yield chunk;
                    }
                    return;
                }
                Some(Ok(collected)) if !summarize_collected_response(&collected).trim().is_empty() => {
                    self.runtime.record_model_success(&draft_model);
                    collected
                }
                Some(Ok(_)) => {
                    self.runtime.metrics().record_runtime_fallback();
                    tracing::warn!(
                        profile_id = %self.profile.id,
                        draft_model = %draft_model,
                        "fusion cascade draft was empty; escalating to strong model"
                    );
                    yield Ok(self.progress_event(
                        &format!(
                            "Cascade draft from {} was empty; escalating to {}...",
                            draft_model, plan.root_model
                        ),
                    ));
                    self.finish_gate(deferred_gate.as_ref(), routing.as_ref());
                    let mut repair_stream = self.stream_repaired_final(
                        plan,
                        body,
                        routing,
                        Vec::new(),
                        context,
                        None,
                    );
                    while let Some(chunk) = repair_stream.next().await {
                        yield chunk;
                    }
                    return;
                }
                Some(Err(error)) => {
                    if is_transient_gateway_error(&error) {
                        self.runtime
                            .record_transient_failure(&draft_model, error.to_string());
                    }
                    self.runtime.metrics().record_runtime_fallback();
                    tracing::warn!(
                        profile_id = %self.profile.id,
                        draft_model = %draft_model,
                        error = %error,
                        "fusion cascade draft failed; escalating to strong model"
                    );
                    yield Ok(self.progress_event(
                        &format!(
                            "Cascade draft {} failed; escalating to {}...",
                            draft_model, plan.root_model
                        ),
                    ));
                    self.finish_gate(deferred_gate.as_ref(), routing.as_ref());
                    let mut repair_stream = self.stream_repaired_final(
                        plan,
                        body,
                        routing,
                        Vec::new(),
                        context,
                        None,
                    );
                    while let Some(chunk) = repair_stream.next().await {
                        yield chunk;
                    }
                    return;
                }
                None => {
                    // A single stalled call is a provider health signal. Using
                    // up the allowance over many successful calls is not.
                    if !is_continuation {
                        self.runtime.record_transient_failure(&draft_model, "cascade draft timeout".to_owned());
                        self.runtime.metrics().record_runtime_fallback();
                    }
                    self.runtime.metrics().record_cascade_repaired();
                    tracing::warn!(
                        profile_id = %self.profile.id,
                        draft_model = %draft_model,
                        spent_ms = spent.saturating_add(attempt_ms),
                        remaining_ms = remaining.saturating_sub(attempt_ms),
                        attempt_ms,
                        cause = if is_continuation { "cumulative_budget" } else { "upstream_timeout" },
                        "fusion cascade draft budget exhausted; escalating to strong model"
                    );
                    yield Ok(self.progress_event(
                        &format!(
                            "Cascade draft {} reached its time budget; escalating to {}...",
                            draft_model, plan.root_model
                        ),
                    ));
                    self.finish_gate(deferred_gate.as_ref(), routing.as_ref());
                    let mut repair_body = body;
                    let feedback = inject_cascade_repair_context(
                        &mut repair_body,
                        &draft_model,
                        turn_evidence.as_deref().unwrap_or("No final draft was produced."),
                        None,
                        &["Draft time budget exhausted before a final answer.".to_owned()],
                        "Take over the existing work. Inspect the current state and verify the requested behavior. Preserve correct edits and complete any unfinished work.",
                    );
                    let mut repair_stream = self.stream_repaired_final(
                        plan,
                        repair_body,
                        routing,
                        Vec::new(),
                        context,
                        Some(feedback.into()),
                    );
                    while let Some(chunk) = repair_stream.next().await {
                        yield chunk;
                    }
                    return;
                }
            };

            if is_tool_execution_step(&collected_draft) {
                let gate = deferred_gate.unwrap_or_else(|| {
                    let gate = DeferredTurnGate::from_plan(&plan, task.clone());
                    gate.draft_elapsed_ms.store(attempt_ms, Ordering::Relaxed);
                    Arc::new(gate)
                });
                if !is_continuation && self.profile.show_intermediate_results {
                    yield Ok(self.progress_event(
                        "Tool execution step; deferring cascade judge until final answer.",
                    ));
                }
                let replay = replay_collected_response(&collected_draft, &fusion_model, &[]);
                if let Some(turn) = context { turn.record_completed(&replay.response); }
                self.record_root_success_with_step(
                    &draft_model,
                    FusionWorkflowPattern::Cascade,
                    &plan,
                    routing.as_ref(),
                    Some(PendingStep::Review(Arc::clone(&gate))),
                    &replay.call_ids,
                );
                self.runtime.record_turn_owners_with_gate(
                    &self.profile.id,
                    &draft_model,
                    replay.response["id"].as_str(),
                    &replay.call_ids,
                    Some(gate),
                );
                for event in replay.events { yield Ok(event); }
                return;
            }
            let gate_guard = if let Some(gate) = deferred_gate.as_ref() {
                let Some(guard) = gate.try_begin_eval() else {
                    // Another concurrent request is already evaluating or finished
                    // this turn's gate; replay without clobbering session gate state.
                    let replay = replay_collected_response(&collected_draft, &fusion_model, &[]);
                    if let Some(turn) = context { turn.record_completed(&replay.response); }
                    self.runtime.record_model_success(&draft_model);
                    self.runtime.record_turn_owners(&self.profile.id, &draft_model, replay.response["id"].as_str(), &replay.call_ids);
                    for event in replay.events { yield Ok(event); }
                    return;
                };
                if let Some(evidence) = turn_evidence {
                    task.push_str("\n\n");
                    task.push_str(&evidence);
                }
                Some(guard)
            } else {
                None
            };
            let draft_summary = summarize_collected_response(&collected_draft);
            yield Ok(self.progress_event(
                &format!("Cascade judging draft with {}...", judge_model),
            ));

            let judge_body = cascade_judge_request(
                &self.profile,
                &judge_model,
                &task,
                &draft_summary,
                plan.judge_effort.as_deref(),
            );
            let judge_result = tokio::time::timeout(
                Duration::from_millis(self.profile.timeout_ms),
                collect_fusion_response(
                    &self.executor,
                    &judge_model,
                    judge_body,
                    &self.headers,
                    routing.as_ref(),
                    None,
                ),
            )
            .await;

            let (accepted, score, issues, guidance, summary) = match judge_result {
                Ok(Ok(judge_collected)) => {
                    self.runtime.record_model_success(&judge_model);
                    let raw = judge_collected.output_text();
                    if let Some(parsed) = parse_cascade_judge(&raw) {
                        let custom_veto = self.profile.policy.is_some()
                            && parsed.verdict == Some(CascadeVerdict::Repair);
                        let accepted = parsed.score >= plan.cascade_accept_score && !custom_veto;
                        let summary = if parsed.issues.is_empty() {
                            if parsed.repair_guidance.is_empty() {
                                if accepted {
                                    "Draft met quality threshold.".to_owned()
                                } else {
                                    "Draft requires revision.".to_owned()
                                }
                            } else {
                                parsed.repair_guidance.clone()
                            }
                        } else {
                            parsed
                                .issues
                                .iter()
                                .map(|issue| format!("- {issue}"))
                                .collect::<Vec<_>>()
                                .join("\n")
                        };
                        (
                            accepted,
                            Some(parsed.score),
                            parsed.issues,
                            parsed.repair_guidance,
                            summary,
                        )
                    } else {
                        let accept_on_unparsed = self.profile.effort == FusionEffort::Standard;
                        (
                            accept_on_unparsed,
                            None,
                            Vec::new(),
                            raw.trim().to_owned(),
                            "Judge returned unstructured output.".to_owned(),
                        )
                    }
                }
                Ok(Err(error)) => {
                    if is_transient_gateway_error(&error) {
                        self.runtime
                            .record_transient_failure(&judge_model, error.to_string());
                    }
                    self.runtime.metrics().record_runtime_fallback();
                    tracing::warn!(
                        profile_id = %self.profile.id,
                        judge_model = %judge_model,
                        error = %error,
                        "fusion cascade judge failed"
                    );
                    let accept = self.profile.effort == FusionEffort::Standard;
                    (
                        accept,
                        None,
                        Vec::new(),
                        String::new(),
                        format!("Judge failed ({error})."),
                    )
                }
                Err(_) => {
                    self.runtime
                        .record_transient_failure(&judge_model, "cascade judge timeout".to_owned());
                    self.runtime.metrics().record_runtime_fallback();
                    tracing::warn!(
                        profile_id = %self.profile.id,
                        judge_model = %judge_model,
                        "fusion cascade judge timed out"
                    );
                    let accept = self.profile.effort == FusionEffort::Standard;
                    (
                        accept,
                        None,
                        Vec::new(),
                        String::new(),
                        format!("Judge timed out after {} ms.", self.profile.timeout_ms),
                    )
                }
            };

            let mut details = Vec::new();
            if self.profile.show_intermediate_results {
                details.push(cascade_result_detail(&FusionCascadeDetail {
                    rule_id: plan.rule_id.clone(),
                    draft_model: draft_model.clone(),
                    judge_model: judge_model.clone(),
                    repair_model: (!accepted).then(|| plan.root_model.clone()),
                    score,
                    threshold: plan.cascade_accept_score,
                    accepted,
                    summary,
                }));
            }

            if accepted {
                if let Some(guard) = gate_guard {
                    guard.complete();
                }
                self.runtime.metrics().record_cascade_accepted();
                self.record_root_success(
                    &draft_model,
                    FusionWorkflowPattern::Cascade,
                    &plan,
                    routing.as_ref(),
                );
                let replay = replay_collected_response(&collected_draft, &fusion_model, &details);
                if let Some(turn) = context {
                    turn.record_completed(&replay.response);
                }
                self.runtime.record_turn_owners(
                    &self.profile.id,
                    &draft_model,
                    replay.response.get("id").and_then(Value::as_str),
                    &replay.call_ids,
                );
                let score_note = score
                    .map(|s| format!("{s}/5"))
                    .unwrap_or_else(|| "fallback".to_owned());
                yield Ok(self.progress_event(
                    &format!("Cascade accepted {draft_model} draft (score {score_note})."),
                ));
                for event in replay.events {
                    yield Ok(event);
                }
                return;
            }

            self.runtime.metrics().record_cascade_repaired();
            let score_note = score
                .map(|s| format!("{s}/5"))
                .unwrap_or_else(|| "unavailable".to_owned());
            yield Ok(self.progress_event(
                &format!(
                    "Cascade score {score_note} (threshold {}), repairing with {}...",
                    plan.cascade_accept_score, plan.root_model
                ),
            ));
            if let Some(guard) = gate_guard {
                guard.complete();
            }
            if let Some(r) = routing.as_ref() {
                self.runtime.clear_session_gate(&self.profile.id, &r.session_id);
            }
            let mut repair_body = body;
            let feedback = inject_cascade_repair_context(
                &mut repair_body,
                &draft_model,
                &draft_summary,
                score,
                &issues,
                &guidance,
            );
            let mut repair_stream =
                self.stream_repaired_final(plan, repair_body, routing, details, context, Some(feedback.into()));
            while let Some(chunk) = repair_stream.next().await {
                yield chunk;
            }
        };
        stream.boxed()
    }

    fn stream_critique_workflow(
        self,
        plan: TurnPlan,
        original_body: Value,
        routing: Option<UpstreamRouting>,
        mut context: Option<FusionContextTurn>,
        deferred_gate: Option<Arc<DeferredTurnGate>>,
    ) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.downstream_model.clone();
            let is_continuation = deferred_gate.is_some();
            let authorized_cwd = if self.profile.critic_tools.enabled {
                let current_task = extract_user_task(&original_body, None);
                authorize_workspace_tools(&self.profile, &self.headers, &original_body, &current_task)
            } else {
                None
            };
            let tool_executor = authorized_cwd
                .as_deref()
                .and_then(|dir| CriticToolExecutor::new(dir).ok());

            if !is_continuation {
                yield Ok::<Bytes, Infallible>(self.progress_event(
                    &format!(
                        "Fusion [{} \u{00b7} {}]: Critique drafting with root {}...",
                        plan.effort.as_str(),
                        plan.rule_id,
                        plan.root_model
                    ),
                ));
            }

            let body = original_body;
            // Capture task & execution evidence BEFORE `collect_fusion_response`
            // because `FusionContextTurn::stream` takes `context.view.items`.
            let history_before_draft = context
                .as_ref()
                .map(|turn| turn.view.items.as_slice())
                .unwrap_or_else(|| {
                    body["input"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                });
            let mut task = extract_user_task(&body, Some(history_before_draft));
            if let Some(gate) = deferred_gate.as_ref()
                && task.trim_end().ends_with("<CURRENT_REQUEST>\n\n</CURRENT_REQUEST>")
                && !gate.task_snapshot.trim().is_empty()
            {
                task = gate.task_snapshot.clone();
            }
            let turn_evidence = is_continuation
                .then(|| extract_turn_execution_evidence(history_before_draft))
                .flatten();
            let mut draft_body = body.clone();
            draft_body["model"] = Value::String(plan.root_model.clone());
            draft_body["stream"] = Value::Bool(true);
            apply_planned_effort(
                &self.executor,
                &plan.root_model,
                &mut draft_body,
                plan.root_effort.as_deref(),
                true,
            );

            let draft_result = tokio::time::timeout(
                Duration::from_millis(self.profile.timeout_ms),
                collect_fusion_response(
                    &self.executor,
                    &plan.root_model,
                    draft_body,
                    &self.headers,
                    routing.as_ref(),
                    context.as_mut(),
                ),
            )
            .await;

            let collected_draft = match draft_result {
                Ok(Ok(collected)) if !summarize_collected_response(&collected).trim().is_empty() => {
                    self.runtime.record_model_success(&plan.root_model);
                    collected
                }
                other => {
                    let (recoverable, err_msg, client_text) = match other {
                        Ok(Ok(_)) => {
                            let message = "root draft returned empty output";
                            (true, message.to_owned(), ErrorReason::ProviderUnavailable.describe(message))
                        }
                        Ok(Err(err)) => {
                            if is_transient_gateway_error(&err) {
                                self.runtime
                                    .record_transient_failure(&plan.root_model, err.to_string());
                            }
                            (is_recoverable_upstream_error(&err), err.to_string(), client_message(&err))
                        }
                        Err(_) => {
                            self.runtime.record_transient_failure(
                                &plan.root_model,
                                "critique root draft timeout".to_owned(),
                            );
                            let message = format!("root {} timed out", plan.root_model);
                            let text = ErrorReason::Timeout.describe(&message);
                            (true, message, text)
                        }
                    };
                    self.finish_gate(deferred_gate.as_ref(), routing.as_ref());
                    let mut probes = TurnProbes::default();
                    let fallback_model = if recoverable {
                        let fast_model = resolve_fast_model(
                            &self.executor, &self.runtime, &self.profile, &mut probes,
                        );
                        let mut skipped = plan.skipped_models.clone();
                        rank_healthy_single(
                            &self.executor,
                            &self.runtime,
                            &self.profile,
                            &fast_model,
                            None,
                            Some(&plan.root_model),
                            plan.signals,
                            &plan.image_capabilities,
                            &mut skipped,
                            &mut probes,
                        )
                    } else {
                        None
                    };
                    let Some((fallback_model, _)) = fallback_model else {
                        tracing::warn!(
                            profile_id = %self.profile.id,
                            root_model = %plan.root_model,
                            error = %err_msg,
                            "fusion critique root draft failed with no healthy fallback"
                        );
                        yield Ok(failed_event(&fusion_model, &client_text));
                        return;
                    };
                    self.runtime.metrics().record_runtime_fallback();
                    tracing::warn!(
                        profile_id = %self.profile.id,
                        root_model = %plan.root_model,
                        fallback_model = %fallback_model,
                        error = %err_msg,
                        "fusion critique root draft failed; falling back to single"
                    );
                    let mut fallback_plan = plan;
                    probes.retain_models(&[&fallback_model]);
                    fallback_plan._probe_guards = probes.into_guards();
                    fallback_plan.pattern = FusionWorkflowPattern::Single;
                    fallback_plan.root_model = fallback_model;
                    fallback_plan.fallback_reason = Some(format!(
                        "critique root failed ({err_msg}); fell back to single"
                    ));
                    let mut single_stream =
                        self.stream_single_workflow(fallback_plan, body, routing, context);
                    while let Some(chunk) = single_stream.next().await {
                        yield chunk;
                    }
                    return;
                }
            };

            if is_tool_execution_step(&collected_draft) {
                let gate = deferred_gate
                    .unwrap_or_else(|| Arc::new(DeferredTurnGate::from_plan(&plan, task.clone())));
                if !is_continuation && self.profile.show_intermediate_results {
                    yield Ok(self.progress_event(
                        "Tool execution step; deferring critics until final answer.",
                    ));
                }
                let replay = replay_collected_response(&collected_draft, &fusion_model, &[]);
                if let Some(turn) = context { turn.record_completed(&replay.response); }
                self.record_root_success_with_step(
                    &plan.root_model,
                    FusionWorkflowPattern::Critique,
                    &plan,
                    routing.as_ref(),
                    Some(PendingStep::Review(Arc::clone(&gate))),
                    &replay.call_ids,
                );
                self.runtime.record_turn_owners_with_gate(
                    &self.profile.id,
                    &plan.root_model,
                    replay.response["id"].as_str(),
                    &replay.call_ids,
                    Some(gate),
                );
                for event in replay.events { yield Ok(event); }
                return;
            }
            let gate_guard = if let Some(gate) = deferred_gate.as_ref() {
                let Some(guard) = gate.try_begin_eval() else {
                    let replay = replay_collected_response(&collected_draft, &fusion_model, &[]);
                    if let Some(turn) = context { turn.record_completed(&replay.response); }
                    self.runtime.record_model_success(&plan.root_model);
                    self.runtime.record_turn_owners(&self.profile.id, &plan.root_model, replay.response["id"].as_str(), &replay.call_ids);
                    for event in replay.events { yield Ok(event); }
                    return;
                };
                if let Some(evidence) = turn_evidence {
                    task.push_str("\n\n");
                    task.push_str(&evidence);
                }
                Some(guard)
            } else {
                None
            };
            let draft_summary = summarize_collected_response(&collected_draft);
            let total_critics = plan.critic_models.len();
            // A reviewer that has to ask for the diff spends a tool round (and
            // sometimes the whole budget) before it can anchor a single
            // finding. Collect the workspace state once and hand it to every
            // critic up front.
            let prefetched_evidence = match tool_executor.as_ref() {
                Some(executor) => {
                    let executor = executor.clone();
                    tokio::task::spawn_blocking(move || prefetch_workspace_evidence(&executor))
                        .await
                        .unwrap_or_default()
                }
                None => Vec::new(),
            };
            let prefetched_ref = &prefetched_evidence;
            yield Ok(self.progress_event(
                &format!(
                    "Critique reviewing draft with {total_critics} cross-family critic(s)..."
                ),
            ));

            let mut pending = FuturesUnordered::new();
            for (index, critic_model) in plan.critic_models.iter().enumerate() {
                let model = critic_model.as_str();
                let gateway = &self.executor;
                let profile = &self.profile;
                let headers = &self.headers;
                let routing_ref = routing.as_ref();
                let task_ref = &task;
                let draft_ref = &draft_summary;
                let tool_exec = profile
                    .critic_tools
                    .allows_model(model)
                    .then_some(tool_executor.as_ref())
                    .flatten();
                let critic_effort = plan.critic_effort.as_deref();
                let runtime_ref = self.runtime.as_ref();
                pending.push(async move {
                    let timeout = Duration::from_millis(profile.timeout_ms);
                    let result = tokio::time::timeout(
                        timeout,
                        run_critic_model(
                            gateway,
                            runtime_ref,
                            profile,
                            model,
                            task_ref,
                            draft_ref,
                            tool_exec,
                            prefetched_ref,
                            critic_effort,
                            index,
                            headers,
                            routing_ref,
                        ),
                    )
                    .map_err(|_| {
                        format!("critic {model} timed out after {} ms", profile.timeout_ms)
                    })
                    .and_then(|res| async move { res })
                    .await;
                    (index, model, result)
                });
            }

            let mut finished = 0usize;
            let mut reviews: Vec<(usize, String, CritiqueReview)> = Vec::new();
            let mut critic_details: Vec<FusionCritiqueMember> = Vec::new();
            while let Some((index, model, result)) = pending.next().await {
                finished += 1;
                match result {
                    Ok(review) => {
                        self.runtime.record_model_success(model);
                        let verdict = review.verdict;
                        let verdict_label = match verdict {
                            CritiqueVerdict::Approve => "approved",
                            CritiqueVerdict::Revise => "requested revision",
                        };
                        critic_details.push(FusionCritiqueMember {
                            index,
                            model: model.to_owned(),
                            status: FusionCriticStatus::Completed,
                            verdict: Some(verdict),
                            text: format_critique_review(&review),
                        });
                        reviews.push((index, model.to_owned(), review));
                        yield Ok(self.progress_event(
                            &format!(
                                "Critic {model} {verdict_label} ({finished}/{total_critics})..."
                            ),
                        ));
                    }
                    Err(error) => {
                        if error.contains("timed out") {
                            self.runtime
                                .record_transient_failure(model, "critic timeout".to_owned());
                        }
                        tracing::warn!(model, error = %error, "fusion critic failed");
                        critic_details.push(FusionCritiqueMember {
                            index,
                            model: model.to_owned(),
                            status: FusionCriticStatus::Failed,
                            verdict: None,
                            text: error,
                        });
                        yield Ok(self.progress_event(
                            &format!("Critic {model} failed ({finished}/{total_critics})..."),
                        ));
                    }
                }
            }
            drop(pending);
            reviews.sort_by_key(|(index, _, _)| *index);
            critic_details.sort_by_key(|member| member.index);

            let draft_incomplete = is_incomplete_response(&collected_draft);
            let required_critics = self.profile.min_successful.min(total_critics).max(1);
            let any_revise = reviews
                .iter()
                .any(|(_, _, review)| review.requires_repair());
            // Reaching the quorum is not a reason to spend another author
            // pass: a panel that unanimously approves has nothing to add. Only
            // a real revision request, or a truncated draft the panel could
            // still look at, earns a repair pass.
            let should_revise = any_revise || (draft_incomplete && !reviews.is_empty());
            let approved = should_revise && !any_revise && !draft_incomplete;

            let mut details = Vec::new();
            if self.profile.show_intermediate_results {
                let outcome = match (should_revise, reviews.len()) {
                    (true, _) if approved => "Root finalizing approved draft",
                    (true, _) => "Revision requested from root model",
                    (_, 0) => "No valid reviews",
                    _ => "Panel approved; returning root draft",
                };
                details.push(critique_results_detail(
                    &plan.rule_id,
                    &plan.root_model,
                    &format!("{outcome} ({}/{total_critics})", reviews.len()),
                    &critic_details,
                ));
            }

            if !should_revise {
                if let Some(guard) = gate_guard {
                    guard.complete();
                }
                self.runtime.metrics().record_critique_short_circuited();
                self.record_root_success(
                    &plan.root_model,
                    FusionWorkflowPattern::Critique,
                    &plan,
                    routing.as_ref(),
                );
                let replay = replay_collected_response(&collected_draft, &fusion_model, &details);
                if let Some(turn) = context
                    && !draft_incomplete
                {
                    turn.record_completed(&replay.response);
                }
                self.runtime.record_turn_owners(
                    &self.profile.id,
                    &plan.root_model,
                    replay.response.get("id").and_then(Value::as_str),
                    &replay.call_ids,
                );
                let note = if draft_incomplete {
                    "Critique root draft was truncated and no critic completed; preserving incomplete status."
                        .to_owned()
                } else if !reviews.is_empty() {
                    format!(
                        "Critique approved by {}/{total_critics} critic(s); returning root draft directly.",
                        reviews.len()
                    )
                } else {
                    format!(
                        "Critique below minimum ({}/{required_critics}); returning root draft directly.",
                        reviews.len()
                    )
                };
                yield Ok(self.progress_event(&note));
                for event in replay.events {
                    yield Ok(event);
                }
                return;
            }

            self.runtime.metrics().record_critique_revised();
            let action = if approved { "Finalizing approved draft" } else { "Revising" };
            yield Ok(self.progress_event(
                &format!(
                    "{action} with root {} using {} critic review(s)...",
                    plan.root_model,
                    reviews.len()
                ),
            ));
            if let Some(guard) = gate_guard {
                guard.complete();
            }
            if let Some(r) = routing.as_ref() {
                self.runtime.clear_session_gate(&self.profile.id, &r.session_id);
            }
            let review_pairs = reviews
                .into_iter()
                .map(|(_, model, review)| (model, review))
                .collect::<Vec<_>>();
            let mut revised_body = body;
            let feedback = inject_critique_feedback(&mut revised_body, &draft_summary, &review_pairs);
            let mut revised_stream =
                self.stream_repaired_final(plan, revised_body, routing, details, context, Some(feedback.into()));
            while let Some(chunk) = revised_stream.next().await {
                yield chunk;
            }
        };
        stream.boxed()
    }

    fn stream_repaired_final(
        self,
        plan: TurnPlan,
        mut final_body: Value,
        routing: Option<UpstreamRouting>,
        details: Vec<FusionDetail>,
        mut context: Option<FusionContextTurn>,
        feedback: Option<Arc<str>>,
    ) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.downstream_model.clone();
            let mut revision = feedback.and_then(|feedback| {
                let route = routing.as_ref().filter(|r| !r.derived)?;
                let prefix = user_task_prefix(&final_body)?;
                let task = extract_user_task(&final_body, Some(prefix));
                let mut next_plan = plan.clone();
                next_plan._probe_guards.clear();
                Some(PendingStep::Repair {
                    client: self.executor.client_identity(&self.headers),
                    context_hash_key: route.context_hash_key.clone(),
                    task_id: uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, task.as_bytes()),
                    plan: Arc::new(next_plan),
                    feedback,
                })
            });
            final_body["model"] = Value::String(plan.root_model.clone());
            final_body["stream"] = Value::Bool(true);
            apply_planned_effort(
                &self.executor,
                &plan.root_model,
                &mut final_body,
                plan.root_effort.as_deref(),
                true,
            );

            match stream_fusion_round(
                &self.executor,
                &plan.root_model,
                final_body,
                &self.headers,
                routing.as_ref(),
                Some(&fusion_model),
                context.as_mut(),
            )
            .await
            {
                Ok(mut final_stream) => {
                    let rendered_details = render_fusion_details(&details);
                    let detail_count = rendered_details.len() as u64;
                    let detail_items = rendered_details
                        .iter()
                        .map(|detail| detail.item.clone())
                        .collect::<Vec<_>>();
                    let mut decoder = SseDecoder::default();
                    let mut details_emitted = false;
                    let mut settled = false;
                    let mut calls = Vec::new();
                    while let Some(chunk) = final_stream.next().await {
                        let bytes = match chunk {
                            Ok(bytes) => bytes,
                            Err(never) => match never {},
                        };
                        for event in decoder.push(&bytes) {
                            let event_name = event.event.as_deref().unwrap_or("message");
                            let Ok(mut payload) = serde_json::from_str::<Value>(&event.data) else {
                                yield Ok(encode_raw_event(event_name, &event.data));
                                continue;
                            };
                            let kind = payload.get("type").and_then(Value::as_str).unwrap_or(event_name);
                            let is_created = kind == "response.created";
                            let ids = record_event_owners(
                                &self.runtime,
                                &self.profile.id,
                                &plan.root_model,
                                event_name,
                                &payload,
                            );
                            if revision.is_some() {
                                calls.extend(ids);
                            }
                            if !settled && matches!(
                                kind,
                                "response.completed" | "response.incomplete"
                            ) {
                                if kind == "response.completed"
                                    && let (Some(turn), Some(response)) =
                                        (context.take(), payload.get("response"))
                                {
                                    turn.record_completed(response);
                                }
                                if kind == "response.completed" && !calls.is_empty() {
                                    calls.sort_unstable();
                                    calls.dedup();
                                    self.record_root_success_with_step(
                                        &plan.root_model, plan.pattern, &plan, routing.as_ref(),
                                        revision.take(), &calls,
                                    );
                                } else {
                                    self.record_root_success(&plan.root_model, plan.pattern, &plan, routing.as_ref());
                                }
                                settled = true;
                            }
                            patch_final_event(
                                &mut payload,
                                detail_count,
                                &detail_items,
                                &fusion_model,
                            );
                            if let Ok(encoded) = encode_event(event_name, &payload) {
                                yield Ok(encoded);
                            }
                            if is_created && !details_emitted {
                                for detail in &rendered_details {
                                    for event in &detail.events {
                                        yield Ok(event.clone());
                                    }
                                }
                                details_emitted = true;
                            }
                        }
                    }
                    if !decoder.remaining().is_empty() {
                        yield Ok(Bytes::copy_from_slice(decoder.remaining()));
                    }
                }
                Err(error) => {
                    if is_transient_gateway_error(&error) {
                        self.runtime
                            .record_transient_failure(&plan.root_model, error.to_string());
                    }
                    tracing::warn!(
                        model = %plan.root_model,
                        error = %error,
                        "fusion final model request failed"
                    );
                    yield Ok(failed_event(&fusion_model, &client_message(&error)));
                }
            }
        };
        stream.boxed()
    }
}

const WORKSPACE_ROOT_HEADER: &str = "x-codex-mixin-workspace";

/// Authorizes host read-only workspace tools for Critique review.
///
/// Never exposes host filesystem tools based solely on untrusted prompt text:
/// tools require `critic_tools.enabled == true` AND either:
/// 1. a trusted loopback host header (`x-codex-mixin-workspace` with
///    `LOOPBACK_PEER_HEADER`), or
/// 2. an explicit `critic_tools.allowed_roots` allowlist containing the
///    canonicalized candidate workspace directory.
fn authorize_workspace_tools(
    profile: &FusionProfile,
    headers: &HeaderMap,
    body: &Value,
    task: &str,
) -> Option<PathBuf> {
    if !profile.critic_tools.enabled {
        return None;
    }
    let candidate = candidate_workspace_root(profile, headers, body, task)?;
    let canonical = canonicalize_workspace_dir(&profile.id, &candidate)?;
    if !within_allowed_roots(profile, &canonical) {
        return None;
    }
    Some(canonical)
}

fn candidate_workspace_root(
    profile: &FusionProfile,
    headers: &HeaderMap,
    body: &Value,
    task: &str,
) -> Option<PathBuf> {
    if headers.contains_key(crate::gateway_access::LOOPBACK_PEER_HEADER)
        && let Some(cwd) = headers
            .get(WORKSPACE_ROOT_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(cwd));
    }
    if !profile.critic_tools.allowed_roots.is_empty() {
        return extract_environment_cwd(body, task);
    }
    tracing::debug!(
        profile_id = %profile.id,
        "fusion host workspace tools withheld: no allowed_roots or trusted loopback workspace header"
    );
    None
}

fn canonicalize_workspace_dir(profile_id: &str, candidate: &std::path::Path) -> Option<PathBuf> {
    match std::fs::canonicalize(candidate) {
        Ok(path) if path.is_dir() => Some(path),
        Ok(_) => {
            tracing::warn!(profile_id, "fusion workspace tool root is not a directory");
            None
        }
        Err(error) => {
            tracing::warn!(
                profile_id,
                error = %error,
                "fusion workspace tool root could not be canonicalized"
            );
            None
        }
    }
}

fn within_allowed_roots(profile: &FusionProfile, canonical: &std::path::Path) -> bool {
    if profile.critic_tools.allowed_roots.is_empty() {
        return true;
    }
    let authorized = profile.critic_tools.allowed_roots.iter().any(|root| {
        std::fs::canonicalize(root)
            .ok()
            .is_some_and(|allowed| canonical.starts_with(&allowed))
    });
    if !authorized {
        tracing::warn!(
            profile_id = %profile.id,
            "fusion workspace tool root rejected: outside critic_tools.allowed_roots"
        );
    }
    authorized
}

/// Observes a streamed Responses SSE response in pass-through fashion, recording
/// emitted `response.id` and `function_call`/`custom_tool_call` `call_id`s under
/// `model` so subsequent continuations route back to the originating model.
fn observe_response_owners(
    mut stream: ResponseStream,
    runtime: Arc<FusionRuntime>,
    profile_id: String,
    model: String,
    on_success: impl FnOnce() + Send + 'static,
) -> ResponseStream {
    let observed = async_stream::stream! {
        let mut decoder = SseDecoder::default();
        let mut on_success = Some(on_success);
        while let Some(chunk) = stream.next().await {
            if let Ok(bytes) = &chunk
                && decoder.remaining().len().saturating_add(bytes.len()) <= 1024 * 1024
            {
                for event in decoder.push(bytes) {
                    let event_name = event.event.as_deref().unwrap_or("message");
                    if matches!(
                        event_name,
                        "response.created"
                            | "response.output_item.done"
                            | "response.completed"
                            | "response.incomplete"
                            | "message"
                    ) && let Ok(payload) = serde_json::from_str::<Value>(&event.data)
                    {
                        if matches!(
                            payload.get("type").and_then(Value::as_str).unwrap_or(event_name),
                            "response.completed" | "response.incomplete"
                        ) && let Some(on_success) = on_success.take() {
                            on_success();
                        }
                        record_event_owners(
                            &runtime,
                            &profile_id,
                            &model,
                            event_name,
                            &payload,
                        );
                    }
                }
            }
            yield chunk;
        }
    };
    observed.boxed()
}

fn record_event_owners(
    runtime: &FusionRuntime,
    profile_id: &str,
    model: &str,
    event_name: &str,
    payload: &Value,
) -> Vec<String> {
    let kind = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or(event_name);
    let mut response_id: Option<&str> = None;
    let mut call_ids: Vec<String> = Vec::new();
    match kind {
        "response.created" => {
            response_id = payload.pointer("/response/id").and_then(Value::as_str);
        }
        "response.output_item.done" => {
            if let Some(item) = payload.get("item")
                && matches!(
                    item.get("type").and_then(Value::as_str),
                    Some("function_call" | "custom_tool_call" | "tool_search_call")
                )
                && let Some(call_id) = item.get("call_id").and_then(Value::as_str)
            {
                call_ids.push(call_id.to_owned());
            }
        }
        "response.completed" | "response.incomplete" => {
            response_id = payload.pointer("/response/id").and_then(Value::as_str);
            if let Some(items) = payload
                .pointer("/response/output")
                .and_then(Value::as_array)
            {
                for item in items {
                    if matches!(
                        item.get("type").and_then(Value::as_str),
                        Some("function_call" | "custom_tool_call" | "tool_search_call")
                    ) && let Some(call_id) = item.get("call_id").and_then(Value::as_str)
                    {
                        call_ids.push(call_id.to_owned());
                    }
                }
            }
        }
        _ => return call_ids,
    }
    runtime.record_turn_owners(profile_id, model, response_id, &call_ids);
    call_ids
}

fn single_progress_note(plan: &TurnPlan, show_intermediate: bool) -> Option<String> {
    if let Some(fallback) = &plan.fallback_reason {
        return Some(format!(
            "Fusion [{} \u{00b7} {}]: {fallback}",
            plan.effort.as_str(),
            plan.rule_id
        ));
    }
    if !show_intermediate {
        return None;
    }
    let sticky = if plan.sticky_kept {
        " (sticky cache)"
    } else if let Some(prev) = &plan.switched_from {
        return Some(format!(
            "Fusion [{} \u{00b7} {}]: Single -> {} (switched from {prev})",
            plan.effort.as_str(),
            plan.rule_id,
            plan.root_model
        ));
    } else {
        ""
    };
    Some(format!(
        "Fusion [{} \u{00b7} {}]: Single -> {}{sticky}",
        plan.effort.as_str(),
        plan.rule_id,
        plan.root_model
    ))
}

fn apply_planned_effort(
    executor: &GatewayExecutor,
    model_reference: &str,
    body: &mut Value,
    planned_effort: Option<&str>,
    preserve_client_effort: bool,
) {
    let Some(planned_effort) = planned_effort else {
        return;
    };
    if preserve_client_effort
        && body
            .pointer("/reasoning/effort")
            .and_then(Value::as_str)
            .is_some_and(|effort| !effort.trim().is_empty())
    {
        return;
    }
    if let Ok(crate::gateway::ResolvedModelRoute::Provider {
        provider_id,
        upstream_model_id,
        ..
    }) = executor.resolve_model_reference(model_reference)
        && let Some(provider) = executor.providers.provider(&provider_id)
        && provider.model_supports_thinking(&upstream_model_id) == Some(false)
    {
        return;
    }
    if let Some(reasoning) = body.get_mut("reasoning").and_then(Value::as_object_mut) {
        reasoning.insert(
            "effort".to_owned(),
            Value::String(planned_effort.to_owned()),
        );
    } else if let Some(object) = body.as_object_mut() {
        object.insert("reasoning".to_owned(), json!({"effort": planned_effort}));
    }
}

fn is_transient_gateway_error(error: &GatewayError) -> bool {
    match error {
        GatewayError::UpstreamStatus { status, .. } => {
            status.is_server_error() || matches!(status.as_u16(), 408 | 429)
        }
        GatewayError::Http(err) => err.is_timeout() || err.is_connect() || err.is_body(),
        _ => false,
    }
}

fn is_recoverable_upstream_error(error: &GatewayError) -> bool {
    crate::gateway::upstream_failure_reason(error).is_some()
}

#[allow(clippy::too_many_arguments)]
async fn run_critic_model(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    model: &str,
    task: &str,
    draft_summary: &str,
    critic_tool_executor: Option<&CriticToolExecutor>,
    prefetched_evidence: &[CriticObservation],
    critic_effort: Option<&str>,
    index: usize,
    headers: &HeaderMap,
    routing: Option<&UpstreamRouting>,
) -> Result<CritiqueReview, String> {
    let mut body = critique_review_request(
        model,
        task,
        draft_summary,
        critic_tool_executor.is_some(),
        critic_effort,
        index,
    );
    attach_prefetched_evidence(&mut body, prefetched_evidence);
    let mut rounds = 0usize;
    let mut calls = 0usize;
    // Prefetched observations count as evidence for locating findings, but
    // they never consume the critic's own tool budget.
    let mut tool_evidence = prefetched_evidence.to_vec();
    let mut conclusion_attempted = false;
    loop {
        let (mut collected, returned_body) =
            collect_fusion_response_preserving_body(executor, model, body, headers, routing)
                .await
                .map_err(|error| {
                    if is_transient_gateway_error(&error) {
                        runtime.record_transient_failure(model, error.to_string());
                    }
                    error.to_string()
                })?;
        body = returned_body;
        if is_incomplete_response(&collected) {
            let reason = collected
                .response
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str)
                .unwrap_or("incomplete");
            return Err(format!("critic {model} review truncated ({reason})"));
        }
        let tool_calls = extract_function_calls(&collected);
        if tool_calls.is_empty() {
            let output_text = collected.output_text();
            return parse_critique_review(&output_text, &tool_evidence)
                .map_err(|error| format!("critic {model} {error}"));
        }
        if conclusion_attempted {
            return Err(format!(
                "critic {model} requested tools during its forced conclusion"
            ));
        }
        let Some(critic_tool_executor) = critic_tool_executor else {
            return Err(format!("critic {model} requested unavailable tools"));
        };
        execute_critic_tool_round(
            &mut body,
            &mut collected,
            tool_calls,
            critic_tool_executor,
            profile.critic_tools.max_calls_per_model,
            &mut calls,
            &mut tool_evidence,
        )
        .await?;
        rounds += 1;
        if rounds >= profile.critic_tools.max_rounds
            || calls >= profile.critic_tools.max_calls_per_model
        {
            body = critique_conclusion_request(
                model,
                task,
                draft_summary,
                &tool_evidence,
                critic_effort,
                index,
            );
            conclusion_attempted = true;
        }
    }
}

fn extract_function_calls(
    collected: &crate::protocol::CollectedResponse,
) -> Vec<(String, String, String)> {
    collected
        .output_items()
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        .map(|call| {
            (
                call.get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("missing-call-id")
                    .to_owned(),
                call.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                call.get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}")
                    .to_owned(),
            )
        })
        .collect()
}

/// Upper bound on the prefetched `git diff` handed to every critic. The
/// executor already caps tool output at 32 KiB; a second, tighter cap keeps
/// the shared prefix small enough that it does not crowd out the draft.
const PREFETCHED_DIFF_BYTES: usize = 16 * 1024;

/// Collect the workspace state once, before any critic starts, so no reviewer
/// has to burn a tool round (or its whole budget) just to learn what changed.
/// Failures are silent: a workspace without git, or a diff that cannot be
/// read, must not break the critique.
fn prefetch_workspace_evidence(executor: &CriticToolExecutor) -> Vec<CriticObservation> {
    let mut evidence = Vec::new();
    for (name, arguments) in [
        (
            "git_inspect",
            r#"{"subcommand":"status","args":["--short"]}"#,
        ),
        ("git_inspect", r#"{"subcommand":"diff"}"#),
    ] {
        let Ok(output) = executor.execute(name, arguments) else {
            continue;
        };
        if output.trim().is_empty() {
            continue;
        }
        let output = if output.len() > PREFETCHED_DIFF_BYTES {
            let mut boundary = PREFETCHED_DIFF_BYTES;
            while !output.is_char_boundary(boundary) {
                boundary -= 1;
            }
            format!("{}\n[truncated]", &output[..boundary])
        } else {
            output
        };
        evidence.push(CriticObservation {
            label: format!("Tool: {name}\nArguments: {arguments}\nOutput:\n"),
            origin: ObservationOrigin::Diff,
            output,
        });
    }
    evidence
}

async fn execute_critic_tool_round(
    body: &mut Value,
    collected: &mut crate::protocol::CollectedResponse,
    tool_calls: Vec<(String, String, String)>,
    critic_tool_executor: &CriticToolExecutor,
    max_calls_per_model: usize,
    calls: &mut usize,
    tool_evidence: &mut Vec<CriticObservation>,
) -> Result<(), String> {
    let input = body
        .get_mut("input")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "critic request input is not an array".to_owned())?;
    let output_items = collected
        .response
        .get_mut("output")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    input.extend(output_items);
    let mut tasks = Vec::with_capacity(tool_calls.len());
    for (call_id, name, arguments) in tool_calls {
        let allowed = *calls < max_calls_per_model;
        if allowed {
            *calls += 1;
        }
        let critic_tool_executor = critic_tool_executor.clone();
        tasks.push(async move {
            let label = format!("Tool: {name}\nArguments: {arguments}\nOutput:\n");
            let origin = match name.as_str() {
                "read_file" => {
                    let args = serde_json::from_str::<Value>(&arguments).ok();
                    let path = args
                        .as_ref()
                        .and_then(|args| args["path"].as_str().map(str::to_owned));
                    match path {
                        // A mid-file slice still confirms the quoted line, it
                        // just cannot carry an absolute line number.
                        Some(path)
                            if args
                                .as_ref()
                                .is_none_or(|args| args["offset"].as_u64().unwrap_or(0) == 0) =>
                        {
                            ObservationOrigin::FileFromStart(path)
                        }
                        Some(path) => ObservationOrigin::FileSlice(path),
                        None => ObservationOrigin::Other,
                    }
                }
                "git_inspect"
                    if serde_json::from_str::<Value>(&arguments)
                        .is_ok_and(|args| args["subcommand"] == "diff") =>
                {
                    ObservationOrigin::Diff
                }
                _ => ObservationOrigin::Other,
            };
            let output = if allowed {
                tokio::task::spawn_blocking(move || critic_tool_executor.execute(&name, &arguments))
                    .await
                    .map_err(|error| format!("critic tool task failed: {error}"))?
            } else {
                Err("per-model call limit reached".to_owned())
            };
            let (origin, output) = match output {
                Ok(content) => (origin, content),
                Err(error) => (ObservationOrigin::Other, format!("tool error: {error}")),
            };
            Ok::<_, String>((
                call_id,
                CriticObservation {
                    label,
                    origin,
                    output,
                },
            ))
        });
    }
    for result in join_all(tasks).await {
        let (call_id, observation) = result?;
        input.push(json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": observation.output
        }));
        tool_evidence.push(observation);
    }
    Ok(())
}

pub(super) async fn collect_fusion_response(
    executor: &GatewayExecutor,
    model_reference: &str,
    body: Value,
    headers: &HeaderMap,
    routing: Option<&UpstreamRouting>,
    context: Option<&mut FusionContextTurn>,
) -> Result<crate::protocol::CollectedResponse, GatewayError> {
    let stream = stream_fusion_round(
        executor,
        model_reference,
        body,
        headers,
        routing,
        None,
        context,
    )
    .await?;
    collect_response_stream(stream).await
}

async fn collect_fusion_response_preserving_body(
    executor: &GatewayExecutor,
    model_reference: &str,
    body: Value,
    headers: &HeaderMap,
    routing: Option<&UpstreamRouting>,
) -> Result<(crate::protocol::CollectedResponse, Value), GatewayError> {
    let original_model = body.get("model").cloned();
    let original_max_output_tokens = body.get("max_output_tokens").cloned();
    let mut plan = fusion_request_plan(executor, model_reference, body, routing, None)?;
    // Bypass ContextRun for read-only critic sidecars so they never contend on
    // the session lease, receive context tools, or write into context.db.
    let (stream, mut body) = executor.send_round(&mut plan, headers).await?;
    restore_request_field(&mut body, "model", original_model);
    restore_request_field(&mut body, "max_output_tokens", original_max_output_tokens);
    let collected = collect_response_stream(stream).await?;
    Ok((collected, body))
}

async fn stream_fusion_round(
    executor: &GatewayExecutor,
    model_reference: &str,
    body: Value,
    headers: &HeaderMap,
    routing: Option<&UpstreamRouting>,
    downstream_model: Option<&str>,
    context: Option<&mut FusionContextTurn>,
) -> Result<ResponseStream, GatewayError> {
    let mut plan = fusion_request_plan(
        executor,
        model_reference,
        body,
        routing,
        downstream_model.map(str::to_owned),
    )?;
    if let Some(turn) = context {
        return turn
            .stream(executor.clone(), plan, headers.clone(), true)
            .await;
    }
    executor
        .send_round(&mut plan, headers)
        .await
        .map(|(stream, _)| stream)
}

pub(super) async fn stream_fusion_response(
    executor: &GatewayExecutor,
    model_reference: &str,
    body: Value,
    headers: &HeaderMap,
    routing: Option<&UpstreamRouting>,
    downstream_model: Option<&str>,
    context: Option<FusionContextTurn>,
) -> Result<ResponseStream, GatewayError> {
    let plan = fusion_request_plan(
        executor,
        model_reference,
        body,
        routing,
        downstream_model.map(str::to_owned),
    )?;
    match context {
        Some(mut turn) => {
            turn.stream(executor.clone(), plan, headers.clone(), false)
                .await
        }
        None => executor.stream(plan, headers).await,
    }
}

fn fusion_request_plan(
    executor: &GatewayExecutor,
    model_reference: &str,
    mut body: Value,
    routing: Option<&UpstreamRouting>,
    downstream_model: Option<String>,
) -> Result<RequestPlan, GatewayError> {
    let route = executor.resolve_model_reference(model_reference)?;
    body["model"] = Value::String(model_reference.to_owned());
    if let Some((_, model)) = route.native_responses() {
        body["model"] = Value::String(model.to_owned());
        if let Some(fields) = body.as_object_mut() {
            fields.remove("max_output_tokens");
        }
    }
    RequestPlan::from_route(route, body, routing.cloned(), downstream_model)
}

fn restore_request_field(body: &mut Value, field: &str, original: Option<Value>) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    match original {
        Some(value) => {
            object.insert(field.to_owned(), value);
        }
        None => {
            object.remove(field);
        }
    }
}
