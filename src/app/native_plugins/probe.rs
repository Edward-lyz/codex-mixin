use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::load_stored_config;
use crate::plugin::{ActionExecutionResult, HealthRecord};
use crate::plugin_host::{
    LoadedPlugin, SHARED_SIDECAR_POOL, consume_probe_budget, load_health_records, now_ms, root,
    upsert_health_records,
};
use crate::provider::{
    ProviderProtocol, ProviderRegistry, ProviderRuntime, is_native_plugin_provider,
};

const MAX_CHALLENGES_PER_PROBE: usize = 5;
const MAX_CHALLENGE_TOKENS: u64 = 4096;
const PROBE_HTTP_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Deserialize)]
struct ProbePlanResponse {
    challenges: Vec<ProbeChallenge>,
}

#[derive(Clone, Deserialize, Serialize)]
struct ProbeChallenge {
    id: String,
    #[serde(default)]
    system: Option<String>,
    prompt: String,
    #[serde(default = "default_challenge_tokens")]
    max_tokens: u64,
    #[serde(default)]
    temperature: Option<f64>,
}

#[derive(Serialize)]
struct ProbeObservation {
    challenge_id: String,
    ok: bool,
    http_status: Option<u16>,
    ttft_ms: u64,
    total_ms: u64,
    reported_model: Option<String>,
    output_text: String,
    reasoning_text: String,
    input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    finish_reason: Option<String>,
    error: Option<String>,
}

pub async fn run_probe(
    plugin: &LoadedPlugin,
    provider_id: &str,
    model_id: &str,
) -> anyhow::Result<ActionExecutionResult> {
    ensure!(
        plugin.record.enabled,
        "native plugin `{}` is disabled",
        plugin.manifest.id
    );
    let probe_cap = plugin
        .manifest
        .capabilities
        .probe
        .as_ref()
        .filter(|cap| cap.enabled)
        .with_context(|| {
            format!(
                "plugin `{}` does not support active probes",
                plugin.manifest.id
            )
        })?;
    let plugin_root = root()?;
    let v2 = plugin.manifest.schema_version == 2;
    if v2 {
        super::check_target(provider_id, Some(model_id))?;
    }
    let (used_today, max_daily) = {
        let _active = plugin.effect_guard(&plugin_root)?;
        if v2 {
            plugin.activation()?.permits("probe.active@1")?;
        }
        consume_probe_budget(
            &plugin_root,
            &plugin.manifest.id,
            probe_cap.max_daily_probes,
        )?
    };

    let stored = load_stored_config()?.unwrap_or_default();
    let registry = ProviderRegistry::new(crate::application::provider::runtime_providers(
        stored.providers,
    )?)?;
    let provider = registry
        .provider(provider_id)
        .with_context(|| format!("unknown provider `{provider_id}`"))?;

    let plan_raw = SHARED_SIDECAR_POOL
        .call_plugin(
            &plugin_root,
            plugin,
            "probe.plan",
            if v2{json!({"target":{"provider_id":provider_id,"model_id":model_id},"budget":{"used":used_today,"limit":max_daily}})}else{json!({
                "provider_id": provider_id,
                "model_id": model_id,
                "budget_used": used_today,
                "budget_limit": max_daily,
            })},
        )
        .await?;
    let plan: ProbePlanResponse =
        serde_json::from_value(plan_raw).context("parse probe.plan response")?;
    ensure!(
        !plan.challenges.is_empty() && plan.challenges.len() <= MAX_CHALLENGES_PER_PROBE,
        "probe.plan must return 1..={MAX_CHALLENGES_PER_PROBE} challenges"
    );

    let client = crate::platform::proxy::auto_proxy(reqwest::Client::builder())
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PROBE_HTTP_TIMEOUT)
        .build()?;
    let mut observations = Vec::with_capacity(plan.challenges.len());
    for challenge in plan.challenges {
        plugin.check_current(&plugin_root)?;
        let obs = execute_challenge(&plugin_root, &client, provider, model_id, &challenge).await;
        observations.push(obs);
    }

    let existing_health = load_health_records(&plugin_root).unwrap_or_default();
    let analyze_raw = SHARED_SIDECAR_POOL
        .call_plugin(
            &plugin_root,
            plugin,
            "probe.analyze",
            if v2{let scoped=existing_health.iter().filter(|h|h.plugin_id==plugin.manifest.id && h.provider_id==provider_id && h.model_id==model_id).collect::<Vec<_>>();
                json!({"target":{"provider_id":provider_id,"model_id":model_id},"observations":observations,"scoped_health":scoped,"budget":{"used":used_today,"limit":max_daily}})}
            else{json!({
                "provider_id": provider_id,
                "model_id": model_id,
                "timestamp_ms": now_ms(),
                "budget_used": used_today,
                "budget_limit": max_daily,
                "observations": observations,
                "existing_health": existing_health,
            })},
        )
        .await?;
    if v2 {
        let summary = analyze_raw["summary"]
            .as_str()
            .filter(|s| s.len() <= 4096)
            .context("invalid probe summary")?
            .to_owned();
        let mut view = analyze_raw
            .get("view")
            .filter(|v| !v.is_null())
            .cloned()
            .map(serde_json::from_value::<crate::plugin::UiView>)
            .transpose()?;
        if let Some(view) = view.as_mut() {
            plugin.activation()?.permits("ui.view@1")?;
            view.plugin_id.clone_from(&plugin.manifest.id);
        }
        let mut updates = vec![];
        if let Some(value) = analyze_raw
            .get("health_suggestion")
            .filter(|v| !v.is_null())
        {
            if !plugin.manifest.extensions.is_empty() {
                plugin.activation()?.permits("health.suggest@1")?;
            }
            let s: crate::plugin::negotiation::HealthSuggestion =
                serde_json::from_value(value.clone())?;
            let record = s
                .bind(&plugin.manifest.id, provider_id, model_id, now_ms())
                .context("invalid probe health suggestion")?;
            let _active = plugin.effect_guard(&plugin_root)?;
            updates.push(record);
            upsert_health_records(&plugin_root, &updates)?;
        }
        return Ok(ActionExecutionResult {
            plugin_id: plugin.manifest.id.clone(),
            action_id: "probe".into(),
            message: summary,
            ok: true,
            view,
            data: analyze_raw.get("data").filter(|v| !v.is_null()).cloned(),
            health_updates: updates,
        });
    }
    let mut result: ActionExecutionResult =
        serde_json::from_value(analyze_raw).context("parse probe.analyze response")?;
    result.plugin_id = plugin.manifest.id.clone();
    for record in &mut result.health_updates {
        record.plugin_id = plugin.manifest.id.clone();
    }
    if !result.health_updates.is_empty() {
        let _ = upsert_health_records(&plugin_root, &result.health_updates)?;
    }
    Ok(result)
}

