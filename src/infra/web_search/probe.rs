use super::types::*;
use super::*;

pub(super) async fn fetch_release_reference(client: &Client) -> anyhow::Result<String> {
    let response = client
        .get(RELEASE_REFERENCE_URL)
        .header("user-agent", "codex-mixin-web-search-probe")
        .timeout(Duration::from_secs(10))
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        anyhow::bail!("release reference endpoint returned {status}");
    }
    serde_json::from_str::<Value>(&body)?
        .get("tag_name")
        .and_then(Value::as_str)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .context("release reference response has no tag_name")
}

pub(super) async fn probe_model(
    client: &Client,
    provider: &ProviderRuntime,
    upstream_model: &str,
    web_search_tool_type: &str,
    release_reference: Option<&str>,
) -> anyhow::Result<(bool, String)> {
    let mut last_error = None;
    for _ in 0..NO_EVIDENCE_PROBE_ATTEMPTS {
        let verdict = match timeout(
            PROBE_ATTEMPT_TIMEOUT,
            probe_model_once(
                client,
                provider,
                upstream_model,
                web_search_tool_type,
                release_reference,
            ),
        )
        .await
        {
            Ok(Ok(verdict)) => verdict,
            Ok(Err(error)) => {
                last_error = Some(error);
                continue;
            }
            Err(_) => {
                last_error = Some(anyhow::anyhow!(
                    "web search probe attempt timed out after {} seconds",
                    PROBE_ATTEMPT_TIMEOUT.as_secs()
                ));
                continue;
            }
        };
        match verdict {
            ProbeVerdict::Supported(evidence) => {
                return Ok((true, evidence.to_owned()));
            }
            ProbeVerdict::Unsupported(evidence) => return Ok((false, evidence.to_owned())),
            ProbeVerdict::RejectedRequest(status) => {
                anyhow::bail!("web search probe request returned {status}; capability is unknown")
            }
            ProbeVerdict::NoEvidence => {}
        }
    }
    if let Some(error) = last_error {
        return Err(error);
    }
    anyhow::bail!("web search probe returned no conclusive evidence")
}

