use super::*;
use std::fs;

const FIXTURE: &str = r#"
import readline from "node:readline";
for await (const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p} = JSON.parse(line);
  let result;
  if (method === "plugin.handshake") {
    result={api:p.api,accepted:p.offered,implemented_methods:["privacy.detect"]};
  } else if (method === "privacy.detect") {
    if (p.credentials || p.input.provider_id !== "protected") throw Error("incorrect context");
    const detections = [];
    for (const [index,text] of p.input.texts.entries()) {
      const name = "Ada Lovelace";
      if (!text.includes(name)) continue;
      const start = Buffer.byteLength(text.slice(0, text.indexOf(name)));
      detections.push({index,start:text.includes("invalid")?1:start,
        end:start+Buffer.byteLength(name),label:"PERSON"});
    }
    result={detections};
  } else throw Error("unexpected RPC method");
  console.log(JSON.stringify({jsonrpc:"2.0",id,result}));
}
"#;

#[tokio::test]
async fn privacy_model_masks_restores_and_blocks_bad_model_offsets() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("privacy-fixture");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec(&json!({
            "schema_version":2,"plugin_api":{"major":1,"min_minor":1,"max_minor":1},
            "id":"model-fixture","name":"Privacy fixture","description":"Deterministic local spans",
            "version":"1.0.0","kinds":["middleware"],
            "runtime":{"kind":"node_stdio","entry":"main.mjs"},
            "permissions":{"read_body":true},
            "requires":["privacy.detect@1"],
            "settings_schema":[{"key":"providers_include","kind":"string_list",
              "default":[],"label":"Protected provider IDs"}]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(source.join("main.mjs"), FIXTURE).unwrap();
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            source.to_str().unwrap(),
            "--grant",
            "privacy.detect@1",
            "--json",
        ],
        &[],
    )
    .await;

    let before = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    assert_eq!(
        before["plugins"][0]["activation_stage"],
        "needs_configuration"
    );
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            "model-fixture",
            "--values-json",
            r#"{"providers_include":["protected"]}"#,
            "--json",
        ],
        &[],
    )
    .await;
    let after = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    assert_eq!(after["plugins"][0]["activation_stage"], "active");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&recorded);
    let upstream = spawn_router(Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen = Arc::clone(&seen);
            async move {
                let text = body["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                seen.lock().unwrap().push(text.clone());
                if text.contains("fails upstream") && text.contains("<<M:PERSON:") {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let reply = |delta: Value, finish| {
                    format!(
                        "data: {}\n\n",
                        json!({
                            "id":"fixture","object":"chat.completion.chunk","model":"m1",
                            "choices":[{"index":0,"delta":delta,"finish_reason":finish}]
                        })
                    )
                };
                let mut sse = String::new();
                for (index, character) in text.chars().enumerate() {
                    let mut delta = json!({"content":character.to_string()});
                    if index == 0 {
                        delta["role"] = json!("assistant");
                    }
                    sse.push_str(&reply(delta, Value::Null));
                }
                sse.push_str(&reply(json!({}), json!("stop")));
                sse.push_str("data: [DONE]\n\n");
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    sse,
                )
                    .into_response()
            }
        }),
    ))
    .await;
    let provider = |id: &str| {
        let mut provider = ProviderPreset::Custom.create(id, "fixture-key");
        provider.id = id.to_owned();
        provider.protocol = ProviderProtocol::OpenAiChat;
        provider.base_url = format!("http://{upstream}/v1");
        provider.api_path = "/chat/completions".to_owned();
        provider.model_source = ProviderModelSource::Static;
        provider.selected_models = vec!["m1".to_owned()];
        provider.cached_models = vec![ProviderModel {
            id: "m1".to_owned(),
            ..Default::default()
        }];
        provider
    };
    let gateway = build_test_router_with_config_path(
        gateway_config_from(StoredGatewayConfig {
            providers: vec![provider("protected"), provider("untouched")],
            failover_routes: vec![FailoverRoute {
                source: "m1-protected".to_owned(),
                fallbacks: vec!["m1-untouched".to_owned()],
                ..Default::default()
            }],
            ..Default::default()
        }),
        &root.join("config.json"),
    );
    let request = |model: &str, text: &str| {
        gateway.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("session_id", "stable-privacy-user")
                .body(Body::from(
                    json!({
                        "model":model,"stream":true,
                        "input":[{"type":"message","role":"user","content":text}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
    };
    for _ in 0..2 {
        let response = request("m1-protected", "你好 Ada Lovelace").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let data = response.into_body().collect().await.unwrap().to_bytes();
        let sse = String::from_utf8(data.to_vec()).unwrap();
        assert!(sse.contains("Ada Lovelace"), "{sse}");
        assert!(!sse.contains("<<M:PERSON:"));
    }
    let response = request("m1-protected", "你好 invalid Ada Lovelace")
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = request("m1-protected", "你好 Ada Lovelace fails upstream")
        .await
        .unwrap();
    assert!(!response.status().is_success());
    let response = request("m1-untouched", "你好 Ada Lovelace").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().collect().await.unwrap();
    let seen = recorded.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert!(seen[0].contains("<<M:PERSON:"));
    assert!(!seen[0].contains("Ada Lovelace"));
    assert_eq!(seen[0], seen[1]);
    assert!(seen[2].contains("<<M:PERSON:"));
    assert_eq!(seen[3], "你好 Ada Lovelace");
}