async fn execute_challenge(
    plugin_root: &std::path::Path,
    client: &reqwest::Client,
    provider: &ProviderRuntime,
    model_id: &str,
    challenge: &ProbeChallenge,
) -> ProbeObservation {
    let started = Instant::now();
    let max_tokens = challenge.max_tokens.clamp(16, MAX_CHALLENGE_TOKENS);
    let endpoint = provider.endpoint_for_model(model_id);
    let mut url = endpoint.url.into_owned();
    if endpoint.protocol == ProviderProtocol::GoogleGemini
        && let Some(stripped) = url.path().strip_suffix(":streamGenerateContent")
    {
        let next_path = format!("{stripped}:generateContent");
        url.set_path(&next_path);
    }
    let mut body = build_probe_body(endpoint.protocol, model_id, challenge, max_tokens);
    let response = match send_probe(
        plugin_root,
        client,
        provider,
        model_id,
        url,
        &mut body,
        endpoint.protocol,
    )
    .await
    {
        Ok(response) => response,
        Err(_) => {
            return failed_observation(
                &challenge.id,
                started,
                None,
                "provider probe request failed".into(),
            );
        }
    };
    let status = response.status().as_u16();
    let ttft_ms = started.elapsed().as_millis() as u64;
    if !(200..300).contains(&status) {
        // The prober and the provider can be different plugins. A vendor's
        // raw diagnostic can contain private headers, account ids or URLs.
        return failed_observation(
            &challenge.id,
            started,
            Some(status),
            format!("HTTP {status}"),
        );
    }
    // Leave room for five challenge observations in one 4 MiB sidecar frame.
    const MAX_PROBE_BYTES: usize = 512 * 1024;
    let raw_bytes = match crate::plugin_host::market::read_bounded_response(
        response,
        MAX_PROBE_BYTES,
        "plugin probe",
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(_) => {
            return failed_observation(
                &challenge.id,
                started,
                Some(status),
                "invalid probe body".into(),
            );
        }
    };
    let total_ms = started.elapsed().as_millis() as u64;
    let parsed: Value = match serde_json::from_slice(&raw_bytes) {
        Ok(val) => val,
        Err(error) => {
            return failed_observation(&challenge.id, started, Some(status), error.to_string());
        }
    };
    parse_probe_response(
        &challenge.id,
        endpoint.protocol,
        status,
        ttft_ms,
        total_ms,
        &parsed,
    )
}