pub(super) async fn probe_model_once(
    client: &Client,
    provider: &ProviderRuntime,
    upstream_model: &str,
    web_search_tool_type: &str,
    release_reference: Option<&str>,
) -> anyhow::Result<ProbeVerdict> {
    let endpoint = provider.endpoint_for_model(upstream_model);
    anyhow::ensure!(
        endpoint.protocol == ProviderProtocol::AnthropicMessages,
        "this web search probe requires Anthropic Messages"
    );
    let mut body = json!({
        "model": upstream_model,
        "max_tokens": 512,
        "stream": true,
        "messages": [{
            "role": "user",
            "content": [{"type": "text", "text": PROBE_PROMPT}]
        }],
        "tool_choice": {"type": "tool", "name": "web_search"},
        "tools": [
            {
                "type": web_search_tool_type,
                "name": "web_search",
                "max_uses": 1
            },
            {
                "name": "codex_mixin_probe_noop",
                "description": "Compatibility probe only. Never call this tool.",
                "input_schema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            }
        ]
    });
    if provider.uses_session_affinity() {
        body["metadata"] = json!({
            "user_id": format!("web-search-probe-{}", uuid::Uuid::new_v4().simple())
        });
    }
    let native_headers = provider.native_auth_headers().await?;
    let base = client
        .post(endpoint.url.into_owned())
        .header("accept", "text/event-stream");
    let request = match &native_headers {
        Some(headers) => base.headers(headers.clone()),
        None => provider.apply_auth_for_protocol(base, endpoint.protocol),
    };
    let request =
        provider.apply_anthropic_beta(request, provider.definition().anthropic_beta.as_deref());
    let response = request.json(&body).send().await?;
    let status = response.status();
    if !status.is_success() {
        if matches!(
            status,
            reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::UNPROCESSABLE_ENTITY
        ) {
            // Validation can fail for the envelope, authorization or model ID,
            // not necessarily the hosted tool. Do not retry a rejected request.
            return Ok(if explicitly_rejects_hosted_tool(response).await {
                ProbeVerdict::Unsupported("explicit_unsupported_web_search_tool")
            } else {
                ProbeVerdict::RejectedRequest(status)
            });
        }
        anyhow::bail!("web search probe endpoint returned {status}");
    }

    let mut observation = ProbeObservation::default();
    let mut decoder = SseDecoder::default();
    let mut response_stream = response.bytes_stream();
    let mut raw_response = Vec::new();
    while let Some(chunk) = response_stream.next().await {
        let chunk = chunk?;
        raw_response.extend_from_slice(&chunk);
        for event in decoder.push(&chunk) {
            let payload: Value = serde_json::from_str(&event.data)
                .context("web search probe returned invalid SSE JSON")?;
            observation.observe(&payload);
            if observation.ordinary_tool_call {
                return Ok(ProbeVerdict::Unsupported("ordinary_client_tool_call"));
            }
            if let Some(error) = &observation.error {
                anyhow::bail!("web search probe stream failed: {error}");
            }
        }
    }
    if !decoder.remaining().is_empty() {
        let payload: Value = serde_json::from_slice(decoder.remaining())
            .context("web search probe returned neither valid SSE nor JSON")?;
        observation.observe(&payload);
    }
    if let Some(error) = observation.error {
        anyhow::bail!("web search probe failed: {error}");
    }

    // Run the same mapper used for real requests and judge from its output:
    // pairing, id-less aborted empty searches and interleaved calls follow the
    // mapper's rules, and only a completed `web_search_call` item counts as
    // positive evidence (skipped or failed searches produce none).
    let upstream =
        futures_util::stream::iter([Ok::<_, reqwest::Error>(bytes::Bytes::from(raw_response))]);
    let mapped = crate::protocol::openai_events::map_anthropic_sse(
        upstream,
        json!({"model": upstream_model}),
        crate::protocol::convert::ToolNameMap::default(),
    );
    tokio::pin!(mapped);
    let mut mapped_decoder = SseDecoder::default();
    let mut mapped_completed = false;
    let mut mapped_failed = false;
    let mut mapped_search_completed = false;
    let mut mapped_search_item_seen = false;
    while let Some(chunk) = mapped.next().await {
        for event in mapped_decoder.push(&chunk.expect("infallible mapper")) {
            match event.event.as_deref() {
                Some("response.completed") => {
                    mapped_completed = true;
                    if let Ok(value) = serde_json::from_str::<Value>(&event.data)
                        && let Some(items) =
                            value.pointer("/response/output").and_then(Value::as_array)
                    {
                        for item in items.iter().filter(|item| {
                            item.get("type").and_then(Value::as_str) == Some("web_search_call")
                        }) {
                            mapped_search_item_seen = true;
                            if item.get("status").and_then(Value::as_str) == Some("completed") {
                                mapped_search_completed = true;
                            }
                        }
                    }
                }
                Some("response.failed") => mapped_failed = true,
                _ => {}
            }
        }
    }
    if mapped_failed {
        anyhow::bail!("web search probe failed inside the response mapper");
    }
    if observation.ordinary_tool_call {
        return Ok(ProbeVerdict::Unsupported("ordinary_client_tool_call"));
    }
    if observation.server_tool_started
        && mapped_search_completed
        && observation.message_stop
        && mapped_completed
    {
        return Ok(ProbeVerdict::Supported("complete_server_tool_lifecycle"));
    }
    if !upstream_model.to_ascii_lowercase().starts_with("gpt-") {
        return Ok(ProbeVerdict::NoEvidence);
    }
    // Text fallback only applies to flattened text-only replies. Once structured
    // hosted search blocks were emitted, skipped or failed searches must not be
    // rescued by a matching release tag in the text.
    if observation.server_tool_started || mapped_search_item_seen {
        return Ok(ProbeVerdict::NoEvidence);
    }
    let Some(release_reference) = release_reference else {
        anyhow::bail!(
            "cannot verify flattened web search because release reference is unavailable"
        );
    };
    if response_matches_release(&observation.text, release_reference) {
        return Ok(ProbeVerdict::Supported("verified_flattened_search_result"));
    }
    Ok(ProbeVerdict::NoEvidence)
}

// The first tool in our fixed probe envelope is hosted search. A rejection
// of that exact tool is stronger evidence than an unrelated 4xx or free text.
async fn explicitly_rejects_hosted_tool(mut response: reqwest::Response) -> bool {
    const MAX_ERROR_BYTES: usize = 4096;
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= MAX_ERROR_BYTES - body.len() => {
                body.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            _ => return false,
        }
    }
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return false;
    };
    matches!(
        value.pointer("/error/code").and_then(Value::as_str),
        Some("unsupported_tool" | "unsupported_tool_type")
    ) && matches!(
        value.pointer("/error/param").and_then(Value::as_str),
        Some("tools[0].type" | "tools.0.type")
    )
}

