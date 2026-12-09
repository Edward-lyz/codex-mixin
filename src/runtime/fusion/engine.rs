use std::path::Path;
use std::sync::Arc;

use futures_util::future::join_all;
use tokio::sync::Semaphore;

use crate::config::{FusionEffort, FusionWorkflowPattern};

use super::analysis::*;
use super::cli_runner::{
    HeadlessCli, HeadlessCliKind, LoopbackTarget, MAX_CONCURRENT_HEADLESS_PANELS,
    cli_model_for_panel, detect_available_clis, resolve_loopback_target, run_headless_panel,
    should_try_secondary_cli,
};
use super::health::{rank_healthy_single, resolve_fast_model};
use super::policy::{TurnPlan, plan_turn};
use super::prompts::*;
use super::render::*;
use super::session::FusionRuntime;
use super::types::*;
use super::*;

struct PanelOutcome {
    text: String,
    runner: &'static str,
}

#[derive(Clone)]
pub struct FusionEngine {
    executor: GatewayExecutor,
    profile: FusionProfile,
    headers: HeaderMap,
    runtime: Arc<FusionRuntime>,
}

impl FusionEngine {
    pub(crate) fn new(executor: &GatewayExecutor, profile: &FusionProfile) -> Self {
        Self {
            executor: executor.clone(),
            profile: profile.clone(),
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

    /// Routes tool continuations within an active turn directly to the session's
    /// sticky root model (preserving prompt cache and tool coherence), falling
    /// back to the profile's active model when no session root is recorded.
    pub(crate) async fn stream_final_continuation_and_body(
        &self,
        body: Value,
        routing: Option<&UpstreamRouting>,
    ) -> Result<(ResponseStream, Value), GatewayError> {
        let fusion_model = self.profile.model_slug();
        let active_model = self.continuation_model(routing);
        let plan = fusion_request_plan(
            &self.executor,
            &active_model,
            body,
            routing,
            Some(fusion_model),
        )?;
        self.executor
            .stream_and_return_body(plan, &self.headers)
            .await
    }

    fn continuation_model(&self, routing: Option<&UpstreamRouting>) -> String {
        if self.profile.mode == FusionMode::Orchestration
            && let Some(routing) = routing
            && let Some(sticky_root) = self
                .runtime
                .active_root_model(&self.profile.id, &routing.session_id)
            && self
                .profile
                .referenced_models()
                .iter()
                .any(|model| *model == sticky_root)
        {
            return sticky_root;
        }
        self.profile.active_model_now().to_owned()
    }

    pub(crate) fn stream_with_routing(
        self,
        body: Value,
        routing: Option<UpstreamRouting>,
    ) -> ResponseStream {
        if self.profile.mode == FusionMode::TimeRotation {
            return self.stream_time_rotation(body, routing);
        }
        let plan = plan_turn(
            &self.executor,
            &self.runtime,
            &self.profile,
            &body,
            routing.as_ref(),
        );
        match plan.pattern {
            FusionWorkflowPattern::Single => self.stream_single_workflow(plan, body, routing),
            FusionWorkflowPattern::Cascade => self.stream_cascade_workflow(plan, body, routing),
            FusionWorkflowPattern::Critique => self.stream_critique_workflow(plan, body, routing),
            FusionWorkflowPattern::Panel => self.stream_panel_workflow(plan, body, routing),
        }
    }

    fn record_root_success(
        &self,
        model: &str,
        pattern: FusionWorkflowPattern,
        plan: &TurnPlan,
        routing: Option<&UpstreamRouting>,
    ) {
        self.runtime.record_model_success(model);
        if let Some(routing) = routing {
            self.runtime.record_session_turn(
                &self.profile.id,
                &routing.session_id,
                model,
                pattern,
                plan.signals.complexity,
                plan.signals.context_tokens_est,
            );
        }
    }

    fn stream_time_rotation(self, body: Value, routing: Option<UpstreamRouting>) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.profile.model_slug();
            let active_model = self.profile.active_model_now().to_owned();
            match stream_fusion_response(
                &self.executor,
                &active_model,
                body,
                &self.headers,
                routing.as_ref(),
                Some(&fusion_model),
            )
            .await
            {
                Ok(mut active_stream) => {
                    while let Some(chunk) = active_stream.next().await {
                        yield chunk;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        model = active_model,
                        error = %error,
                        "fusion time route failed"
                    );
                    yield Ok(failed_event(&fusion_model, &error.to_string()));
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
    ) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.profile.model_slug();
            if let Some(note) = single_progress_note(&plan, self.profile.show_intermediate_results) {
                yield Ok::<Bytes, Infallible>(progress_event(&fusion_model, &note));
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
            )
            .await
            {
                Ok(mut active_stream) => {
                    self.record_root_success(
                        &plan.root_model,
                        FusionWorkflowPattern::Single,
                        &plan,
                        routing.as_ref(),
                    );
                    while let Some(chunk) = active_stream.next().await {
                        yield chunk;
                    }
                }
                Err(primary_error) => {
                    if is_transient_gateway_error(&primary_error) {
                        self.runtime
                            .record_transient_failure(&plan.root_model, primary_error.to_string());
                    }
                    let fallback = if is_recoverable_upstream_error(&primary_error) {
                        let fast_model =
                            resolve_fast_model(&self.executor, &self.runtime, &self.profile);
                        let mut skipped = plan.skipped_models.clone();
                        rank_healthy_single(
                            &self.executor,
                            &self.runtime,
                            &self.profile,
                            &fast_model,
                            None,
                            Some(&plan.root_model),
                            plan.signals,
                            &mut skipped,
                        )
                    } else {
                        None
                    };
                    if let Some(fallback) = fallback {
                        self.runtime.metrics().record_runtime_fallback();
                        tracing::warn!(
                            profile_id = %self.profile.id,
                            failed_model = %plan.root_model,
                            fallback_model = %fallback,
                            error = %primary_error,
                            "fusion single model failed; falling back to healthy single"
                        );
                        yield Ok(progress_event(
                            &fusion_model,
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
                        )
                        .await
                        {
                            Ok(mut fallback_stream) => {
                                self.record_root_success(
                                    &fallback,
                                    FusionWorkflowPattern::Single,
                                    &plan,
                                    routing.as_ref(),
                                );
                                while let Some(chunk) = fallback_stream.next().await {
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
                                yield Ok(failed_event(&fusion_model, &fallback_error.to_string()));
                                return;
                            }
                        }
                    }
                    tracing::warn!(
                        model = %plan.root_model,
                        error = %primary_error,
                        "fusion single model request failed"
                    );
                    yield Ok(failed_event(&fusion_model, &primary_error.to_string()));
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
    ) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.profile.model_slug();
            let draft_model = plan
                .draft_model
                .clone()
                .unwrap_or_else(|| resolve_fast_model(&self.executor, &self.runtime, &self.profile));
            let judge_model = plan
                .judge_model
                .clone()
                .unwrap_or_else(|| self.profile.judge_model.clone());
            let task = extract_user_task(&body);

            yield Ok::<Bytes, Infallible>(progress_event(
                &fusion_model,
                &format!(
                    "Fusion [{} \u{00b7} {}]: Cascade drafting with {}...",
                    plan.effort.as_str(),
                    plan.rule_id,
                    draft_model
                ),
            ));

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

            let draft_result = tokio::time::timeout(
                Duration::from_millis(self.profile.timeout_ms),
                collect_fusion_response(
                    &self.executor,
                    &draft_model,
                    draft_body,
                    &self.headers,
                    routing.as_ref(),
                ),
            )
            .await;

            let collected_draft = match draft_result {
                Ok(Ok(collected)) if !summarize_collected_response(&collected).trim().is_empty() => {
                    self.runtime.record_model_success(&draft_model);
                    collected
                }
                Ok(Ok(_)) => {
                    self.runtime.metrics().record_runtime_fallback();
                    tracing::warn!(
                        profile_id = %self.profile.id,
                        draft_model = %draft_model,
                        "fusion cascade draft was empty; escalating to strong model"
                    );
                    yield Ok(progress_event(
                        &fusion_model,
                        &format!(
                            "Cascade draft from {} was empty; escalating to {}...",
                            draft_model, plan.root_model
                        ),
                    ));
                    let mut repair_stream = self.stream_repaired_final(
                        plan,
                        body,
                        routing,
                        Vec::new(),
                    );
                    while let Some(chunk) = repair_stream.next().await {
                        yield chunk;
                    }
                    return;
                }
                Ok(Err(error)) => {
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
                    yield Ok(progress_event(
                        &fusion_model,
                        &format!(
                            "Cascade draft {} failed; escalating to {}...",
                            draft_model, plan.root_model
                        ),
                    ));
                    let mut repair_stream = self.stream_repaired_final(
                        plan,
                        body,
                        routing,
                        Vec::new(),
                    );
                    while let Some(chunk) = repair_stream.next().await {
                        yield chunk;
                    }
                    return;
                }
                Err(_) => {
                    self.runtime
                        .record_transient_failure(&draft_model, "cascade draft timeout".to_owned());
                    self.runtime.metrics().record_runtime_fallback();
                    tracing::warn!(
                        profile_id = %self.profile.id,
                        draft_model = %draft_model,
                        "fusion cascade draft timed out; escalating to strong model"
                    );
                    yield Ok(progress_event(
                        &fusion_model,
                        &format!(
                            "Cascade draft {} timed out; escalating to {}...",
                            draft_model, plan.root_model
                        ),
                    ));
                    let mut repair_stream = self.stream_repaired_final(
                        plan,
                        body,
                        routing,
                        Vec::new(),
                    );
                    while let Some(chunk) = repair_stream.next().await {
                        yield chunk;
                    }
                    return;
                }
            };

            let draft_summary = summarize_collected_response(&collected_draft);
            yield Ok(progress_event(
                &fusion_model,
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
                ),
            )
            .await;

            let (accepted, score, issues, guidance, summary) = match judge_result {
                Ok(Ok(judge_collected)) => {
                    self.runtime.record_model_success(&judge_model);
                    let raw = judge_collected.output_text();
                    if let Some(parsed) = parse_cascade_judge(&raw) {
                        let accepted = parsed.should_accept(plan.cascade_accept_score);
                        let summary = if parsed.issues.is_empty() {
                            if parsed.repair_guidance.is_empty() {
                                "Draft met quality threshold.".to_owned()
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
                self.runtime.metrics().record_cascade_accepted();
                self.record_root_success(
                    &draft_model,
                    FusionWorkflowPattern::Cascade,
                    &plan,
                    routing.as_ref(),
                );
                let score_note = score
                    .map(|s| format!("{s}/5"))
                    .unwrap_or_else(|| "fallback".to_owned());
                yield Ok(progress_event(
                    &fusion_model,
                    &format!("Cascade accepted {draft_model} draft (score {score_note})."),
                ));
                for event in replay_collected_response(&collected_draft, &fusion_model, &details) {
                    yield Ok(event);
                }
                return;
            }

            self.runtime.metrics().record_cascade_repaired();
            let score_note = score
                .map(|s| format!("{s}/5"))
                .unwrap_or_else(|| "unavailable".to_owned());
            yield Ok(progress_event(
                &fusion_model,
                &format!(
                    "Cascade score {score_note} < {}; repairing with {}...",
                    plan.cascade_accept_score, plan.root_model
                ),
            ));
            let mut repair_body = body;
            inject_cascade_repair_context(
                &mut repair_body,
                &draft_model,
                &draft_summary,
                score,
                &issues,
                &guidance,
            );
            let mut repair_stream =
                self.stream_repaired_final(plan, repair_body, routing, details);
            while let Some(chunk) = repair_stream.next().await {
                yield chunk;
            }
        };
        stream.boxed()
    }

    fn stream_critique_workflow(
        self,
        plan: TurnPlan,
        body: Value,
        routing: Option<UpstreamRouting>,
    ) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.profile.model_slug();
            let task = extract_user_task(&body);
            let cwd = extract_environment_cwd(&body, &task);
            let tool_executor = if self.profile.panel_tools.enabled {
                cwd.as_deref()
                    .and_then(|dir| PanelToolExecutor::new(dir).ok())
            } else {
                None
            };

            yield Ok::<Bytes, Infallible>(progress_event(
                &fusion_model,
                &format!(
                    "Fusion [{} \u{00b7} {}]: Critique drafting with root {}...",
                    plan.effort.as_str(),
                    plan.rule_id,
                    plan.root_model
                ),
            ));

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
                ),
            )
            .await;

            let collected_draft = match draft_result {
                Ok(Ok(collected)) if !summarize_collected_response(&collected).trim().is_empty() => {
                    self.runtime.record_model_success(&plan.root_model);
                    collected
                }
                other => {
                    let (recoverable, err_msg) = match other {
                        Ok(Ok(_)) => (true, "root draft returned empty output".to_owned()),
                        Ok(Err(err)) => {
                            if is_transient_gateway_error(&err) {
                                self.runtime
                                    .record_transient_failure(&plan.root_model, err.to_string());
                            }
                            (is_recoverable_upstream_error(&err), err.to_string())
                        }
                        Err(_) => {
                            self.runtime.record_transient_failure(
                                &plan.root_model,
                                "critique root draft timeout".to_owned(),
                            );
                            (true, format!("root {} timed out", plan.root_model))
                        }
                    };
                    let fallback_model = if recoverable {
                        let fast_model =
                            resolve_fast_model(&self.executor, &self.runtime, &self.profile);
                        let mut skipped = plan.skipped_models.clone();
                        rank_healthy_single(
                            &self.executor,
                            &self.runtime,
                            &self.profile,
                            &fast_model,
                            None,
                            Some(&plan.root_model),
                            plan.signals,
                            &mut skipped,
                        )
                    } else {
                        None
                    };
                    let Some(fallback_model) = fallback_model else {
                        tracing::warn!(
                            profile_id = %self.profile.id,
                            root_model = %plan.root_model,
                            error = %err_msg,
                            "fusion critique root draft failed with no healthy fallback"
                        );
                        yield Ok(failed_event(&fusion_model, &err_msg));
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
                    fallback_plan.pattern = FusionWorkflowPattern::Single;
                    fallback_plan.root_model = fallback_model;
                    fallback_plan.fallback_reason = Some(format!(
                        "critique root failed ({err_msg}); fell back to single"
                    ));
                    let mut single_stream =
                        self.stream_single_workflow(fallback_plan, body, routing);
                    while let Some(chunk) = single_stream.next().await {
                        yield chunk;
                    }
                    return;
                }
            };

            let draft_summary = summarize_collected_response(&collected_draft);
            let total_critics = plan.critic_models.len();
            yield Ok(progress_event(
                &fusion_model,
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
                let tool_exec = tool_executor.as_ref();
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
                            critic_effort,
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
                            status: FusionPanelStatus::Completed,
                            verdict: Some(verdict),
                            text: format_critique_review(&review),
                        });
                        reviews.push((index, model.to_owned(), review));
                        yield Ok(progress_event(
                            &fusion_model,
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
                            status: FusionPanelStatus::Failed,
                            verdict: None,
                            text: error,
                        });
                        yield Ok(progress_event(
                            &fusion_model,
                            &format!("Critic {model} failed ({finished}/{total_critics})..."),
                        ));
                    }
                }
            }
            drop(pending);
            reviews.sort_by_key(|(index, _, _)| *index);
            critic_details.sort_by_key(|member| member.index);

            let required_critics = self.profile.min_successful.min(total_critics).max(1);
            let any_revise = reviews
                .iter()
                .any(|(_, _, review)| !review.is_clean_approval());
            let met_approval_quorum = reviews.len() >= required_critics && !any_revise;
            // Always honor actionable revision feedback from any completed critic
            // even when another critic failed; only claim approval short-circuit
            // when the minimum quorum of critics cleanly approved.
            let should_revise = any_revise;

            let mut details = Vec::new();
            if self.profile.show_intermediate_results {
                details.push(critique_results_detail(
                    &plan.rule_id,
                    &plan.root_model,
                    should_revise,
                    &critic_details,
                ));
            }

            if !should_revise {
                self.runtime.metrics().record_critique_short_circuited();
                self.record_root_success(
                    &plan.root_model,
                    FusionWorkflowPattern::Critique,
                    &plan,
                    routing.as_ref(),
                );
                let note = if met_approval_quorum {
                    format!(
                        "Critique approved by {}/{} critic(s); returning root draft directly.",
                        reviews.len(),
                        total_critics
                    )
                } else {
                    format!(
                        "Critique below minimum ({}/{required_critics}); returning root draft directly.",
                        reviews.len()
                    )
                };
                yield Ok(progress_event(&fusion_model, &note));
                for event in replay_collected_response(&collected_draft, &fusion_model, &details) {
                    yield Ok(event);
                }
                return;
            }

            self.runtime.metrics().record_critique_revised();
            yield Ok(progress_event(
                &fusion_model,
                &format!(
                    "Revising with root {} using {} critic review(s)...",
                    plan.root_model,
                    reviews.len()
                ),
            ));
            let review_pairs = reviews
                .into_iter()
                .map(|(_, model, review)| (model, review))
                .collect::<Vec<_>>();
            let mut revised_body = body;
            inject_critique_feedback(&mut revised_body, &draft_summary, &review_pairs);
            let mut revised_stream =
                self.stream_repaired_final(plan, revised_body, routing, details);
            while let Some(chunk) = revised_stream.next().await {
                yield chunk;
            }
        };
        stream.boxed()
    }

    fn stream_panel_workflow(
        self,
        plan: TurnPlan,
        body: Value,
        routing: Option<UpstreamRouting>,
    ) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.profile.model_slug();
            let task = extract_user_task(&body);
            let cwd = extract_environment_cwd(&body, &task);
            let panel_cwd = cwd.as_deref().filter(|dir| dir.is_dir()).map(Path::to_path_buf);
            let executor = if self.profile.panel_tools.enabled {
                cwd.as_deref()
                    .and_then(|cwd| match PanelToolExecutor::new(cwd) {
                        Ok(executor) => Some(executor),
                        Err(error) => {
                            tracing::warn!(error = %error, "fusion panel tools disabled: invalid cwd");
                            None
                        }
                    })
            } else {
                None
            };
            let loopback_target = if self.profile.panel_tools.enabled && panel_cwd.is_some() {
                resolve_loopback_target(&self.executor.config)
            } else {
                None
            };
            let available_clis = if loopback_target.is_some() {
                let headers = self.headers.clone();
                tokio::task::spawn_blocking(move || detect_available_clis(&headers))
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let headless_prompt = (!available_clis.is_empty()).then(|| headless_panel_prompt(&task));
            let headless_semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_HEADLESS_PANELS));

            let panel_models = if plan.critic_models.is_empty() {
                &self.profile.panel_models
            } else {
                &plan.critic_models
            };

            let mut pending = FuturesUnordered::new();
            for (index, model) in panel_models.iter().enumerate() {
                let model = model.as_str();
                let executor = executor.as_ref();
                let routing = routing.as_ref();
                let gateway = &self.executor;
                let profile = &self.profile;
                let headers = &self.headers;
                let task = &task;
                let available_clis = available_clis.as_slice();
                let loopback_target = loopback_target.as_ref();
                let panel_cwd = panel_cwd.as_deref();
                let headless_prompt = headless_prompt.as_deref();
                let headless_semaphore = Arc::clone(&headless_semaphore);
                pending.push(async move {
                    let timeout = Duration::from_millis(profile.timeout_ms);
                    let result = tokio::time::timeout(
                        timeout,
                        run_panel_with_fallback(
                            gateway,
                            profile,
                            model,
                            task,
                            executor,
                            headers,
                            routing,
                            available_clis,
                            loopback_target,
                            panel_cwd,
                            headless_prompt,
                            headless_semaphore,
                        ),
                    )
                    .map_err(|_| {
                        format!("panel {model} timed out after {} ms", profile.timeout_ms)
                    })
                    .and_then(|result| async move { result })
                    .await;
                    (index, model, result)
                });
            }

            let total = panel_models.len();
            let mut finished = 0;
            let mut successful = Vec::new();
            let mut panel_details = Vec::new();
            while let Some((index, model, result)) = pending.next().await {
                finished += 1;
                match result {
                    Ok(outcome) => {
                        self.runtime.record_model_success(model);
                        panel_details.push(FusionPanelDetail {
                            index,
                            model: model.to_owned(),
                            runner: Some(outcome.runner),
                            status: FusionPanelStatus::Completed,
                            text: outcome.text.clone(),
                        });
                        successful.push(PanelResult {
                            index,
                            model: model.to_owned(),
                            text: outcome.text,
                        });
                        let progress_label = if outcome.runner == "builtin" {
                            format!("panel {model} completed ({finished}/{total})...")
                        } else {
                            format!(
                                "panel {model} ({}) completed ({finished}/{total})...",
                                outcome.runner
                            )
                        };
                        yield Ok::<Bytes, Infallible>(progress_event(
                            &fusion_model,
                            &progress_label,
                        ));
                    }
                    Err(error) => {
                        if error.contains("timed out") {
                            self.runtime
                                .record_transient_failure(model, "panel timeout".to_owned());
                        }
                        tracing::warn!(model, error = %error, "fusion panel failed");
                        panel_details.push(FusionPanelDetail {
                            index,
                            model: model.to_owned(),
                            runner: None,
                            status: FusionPanelStatus::Failed,
                            text: error,
                        });
                        yield Ok(progress_event(
                            &fusion_model,
                            &format!("panel {model} failed ({finished}/{total})..."),
                        ));
                    }
                }
            }
            drop(pending);
            successful.sort_by_key(|result| result.index);
            panel_details.sort_by_key(|result| result.index);

            let required = self.profile.min_successful.min(total).max(1);
            let (judge_detail, judge_analysis) = if successful.len() >= required {
                yield Ok(progress_event(&fusion_model, "judge synthesizing..."));
                let panel_bundle = format_panel_bundle(&successful);
                let judge_body = judge_request(&self.profile, &panel_bundle, &task);
                let judge_result = tokio::time::timeout(
                    Duration::from_millis(self.profile.timeout_ms),
                    collect_fusion_response(
                        &self.executor,
                        &self.profile.judge_model,
                        judge_body,
                        &self.headers,
                        routing.as_ref(),
                    ),
                )
                .await;
                match judge_result {
                    Ok(Ok(collected)) => {
                        self.runtime.record_model_success(&self.profile.judge_model);
                        let analysis = normalize_judge_analysis(&collected.output_text());
                        let detail = FusionJudgeDetail {
                            model: self.profile.judge_model.clone(),
                            status: FusionJudgeStatus::Completed,
                            text: analysis.clone(),
                        };
                        (detail, Some(analysis))
                    }
                    Ok(Err(error)) => {
                        if is_transient_gateway_error(&error) {
                            self.runtime.record_transient_failure(
                                &self.profile.judge_model,
                                error.to_string(),
                            );
                        }
                        tracing::warn!(error = %error, "fusion judge failed; using panel outputs");
                        (
                            FusionJudgeDetail {
                                model: self.profile.judge_model.clone(),
                                status: FusionJudgeStatus::Failed,
                                text: format!(
                                    "{error}\n\nFalling back to the successful panel outputs."
                                ),
                            },
                            Some(panel_bundle),
                        )
                    }
                    Err(_) => {
                        self.runtime.record_transient_failure(
                            &self.profile.judge_model,
                            "judge timeout".to_owned(),
                        );
                        tracing::warn!("fusion judge timed out; using panel outputs");
                        (
                            FusionJudgeDetail {
                                model: self.profile.judge_model.clone(),
                                status: FusionJudgeStatus::TimedOut,
                                text: format!(
                                    "Timed out after {} ms. Falling back to the successful panel outputs.",
                                    self.profile.timeout_ms
                                ),
                            },
                            Some(panel_bundle),
                        )
                    }
                }
            } else {
                tracing::warn!(
                    successful = successful.len(),
                    required,
                    "fusion panels below minimum; falling back to final model"
                );
                yield Ok(progress_event(
                    &fusion_model,
                    "panel results below minimum; falling back to final model...",
                ));
                (
                    FusionJudgeDetail {
                        model: self.profile.judge_model.clone(),
                        status: FusionJudgeStatus::Skipped,
                        text: format!(
                            "Only {} panel(s) succeeded; {} required. The final model ran without judge analysis.",
                            successful.len(),
                            required
                        ),
                    },
                    None,
                )
            };

            let mut details = Vec::new();
            if self.profile.show_intermediate_results {
                details.push(panel_results_detail(&panel_details));
                details.push(judge_result_detail(&judge_detail));
            }

            let mut final_body = body;
            if let Some(analysis) = judge_analysis {
                inject_fusion_analysis(&mut final_body, &analysis, &successful);
            }

            let mut final_stream =
                self.stream_repaired_final(plan, final_body, routing, details);
            while let Some(chunk) = final_stream.next().await {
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
    ) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.profile.model_slug();
            final_body["model"] = Value::String(plan.root_model.clone());
            final_body["stream"] = Value::Bool(true);
            apply_planned_effort(
                &self.executor,
                &plan.root_model,
                &mut final_body,
                plan.root_effort.as_deref(),
                true,
            );

            match stream_fusion_response(
                &self.executor,
                &plan.root_model,
                final_body,
                &self.headers,
                routing.as_ref(),
                Some(&fusion_model),
            )
            .await
            {
                Ok(mut final_stream) => {
                    self.record_root_success(
                        &plan.root_model,
                        plan.pattern,
                        &plan,
                        routing.as_ref(),
                    );
                    let rendered_details = render_fusion_details(&details);
                    let detail_count = rendered_details.len() as u64;
                    let detail_items = rendered_details
                        .iter()
                        .map(|detail| detail.item.clone())
                        .collect::<Vec<_>>();
                    let mut decoder = SseDecoder::default();
                    let mut details_emitted = false;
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
                            let is_created = event_name == "response.created";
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
                    yield Ok(failed_event(&fusion_model, &error.to_string()));
                }
            }
        };
        stream.boxed()
    }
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
    matches!(
        error,
        GatewayError::UpstreamStatus { .. } | GatewayError::Upstream(_) | GatewayError::Http(_)
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_critic_model(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    model: &str,
    task: &str,
    draft_summary: &str,
    panel_tool_executor: Option<&PanelToolExecutor>,
    critic_effort: Option<&str>,
    headers: &HeaderMap,
    routing: Option<&UpstreamRouting>,
) -> Result<CritiqueReview, String> {
    let mut body = critique_review_request(
        profile,
        model,
        task,
        draft_summary,
        panel_tool_executor.is_some(),
        critic_effort,
    );
    let mut rounds = 0usize;
    let mut calls = 0usize;
    let mut tool_evidence = Vec::new();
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
        let tool_calls = extract_function_calls(&collected);
        if tool_calls.is_empty() {
            let output_text = collected.output_text();
            return parse_critique_review(&output_text)
                .map_err(|error| format!("critic {model} {error}"));
        }
        if conclusion_attempted {
            return Err(format!(
                "critic {model} requested tools during its forced conclusion"
            ));
        }
        let Some(panel_tool_executor) = panel_tool_executor else {
            return Err(format!("critic {model} requested unavailable tools"));
        };
        execute_panel_tool_round(
            &mut body,
            &mut collected,
            tool_calls,
            panel_tool_executor,
            profile.panel_tools.max_calls_per_model,
            &mut calls,
            &mut tool_evidence,
        )
        .await?;
        rounds += 1;
        if rounds >= profile.panel_tools.max_rounds
            || calls >= profile.panel_tools.max_calls_per_model
        {
            body = critique_conclusion_request(
                profile,
                model,
                task,
                draft_summary,
                &tool_evidence,
                critic_effort,
            );
            conclusion_attempted = true;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_panel_with_fallback(
    executor: &GatewayExecutor,
    profile: &FusionProfile,
    model: &str,
    task: &str,
    panel_tool_executor: Option<&PanelToolExecutor>,
    headers: &HeaderMap,
    routing: Option<&UpstreamRouting>,
    available_clis: &[HeadlessCli],
    loopback_target: Option<&LoopbackTarget>,
    panel_cwd: Option<&Path>,
    headless_prompt: Option<&str>,
    headless_semaphore: Arc<Semaphore>,
) -> Result<PanelOutcome, String> {
    if let (Some(primary), Some(target), Some(cwd), Some(prompt), Some(cli_model)) = (
        available_clis.first(),
        loopback_target,
        panel_cwd,
        headless_prompt,
        cli_model_for_panel(executor, model),
    ) {
        let permit = headless_semaphore
            .acquire_owned()
            .await
            .map_err(|_| "headless panel semaphore closed".to_owned())?;
        match run_headless_panel(primary, target, cwd, &cli_model, prompt).await {
            Ok(text) => {
                return Ok(PanelOutcome {
                    text,
                    runner: primary.kind.label(),
                });
            }
            Err(primary_error) => {
                tracing::warn!(
                    model,
                    cli = primary.kind.label(),
                    error = %primary_error,
                    "headless fusion panel failed; checking fallback"
                );
                if should_try_secondary_cli(&primary_error)
                    && let Some(secondary) = select_secondary_cli(&available_clis[1..])
                {
                    match run_headless_panel(secondary, target, cwd, &cli_model, prompt).await {
                        Ok(text) => {
                            return Ok(PanelOutcome {
                                text,
                                runner: secondary.kind.label(),
                            });
                        }
                        Err(secondary_error) => {
                            tracing::warn!(
                                model,
                                cli = secondary.kind.label(),
                                error = %secondary_error,
                                "secondary headless fusion panel failed; falling back to builtin tools"
                            );
                        }
                    }
                }
            }
        }
        drop(permit);
    }

    let text = run_panel_model(
        executor,
        profile,
        model,
        task,
        panel_tool_executor,
        headers,
        routing,
    )
    .await?;
    Ok(PanelOutcome {
        text,
        runner: "builtin",
    })
}

fn select_secondary_cli(candidates: &[HeadlessCli]) -> Option<&HeadlessCli> {
    candidates
        .iter()
        .find(|cli| cli.kind == HeadlessCliKind::Pi)
        .or_else(|| candidates.first())
}

pub(super) async fn run_panel_model(
    executor: &GatewayExecutor,
    profile: &FusionProfile,
    model: &str,
    task: &str,
    panel_tool_executor: Option<&PanelToolExecutor>,
    headers: &HeaderMap,
    routing: Option<&UpstreamRouting>,
) -> Result<String, String> {
    let mut body = panel_request(profile, model, task, panel_tool_executor.is_some());
    let mut rounds = 0;
    let mut calls = 0;
    let mut tool_evidence = Vec::new();
    let mut conclusion_attempted = false;
    loop {
        let (mut collected, returned_body) =
            collect_fusion_response_preserving_body(executor, model, body, headers, routing)
                .await
                .map_err(|error| error.to_string())?;
        body = returned_body;
        let tool_calls = extract_function_calls(&collected);
        if tool_calls.is_empty() {
            let output_text = collected.output_text();
            if output_text.trim().is_empty() {
                return Err(format!("panel {model} returned no text"));
            }
            return normalize_panel_analysis(&output_text)
                .map_err(|error| format!("panel {model} {error}"));
        }
        if conclusion_attempted {
            return Err(format!(
                "panel {model} requested tools during its forced conclusion"
            ));
        }

        let Some(panel_tool_executor) = panel_tool_executor else {
            return Err(format!("panel {model} requested unavailable tools"));
        };
        execute_panel_tool_round(
            &mut body,
            &mut collected,
            tool_calls,
            panel_tool_executor,
            profile.panel_tools.max_calls_per_model,
            &mut calls,
            &mut tool_evidence,
        )
        .await?;
        rounds += 1;
        if rounds >= profile.panel_tools.max_rounds
            || calls >= profile.panel_tools.max_calls_per_model
        {
            body = panel_conclusion_request(profile, model, task, &tool_evidence);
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

async fn execute_panel_tool_round(
    body: &mut Value,
    collected: &mut crate::protocol::CollectedResponse,
    tool_calls: Vec<(String, String, String)>,
    panel_tool_executor: &PanelToolExecutor,
    max_calls_per_model: usize,
    calls: &mut usize,
    tool_evidence: &mut Vec<String>,
) -> Result<(), String> {
    let input = body
        .get_mut("input")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "panel request input is not an array".to_owned())?;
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
        let panel_tool_executor = panel_tool_executor.clone();
        tasks.push(async move {
            let evidence_prefix = format!("Tool: {name}\nArguments: {arguments}\nOutput:\n");
            let output = if allowed {
                tokio::task::spawn_blocking(move || panel_tool_executor.execute(&name, &arguments))
                    .await
                    .map_err(|error| format!("panel tool task failed: {error}"))?
                    .unwrap_or_else(|error| format!("tool error: {error}"))
            } else {
                "tool error: per-model call limit reached".to_owned()
            };
            Ok::<_, String>((call_id, evidence_prefix, output))
        });
    }
    for result in join_all(tasks).await {
        let (call_id, evidence_prefix, output) = result?;
        tool_evidence.push(format!("{evidence_prefix}{output}"));
        input.push(json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": output
        }));
    }
    Ok(())
}

pub(super) async fn collect_fusion_response(
    executor: &GatewayExecutor,
    model_reference: &str,
    body: Value,
    headers: &HeaderMap,
    routing: Option<&UpstreamRouting>,
) -> Result<crate::protocol::CollectedResponse, GatewayError> {
    let stream =
        stream_fusion_response(executor, model_reference, body, headers, routing, None).await?;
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
    let original_store = body.get("store").cloned();
    let original_max_output_tokens = body.get("max_output_tokens").cloned();
    let plan = fusion_request_plan(executor, model_reference, body, routing, None)?;
    let (stream, mut body) = executor.stream_and_return_body(plan, headers).await?;
    restore_request_field(&mut body, "model", original_model);
    restore_request_field(&mut body, "store", original_store);
    restore_request_field(&mut body, "max_output_tokens", original_max_output_tokens);
    let collected = collect_response_stream(stream).await?;
    Ok((collected, body))
}

pub(super) async fn stream_fusion_response(
    executor: &GatewayExecutor,
    model_reference: &str,
    body: Value,
    headers: &HeaderMap,
    routing: Option<&UpstreamRouting>,
    downstream_model: Option<&str>,
) -> Result<ResponseStream, GatewayError> {
    let plan = fusion_request_plan(
        executor,
        model_reference,
        body,
        routing,
        downstream_model.map(str::to_owned),
    )?;
    executor.stream(plan, headers).await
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
        body["store"] = Value::Bool(false);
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