async fn send_probe(
    plugin_root: &std::path::Path,
    client: &reqwest::Client,
    provider: &ProviderRuntime,
    model_id: &str,
    default_url: reqwest::Url,
    body: &mut Value,
    protocol: ProviderProtocol,
) -> anyhow::Result<reqwest::Response> {
    if !is_native_plugin_provider(provider.definition()) {
        return Ok(provider
            .apply_auth_for_protocol(client.post(default_url).json(body), protocol)
            .send()
            .await?);
    }
    let plugin_id = provider
        .definition()
        .native_plugin_id
        .as_deref()
        .context("missing native_plugin_id")?;
    let plugin = crate::plugin_host::load_plugin(plugin_root, plugin_id)?;
    if plugin.manifest.schema_version == 2
        && plugin.activation().is_ok_and(|a| a.api.minor >= 1)
        && plugin.manifest.capabilities.provider.is_none()
    {
        return Ok(provider
            .apply_auth_for_protocol(client.post(default_url).json(body), protocol)
            .send()
            .await?);
    }
    ensure!(plugin.record.enabled, "provider plugin is disabled");
    if plugin.manifest.schema_version == 2 && plugin.allows("provider.fetch@1") {
        return SHARED_SIDECAR_POOL.provider_fetch(plugin_root,&plugin,crate::plugin_host::sidecar::FetchRequest{
            url:&default_url,model:model_id,body,timeout:PROBE_HTTP_TIMEOUT,idle:false,account:None,
            context:json!({"kind":"probe","agent":"mixin","has_fallback":false,"request_id":uuid::Uuid::new_v4().to_string()})
        }).await;
    }
    let raw = SHARED_SIDECAR_POOL
        .call_plugin(
            plugin_root,
            &plugin,
            "provider.prepare_request",
            json!({
                "provider_id": provider.id(),
                "model_id": model_id,
                "default_url": default_url.as_str(),
                "force_refresh": false,
            }),
        )
        .await?;
    let prepared: crate::plugin::PreparedUpstreamRequest =
        serde_json::from_value(raw).context("parse provider.prepare_request")?;
    let (url, headers) = crate::upstream::resolve_native_plugin_request(
        &default_url,
        &prepared,
        &provider.definition().request_policy,
        body,
        || {
            let plugins = crate::plugin_host::load_installed_plugins(plugin_root)?;
            Ok(crate::plugin_host::CompiledDeclarative::compile(&plugins)
                .has_required_policy(provider.id()))
        },
    )?;
    Ok(client.post(url).headers(headers).json(body).send().await?)
}

fn build_probe_body(
    protocol: ProviderProtocol,
    model_id: &str,
    challenge: &ProbeChallenge,
    max_tokens: u64,
) -> Value {
    match protocol {
        ProviderProtocol::AnthropicMessages => {
            let mut body = json!({
                "model": model_id,
                "max_tokens": max_tokens,
                "stream": false,
                "messages": [{"role": "user", "content": challenge.prompt}],
            });
            if let Some(system) = &challenge.system {
                body["system"] = json!(system);
            }
            if let Some(temp) = challenge.temperature {
                body["temperature"] = json!(temp);
            }
            body
        }
        ProviderProtocol::OpenAiResponses => {
            let mut body = json!({
                "model": model_id,
                "stream": false,
                "max_output_tokens": max_tokens,
                "input": [{"type": "message", "role": "user", "content": challenge.prompt}],
            });
            if let Some(system) = &challenge.system {
                body["instructions"] = json!(system);
            }
            body
        }
        ProviderProtocol::GoogleGemini => {
            let mut generation_config = json!({ "maxOutputTokens": max_tokens });
            if let Some(temp) = challenge.temperature {
                generation_config["temperature"] = json!(temp);
            }
            let mut body = json!({
                "contents": [{"role": "user", "parts": [{"text": challenge.prompt}]}],
                "generationConfig": generation_config,
            });
            if let Some(system) = &challenge.system {
                body["systemInstruction"] = json!({"parts": [{"text": system}]});
            }
            body
        }
        ProviderProtocol::OpenAiChat => {
            let mut messages = Vec::new();
            if let Some(system) = &challenge.system {
                messages.push(json!({"role": "system", "content": system}));
            }
            messages.push(json!({"role": "user", "content": challenge.prompt}));
            let mut body = json!({
                "model": model_id,
                "stream": false,
                "max_tokens": max_tokens,
                "messages": messages,
            });
            if let Some(temp) = challenge.temperature {
                body["temperature"] = json!(temp);
            }
            body
        }
    }
}