pub(super) enum ProbeVerdict {
    RejectedRequest(reqwest::StatusCode),
    Supported(&'static str),
    Unsupported(&'static str),
    NoEvidence,
}

#[derive(Default)]
pub(super) struct ProbeObservation {
    pub(super) server_tool_started: bool,
    pub(super) message_stop: bool,
    pub(super) ordinary_tool_call: bool,
    pub(super) text: String,
    pub(super) error: Option<String>,
}

impl ProbeObservation {
    pub(super) fn observe(&mut self, payload: &Value) {
        match payload.get("type").and_then(Value::as_str) {
            Some("content_block_start") => {
                self.observe_content_block(payload.get("content_block").unwrap_or(&Value::Null));
            }
            Some("content_block_delta") => {
                if let Some(text) = payload.pointer("/delta/text").and_then(Value::as_str) {
                    self.text.push_str(text);
                }
            }
            Some("error") => {
                self.error = payload
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("message").and_then(Value::as_str))
                    .map(str::to_owned)
                    .or_else(|| Some(payload.to_string()));
            }
            Some("message") | None => {
                if let Some(content) = payload.get("content").and_then(Value::as_array) {
                    for block in content {
                        self.observe_content_block(block);
                    }
                }
                if let Some(error) = payload.pointer("/error/message").and_then(Value::as_str) {
                    self.error = Some(error.to_owned());
                }
            }
            Some("message_stop") => self.message_stop = true,
            _ => {}
        }
    }

    fn observe_content_block(&mut self, block: &Value) {
        match block.get("type").and_then(Value::as_str) {
            Some("server_tool_use")
                if block.get("name").and_then(Value::as_str) == Some("web_search") =>
            {
                self.server_tool_started = true;
            }
            Some("tool_use") if block.get("name").and_then(Value::as_str) == Some("web_search") => {
                self.ordinary_tool_call = true;
            }
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    self.text.push_str(text);
                }
            }
            _ => {}
        }
    }
}

pub(super) fn response_matches_release(text: &str, release_reference: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let release_reference = release_reference.to_ascii_lowercase();
    let bare_version = release_reference
        .strip_prefix("rust-v")
        .or_else(|| release_reference.strip_prefix('v'))
        .unwrap_or(&release_reference);
    text.contains(&release_reference) || text.contains(bare_version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ProviderModel, ProviderPreset, ProviderRegistry};
    use axum::Router;
    use axum::http::header;
    use axum::routing::post;

    async fn spawn_sse_upstream(sse: String) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/v1/messages",
            post(move || {
                let sse = sse.clone();
                async move { ([(header::CONTENT_TYPE, "text/event-stream")], sse) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, handle)
    }

    fn sse(events: &[Value]) -> String {
        events
            .iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
            .collect()
    }

    async fn run_probe_against(base_url: &str) -> anyhow::Result<ProbeVerdict> {
        let mut def = ProviderPreset::Custom.create("custom", "fixture-key");
        def.base_url = base_url.to_owned();
        def.api_path = "/v1/messages".to_owned();
        def.protocol = ProviderProtocol::AnthropicMessages;
        def.cached_models = vec![ProviderModel {
            id: "gpt-test".to_owned(),
            ..Default::default()
        }];
        def.selected_models = vec!["gpt-test".to_owned()];
        let registry = ProviderRegistry::new(vec![def]).unwrap();
        let resolved = registry.resolve("gpt-test-custom").unwrap();
        let client = Client::builder().no_proxy().build()?;
        probe_model_once(
            &client,
            resolved.provider,
            "gpt-test",
            "web_search_20250305",
            Some("rust-v0.123.4"),
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gpt_text_fallback_does_not_override_skipped_empty_search() {
        let body = sse(&[
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"gpt-test","stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","name":"web_search","input":{}}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","content":[]}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":"tag is rust-v0.123.4"}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"message_stop"}),
        ]);
        let (base, handle) = spawn_sse_upstream(body).await;
        let verdict = run_probe_against(&base).await.unwrap();
        handle.abort();
        assert!(
            matches!(verdict, ProbeVerdict::NoEvidence),
            "skipped empty search is not flattened text search"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gpt_text_fallback_does_not_override_failed_search_item() {
        let body = sse(&[
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"gpt-test","stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srv_fail_1","name":"web_search","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"codex\"}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"srv_fail_1","content":[{"type":"web_search_tool_result_error","error_code":"max_uses_exceeded"}]}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":"tag is rust-v0.123.4"}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"message_stop"}),
        ]);
        let (base, handle) = spawn_sse_upstream(body).await;
        let verdict = run_probe_against(&base).await.unwrap();
        handle.abort();
        assert!(
            matches!(verdict, ProbeVerdict::NoEvidence),
            "failed search item must not be overridden by text tag"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gpt_plain_text_tag_still_uses_text_fallback() {
        let body = sse(&[
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"gpt-test","stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Latest release tag is rust-v0.123.4"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_stop"}),
        ]);
        let (base, handle) = spawn_sse_upstream(body).await;
        let verdict = run_probe_against(&base).await.unwrap();
        handle.abort();
        assert!(matches!(
            verdict,
            ProbeVerdict::Supported("verified_flattened_search_result")
        ));
    }
}
