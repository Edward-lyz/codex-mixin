use std::path::Path;
use std::sync::Arc;

use futures_util::future::join_all;
use tokio::sync::Semaphore;

use super::analysis::*;
use super::cli_runner::{
    HeadlessCli, HeadlessCliKind, LoopbackTarget, MAX_CONCURRENT_HEADLESS_PANELS,
    cli_model_for_panel, detect_available_clis, resolve_loopback_target, run_headless_panel,
    should_try_secondary_cli,
};
use super::prompts::*;
use super::render::*;
use super::routing::{FusionModelProvider, resolve_fusion_model};
use super::types::*;
use super::visualization::create_fusion_visualization;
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
}

impl FusionEngine {
    pub(crate) fn new(executor: &GatewayExecutor, profile: &FusionProfile) -> Self {
        Self {
            executor: executor.clone(),
            profile: profile.clone(),
            headers: HeaderMap::new(),
        }
    }

    pub(crate) fn with_headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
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

    pub(crate) async fn stream_final_continuation_and_body(
        &self,
        body: Value,
        routing: Option<&UpstreamRouting>,
    ) -> Result<(ResponseStream, Value), GatewayError> {
        let fusion_model = self.profile.model_slug();
        let active_model = self.profile.active_model_now();
        let plan = fusion_request_plan(
            &self.executor,
            active_model,
            body,
            routing,
            Some(fusion_model),
        )?;
        self.executor
            .stream_and_return_body(plan, &self.headers)
            .await
    }

    pub(crate) fn stream_with_routing(
        self,
        body: Value,
        routing: Option<UpstreamRouting>,
    ) -> ResponseStream {
        let stream = async_stream::stream! {
            let fusion_model = self.profile.model_slug();
            if self.profile.mode == FusionMode::TimeRotation {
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
                return;
            }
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

            let mut pending = FuturesUnordered::new();
            for (index, model) in self.profile.panel_models.iter().enumerate() {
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

            let total = self.profile.panel_models.len();
            let mut finished = 0;
            let mut successful = Vec::new();
            let mut panel_details = Vec::new();
            while let Some((index, model, result)) = pending.next().await {
                finished += 1;
                match result {
                    Ok(outcome) => {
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
                            format!("panel {model} 完成 ({finished}/{total})…")
                        } else {
                            format!("panel {model} ({}) 完成 ({finished}/{total})…", outcome.runner)
                        };
                        yield Ok::<Bytes, Infallible>(progress_event(
                            &fusion_model,
                            &progress_label,
                        ));
                    }
                    Err(error) => {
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
                            &format!("panel {model} 失败 ({finished}/{total})…"),
                        ));
                    }
                }
            }
            successful.sort_by_key(|result| result.index);
            panel_details.sort_by_key(|result| result.index);

            let (judge_detail, judge_analysis) = if successful.len() >= self.profile.min_successful {
                yield Ok(progress_event(&fusion_model, "judge 分析中…"));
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
                        let analysis = normalize_judge_analysis(&collected.output_text());
                        let detail = FusionJudgeDetail {
                            model: self.profile.judge_model.clone(),
                            status: FusionJudgeStatus::Completed,
                            text: analysis.clone(),
                        };
                        (detail, Some(analysis))
                    }
                    Ok(Err(error)) => {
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
                    required = self.profile.min_successful,
                    "fusion panels below minimum; falling back to final model"
                );
                yield Ok(progress_event(
                    &fusion_model,
                    "panel 成功数不足，回退 final 模型…",
                ));
                (
                    FusionJudgeDetail {
                        model: self.profile.judge_model.clone(),
                        status: FusionJudgeStatus::Skipped,
                        text: format!(
                            "Only {} panel(s) succeeded; {} required. The final model ran without judge analysis.",
                            successful.len(),
                            self.profile.min_successful
                        ),
                    },
                    None,
                )
            };

            let mut details = Vec::new();
            if self.profile.show_intermediate_results {
                let visualization = match create_fusion_visualization(
                    &body,
                    &self.headers,
                    &self.executor.config.codex_auth_path,
                    &panel_details,
                    &judge_detail,
                )
                .await
                {
                    Ok(visualization) => visualization,
                    Err(error) => {
                        tracing::warn!(error, "fusion visualization failed; using markdown fallback");
                        None
                    }
                };
                if let Some(visualization) = visualization {
                    details.push(visualization);
                } else {
                    details.push(panel_results_detail(&panel_details));
                    details.push(judge_result_detail(&judge_detail));
                }
            }

            let mut final_body = body;
            final_body["model"] = Value::String(self.profile.final_model.clone());
            final_body["stream"] = Value::Bool(true);
            if let Some(analysis) = judge_analysis {
                inject_fusion_analysis(&mut final_body, &analysis, &successful);
            }

            match stream_fusion_response(
                &self.executor,
                &self.profile.final_model,
                final_body,
                &self.headers,
                routing.as_ref(),
                Some(&fusion_model),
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
                            yield Ok(encode_event(event_name, &payload)
                                .expect("fusion final event is serializable"));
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
                    tracing::warn!(error = %error, "fusion final model request failed");
                    yield Ok(failed_event(&fusion_model, &error.to_string()));
                }
            }
        };
        stream.boxed()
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
        let tool_calls = collected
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
            .collect::<Vec<_>>();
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
            let allowed = calls < profile.panel_tools.max_calls_per_model;
            if allowed {
                calls += 1;
            }
            let panel_tool_executor = panel_tool_executor.clone();
            tasks.push(async move {
                let evidence_prefix = format!("Tool: {name}\nArguments: {arguments}\nOutput:\n");
                let output = if allowed {
                    tokio::task::spawn_blocking(move || {
                        panel_tool_executor.execute(&name, &arguments)
                    })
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
                "type":"function_call_output",
                "call_id":call_id,
                "output":output
            }));
        }
        rounds += 1;
        if rounds >= profile.panel_tools.max_rounds
            || calls >= profile.panel_tools.max_calls_per_model
        {
            body = panel_conclusion_request(profile, model, task, &tool_evidence);
            conclusion_attempted = true;
        }
    }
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
    let (provider, model) = resolve_fusion_model(model_reference);
    body["model"] = Value::String(model.clone());
    match provider {
        FusionModelProvider::Official => {
            body["store"] = Value::Bool(false);
            body.as_object_mut()
                .expect("responses request must be an object")
                .remove("max_output_tokens");
            RequestPlan::official(body, downstream_model)
        }
        FusionModelProvider::Provider => {
            let resolved = executor.resolved_provider_model(&model)?;
            RequestPlan::provider(
                model,
                resolved.provider.id().to_owned(),
                resolved.upstream_model_id.to_owned(),
                body,
                routing.cloned(),
                downstream_model,
            )
        }
    }
}

fn restore_request_field(body: &mut Value, field: &str, original: Option<Value>) {
    let object = body
        .as_object_mut()
        .expect("responses request must be an object");
    match original {
        Some(value) => {
            object.insert(field.to_owned(), value);
        }
        None => {
            object.remove(field);
        }
    }
}