fn parse_probe_response(
    challenge_id: &str,
    protocol: ProviderProtocol,
    status: u16,
    ttft_ms: u64,
    total_ms: u64,
    value: &Value,
) -> ProbeObservation {
    let reported_model = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match protocol {
        ProviderProtocol::AnthropicMessages => {
            let mut output_text = String::new();
            let mut reasoning_text = String::new();
            if let Some(blocks) = value.get("content").and_then(Value::as_array) {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                output_text.push_str(t);
                            }
                        }
                        Some("thinking") => {
                            if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                                reasoning_text.push_str(t);
                            }
                        }
                        _ => {}
                    }
                }
            }
            ProbeObservation {
                challenge_id: challenge_id.to_owned(),
                ok: true,
                http_status: Some(status),
                ttft_ms,
                total_ms,
                reported_model,
                output_text,
                reasoning_text,
                input_tokens: value
                    .pointer("/usage/input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                output_tokens: value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                reasoning_tokens: 0,
                finish_reason: value
                    .get("stop_reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                error: None,
            }
        }
        ProviderProtocol::OpenAiResponses => {
            let mut output_text = String::new();
            if let Some(items) = value.get("output").and_then(Value::as_array) {
                for item in items {
                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                        for part in parts {
                            if let Some(t) = part.get("text").and_then(Value::as_str) {
                                output_text.push_str(t);
                            }
                        }
                    }
                }
            }
            ProbeObservation {
                challenge_id: challenge_id.to_owned(),
                ok: true,
                http_status: Some(status),
                ttft_ms,
                total_ms,
                reported_model,
                output_text,
                reasoning_text: String::new(),
                input_tokens: value
                    .pointer("/usage/input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                output_tokens: value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                reasoning_tokens: value
                    .pointer("/usage/output_tokens_details/reasoning_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                finish_reason: value
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                error: None,
            }
        }
        ProviderProtocol::GoogleGemini => parse_gemini_probe_response(
            challenge_id,
            status,
            ttft_ms,
            total_ms,
            reported_model,
            value,
        ),
        ProviderProtocol::OpenAiChat => {
            let msg = value.pointer("/choices/0/message");
            let output_text = msg
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let reasoning_text = msg
                .and_then(|m| m.get("reasoning_content").or_else(|| m.get("reasoning")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            ProbeObservation {
                challenge_id: challenge_id.to_owned(),
                ok: true,
                http_status: Some(status),
                ttft_ms,
                total_ms,
                reported_model,
                output_text,
                reasoning_text,
                input_tokens: value
                    .pointer("/usage/prompt_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                output_tokens: value
                    .pointer("/usage/completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                reasoning_tokens: value
                    .pointer("/usage/completion_tokens_details/reasoning_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                finish_reason: value
                    .pointer("/choices/0/finish_reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                error: None,
            }
        }
    }
}

fn parse_gemini_probe_response(
    challenge_id: &str,
    status: u16,
    ttft_ms: u64,
    total_ms: u64,
    reported_model: Option<String>,
    value: &Value,
) -> ProbeObservation {
    let mut output_text = String::new();
    let mut reasoning_text = String::new();
    if let Some(parts) = value
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
    {
        for part in parts {
            let Some(text) = part.get("text").and_then(Value::as_str) else {
                continue;
            };
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                reasoning_text.push_str(text);
            } else {
                output_text.push_str(text);
            }
        }
    }
    ProbeObservation {
        challenge_id: challenge_id.to_owned(),
        ok: true,
        http_status: Some(status),
        ttft_ms,
        total_ms,
        reported_model: value
            .get("modelVersion")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(reported_model),
        output_text,
        reasoning_text,
        input_tokens: value
            .pointer("/usageMetadata/promptTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: value
            .pointer("/usageMetadata/candidatesTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        reasoning_tokens: value
            .pointer("/usageMetadata/thoughtsTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        finish_reason: value
            .pointer("/candidates/0/finishReason")
            .and_then(Value::as_str)
            .map(str::to_owned),
        error: None,
    }
}

fn failed_observation(
    challenge_id: &str,
    started: Instant,
    http_status: Option<u16>,
    error: String,
) -> ProbeObservation {
    let elapsed = started.elapsed().as_millis() as u64;
    ProbeObservation {
        challenge_id: challenge_id.to_owned(),
        ok: false,
        http_status,
        ttft_ms: elapsed,
        total_ms: elapsed,
        reported_model: None,
        output_text: String::new(),
        reasoning_text: String::new(),
        input_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        finish_reason: None,
        error: Some(error),
    }
}

fn default_challenge_tokens() -> u64 {
    256
}

#[allow(dead_code)]
fn _assert_health_record_type(_: &HealthRecord) {}
