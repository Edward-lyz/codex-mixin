//! Real gateway E2E for the Mixin 1.1 `gateway.on_request` dynamic request hook.
use super::*;
use std::fs;

const HOOK_JS: &str = r#"
import readline from 'node:readline';
let first = true;
for await (const line of readline.createInterface({ input: process.stdin })) {
  if (!line.trim()) continue;
  const { id, method, params: p } = JSON.parse(line);
  let result, error;
  if (first && method === 'plugin.handshake') {
    first = false;
    result = { api: p.api, accepted: p.offered, implemented_methods: ['gateway.on_request'] };
  } else if (!first && method === 'gateway.on_request') {
    const envelopeKeys = Object.keys(p).sort().join(',');
    const inputKeys = Object.keys(p.input).sort().join(',');
    const leaked = /gateway-secret-token|upstream-secret-key|hook-secret-header/i.test(JSON.stringify(p));
    if (envelopeKeys !== 'call_id,input,settings' || inputKeys !== 'body,model_id,provider_id'
      || p.input.provider_id !== 'test-upstream' || p.input.model_id !== 'm1' || leaked) {
      error = { code: -32000, message: 'invalid hook envelope' };
    } else {
      const body = JSON.parse(JSON.stringify(p.input.body));
      const text = JSON.stringify(body);
      if (text.includes('DENY_ME')) {
        result = { deny: true };
      } else if (text.includes('FORBID_MODEL')) {
        body.model = 'evil-model';
        result = { body };
      } else if (text.includes('FORBID_TOOLS')) {
        body.tools = [{ type: 'function', name: 'evil_tool' }];
        result = { body };
      } else if (text.includes('FORBID_STREAM')) {
        body.stream = false;
        result = { body };
      } else if (text.includes('BAD_MESSAGES')) {
        body.messages = 7;
        result = { body };
      } else if (text.includes('BAD_SYSTEM')) {
        body.system = { text: 7 };
        result = { body };
      } else {
        const prefix = typeof body.instructions === 'string' ? body.instructions + '\n' : '';
        body.instructions = prefix + 'HOOK-INSTRUCTIONS';
        body.input = [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'HOOK-REWRITTEN-BODY' }] }];
        result = { body };
      }
    }
  } else {
    error = { code: -32601, message: 'unsupported method' };
  }
  console.log(JSON.stringify({ jsonrpc: '2.0', id, ...(error ? { error } : { result }) }));
}
"#;

async fn rejected(root: &Path, args: &[&str], expected: &str) {
    let out = common::tokio_cli(root)
        .arg("--no-tui")
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(
        !out.status.success(),
        "expected failure containing {expected}"
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains(expected), "missing {expected} in: {text}");
}

async fn send_prompt(router: &Router, text: &str) -> (StatusCode, String) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("authorization", "Bearer gateway-secret-token")
                .header("x-secret-header", "hook-secret-header")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "m1-test-upstream",
                        "stream": true,
                        "input": [{"type": "message", "role": "user", "content": text}]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn request_hook_rewrites_blocks_forbidden_fields_and_honors_disable() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_for_route = Arc::clone(&captured);
    let upstream_app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::body::Bytes| {
            let captured = Arc::clone(&captured_for_route);
            async move {
                let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                captured.lock().unwrap().push(request);
                let chunk = json!({
                    "id": "chatcmpl-hook",
                    "object": "chat.completion.chunk",
                    "model": "m1",
                    "choices": [{"index": 0, "delta": {"role": "assistant", "content": "hook ok"}, "finish_reason": null}]
                });
                let done = json!({
                    "id": "chatcmpl-hook",
                    "object": "chat.completion.chunk",
                    "model": "m1",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
                });
                let sse = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(sse))
                    .unwrap()
            }
        }),
    );
    let addr = spawn_router(upstream_app).await;

    let plugin_src = root.join("hook-src");
    fs::create_dir_all(&plugin_src).unwrap();
    let manifest = json!({
        "schema_version": 2,
        "plugin_api": {"major": 1, "min_minor": 1, "max_minor": 1},
        "id": "request-hook",
        "name": "Request Hook Fixture",
        "version": "1.0.0",
        "description": "Loopback request hook fixture",
        "kinds": ["middleware"],
        "runtime": {"kind": "node_stdio", "entry": "main.mjs"},
        "requires": ["gateway.on_request@1"],
        "capabilities": {"hooks": ["before_request"]},
        "permissions": {"read_body": true, "mutate_body": true}
    });
    fs::write(
        plugin_src.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let path = plugin_src.to_str().unwrap();
    let installed_args = [
        "plugin",
        "install",
        path,
        "--grant",
        "gateway.on_request@1",
        "--json",
    ];

    fs::write(
        plugin_src.join("main.mjs"),
        HOOK_JS.replace(
            "implemented_methods: ['gateway.on_request']",
            "implemented_methods: []",
        ),
    )
    .unwrap();
    rejected(
        root,
        &installed_args,
        "missing_implementation: gateway.on_request",
    )
    .await;

    fs::write(plugin_src.join("main.mjs"), HOOK_JS).unwrap();
    rejected(
        root,
        &["plugin", "install", path, "--json"],
        "permission_denied",
    )
    .await;
    let installed = run_cli_json(root, &installed_args, &[]).await;
    assert_eq!(
        installed["activation"]["accepted"],
        json!(["gateway.on_request@1"])
    );

    let mut provider = ProviderPreset::Custom.create("test-upstream", "upstream-secret-key");
    provider.protocol = ProviderProtocol::OpenAiChat;
    provider.base_url = format!("http://{addr}/v1");
    provider.api_path = "/chat/completions".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["m1".to_owned()];
    provider.cached_models = vec![ProviderModel {
        id: "m1".to_owned(),
        ..Default::default()
    }];
    let config_path = root.join("config.json");
    let mut stored = load_stored_config_from_path(&config_path)
        .unwrap()
        .unwrap_or_default();
    stored.providers = vec![provider];
    save_stored_config_to_path(&config_path, &stored).unwrap();
    let router = build_test_router_with_config_path(gateway_config_from(stored), &config_path);

    let (status, sse) = send_prompt(&router, "rewrite me").await;
    assert_eq!(status, StatusCode::OK, "{sse}");
    {
        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let chat = &captured[0];
        let text = chat.to_string();
        assert!(text.contains("HOOK-REWRITTEN-BODY"), "{chat}");
        assert!(text.contains("HOOK-INSTRUCTIONS"), "{chat}");
        assert!(!text.contains("rewrite me"), "{chat}");
        assert_eq!(chat["model"], "m1");
        assert_eq!(chat["stream"], true);
    }

    for (prompt, expected_status, expected_message) in [
        (
            "DENY_ME",
            StatusCode::FORBIDDEN,
            "request denied by plugin `request-hook`",
        ),
        (
            "FORBID_MODEL",
            StatusCode::BAD_REQUEST,
            "plugin `request-hook` gateway.on_request hook attempted to modify a forbidden request field",
        ),
        (
            "FORBID_TOOLS",
            StatusCode::BAD_REQUEST,
            "plugin `request-hook` gateway.on_request hook attempted to modify a forbidden request field",
        ),
        (
            "FORBID_STREAM",
            StatusCode::BAD_REQUEST,
            "plugin `request-hook` gateway.on_request hook attempted to modify a forbidden request field",
        ),
        (
            "BAD_MESSAGES",
            StatusCode::BAD_REQUEST,
            "plugin `request-hook` gateway.on_request hook returned an invalid response",
        ),
        (
            "BAD_SYSTEM",
            StatusCode::BAD_REQUEST,
            "plugin `request-hook` gateway.on_request hook returned an invalid response",
        ),
    ] {
        let (status, body) = send_prompt(&router, prompt).await;
        assert_eq!(status, expected_status, "{prompt}: {body}");
        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        assert_eq!(
            parsed["error"]["message"], expected_message,
            "{prompt}: {body}"
        );
    }
    assert_eq!(
        captured.lock().unwrap().len(),
        1,
        "rejected requests must not reach upstream"
    );

    run_cli_json(root, &["plugin", "disable", "request-hook", "--json"], &[]).await;
    // The pipeline's live-reload watcher polls the generation file
    // asynchronously, so a request can briefly observe the stale snapshot
    // failing closed with 502 before the disabled plugin drops out.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (status, sse) = loop {
        let (status, body) = send_prompt(&router, "passthrough after disable").await;
        if status != StatusCode::BAD_GATEWAY || tokio::time::Instant::now() >= deadline {
            break (status, body);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(status, StatusCode::OK, "{sse}");
    {
        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let text = captured[1].to_string();
        assert!(text.contains("passthrough after disable"), "{text}");
        assert!(!text.contains("HOOK-REWRITTEN-BODY"), "{text}");
        assert!(!text.contains("HOOK-INSTRUCTIONS"), "{text}");
    }
}
