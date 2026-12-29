//! Real gateway E2E for the Mixin 1.1 `gateway.on_request` dynamic request hook.
use super::*;
use std::fs;

#[tokio::test]
async fn reported_model_guard_retries_before_delivery_and_caps_replay() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let received = calls.clone();
    let upstream = Router::new().route("/v1/chat/completions", post(move |body: axum::body::Bytes| {
        let received = received.clone();
        async move {
            let mut calls = received.lock().unwrap();
            calls.push(serde_json::from_slice::<Value>(&body).unwrap());
            let (model, text) = match calls.len() {
                2 => ("m1-good", "safe-answer"),
                5 => ("m1-good", "first-try"),
                _ => ("m1-blocked", "discard-me"),
            };
            // Multiple wire events can be coalesced into one HTTP read. The
            // first reported identity must not be hidden by a later alias.
            let first=json!({"id":"test","model":model,"choices":[{"index":0,"delta":{"role":"assistant"}}]});
            let part = json!({"id":"test","model":"m1","choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]});
            Response::builder().header("content-type","text/event-stream")
                .body(Body::from(format!("data: {first}\n\ndata: {part}\n\ndata: [DONE]\n\n"))).unwrap()
        }
    }));
    let addr = spawn_router(upstream).await;
    let source = root.join("guard");
    fs::create_dir_all(&source).unwrap();
    fs::write(
        source.join("mixin-plugin.json"),
        json!({
            "schema_version":2,"plugin_api":{"major":1,"min_minor":1,"max_minor":1},
            "id":"guard","name":"Response guard","version":"1.0.0","description":"Local guard",
            "kinds":["middleware"],"runtime":{"kind":"node_stdio","entry":"main.mjs"},
            "requires":["gateway.on_attempt@1"],"permissions":{},"capabilities":{}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(source.join("main.mjs"),r#"
import readline from 'node:readline';
for await (const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p}=JSON.parse(line);
  const result=method==='plugin.handshake'
    ? {api:p.api,accepted:p.offered,implemented_methods:['gateway.on_attempt']}
    : method==='gateway.on_attempt' && p.input.model_id==='m1' && p.input.provider_id==='test-upstream'
      && !p.credentials && !p.input.body && !/gateway-secret-token|upstream-secret-key|private-prompt/.test(line)
      ? {decision:p.input.reported_model?.endsWith('-blocked')?'retry':'accept'}
      : {decision:'reject'};
  console.log(JSON.stringify({jsonrpc:'2.0',id,result}));
}
"#).unwrap();
    let path = source.to_str().unwrap();
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            path,
            "--grant",
            "gateway.on_attempt@1",
            "--json",
        ],
        &[],
    )
    .await;
    let mut provider = ProviderPreset::Custom.create("test-upstream", "upstream-secret-key");
    provider.protocol = ProviderProtocol::OpenAiChat;
    provider.base_url = format!("http://{addr}/v1");
    provider.api_path = "/chat/completions".into();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["m1".into()];
    provider.cached_models = vec![ProviderModel {
        id: "m1".into(),
        ..Default::default()
    }];
    let config = root.join("config.json");
    let mut stored = load_stored_config_from_path(&config)
        .unwrap()
        .unwrap_or_default();
    stored.providers = vec![provider];
    save_stored_config_to_path(&config, &stored).unwrap();
    let router = build_test_router_with_config_path(gateway_config_from(stored), &config);
    let (status, answer) = send_prompt(&router, "private-prompt").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(
        answer.contains("safe-answer") && !answer.contains("discard-me"),
        "{answer}"
    );
    assert_eq!(answer.matches("event: response.created").count(), 1);
    {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0], requests[1]);
    }
    let (status, answer) = send_prompt(&router, "second").await;
    assert!(
        !status.is_success() && !answer.contains("discard-me"),
        "{status} {answer}"
    );
    assert_eq!(calls.lock().unwrap().len(), 4);
    let (_, answer) = send_prompt(&router, "third").await;
    assert!(answer.contains("first-try"), "{answer}");
    assert_eq!(calls.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn plugin_context_distinguishes_nested_agents_and_preserves_client_boundaries() {
    use codex_mixin::gateway_access::GatewayApiKey;

    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let source = root.join("context-hook");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("mixin-plugin.json"),json!({
        "id":"context-hook","name":"Request context","description":"E2E","version":"1.0.0",
        "schema_version":2,"plugin_api":{"major":1,"min_minor":1,"max_minor":1},"requires":["gateway.on_begin@1"],
        "kinds":["middleware"],"runtime":{"kind":"node_stdio","entry":"index.mjs"},
        "permissions":{"read_body":true,"mutate_body":true,"fs_data":true}
    }).to_string()).unwrap();
    fs::write(
        source.join("mixin-sdk.mjs"),
        include_str!("../../skills/mixin-plugin-development/assets/hello-mixin-sdk/mixin-sdk.mjs"),
    )
    .unwrap();
    fs::write(
        source.join("index.mjs"),
        r#"
import {serve} from './mixin-sdk.mjs';
import {writeFileSync} from 'node:fs';
import {join} from 'node:path';
serve({mixin:{gateway:{onBegin({input:{body, ...ctx}}){
    writeFileSync(join(process.env.MIXIN_PLUGIN_DATA_DIR,'seen'),JSON.stringify(ctx));
    return {deny:true};
}}}});
"#,
    )
    .unwrap();
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            source.to_str().unwrap(),
            "--grant",
            "gateway.on_begin@1",
            "--json",
        ],
        &[],
    )
    .await;
    let mut provider = ProviderPreset::Custom.create("ctx", "upstream-secret");
    provider.protocol = ProviderProtocol::OpenAiResponses;
    provider.base_url = "http://127.0.0.1:1/v1".into();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["m1".into()];
    provider.cached_models = vec![ProviderModel {
        id: "m1".into(),
        ..Default::default()
    }];
    let stored = StoredGatewayConfig {
        providers: vec![provider],
        ..Default::default()
    };
    let mut config = gateway_config_from(stored.clone());
    // client-auth still requires a key on loopback if the deployment
    // configured one. Exercise anonymous local ingress on its own listener.
    let local = build_test_router_with_config_path(config.clone(), &root.join("config.json"));
    config.gateway_api_keys = ["team", "lab"]
        .into_iter()
        .map(|name| GatewayApiKey {
            id: format!("client-{name}"),
            name: name.into(),
            key: format!("private-{name}"),
            created_at: String::new(),
        })
        .collect();
    let router = build_test_router_with_config_path(config, &root.join("config.json"));
    let event_path = root.join("native-plugins/data/context-hook/seen");
    let mut rows = Vec::new();
    for (path, extra) in [
        (
            "/v1/responses",
            vec![("session-id", "raw-root"), ("thread-id", "raw-root")],
        ),
        (
            "/v1/responses",
            vec![
                ("session-id", "raw-root"),
                ("thread-id", "raw-child"),
                ("x-openai-subagent", "collab_spawn"),
                ("x-codex-parent-thread-id", "raw-root"),
            ],
        ),
        (
            "/v1/responses",
            vec![
                ("session-id", "raw-root"),
                ("thread-id", "raw-leaf"),
                ("x-openai-subagent", "thread_spawn"),
                ("x-codex-parent-thread-id", "raw-child"),
            ],
        ),
        (
            "/v1/responses",
            vec![
                ("session-id", "raw-root"),
                ("thread-id", "raw-child"),
                ("x-openai-subagent", "thread_title"),
            ],
        ),
        (
            "/v1/chat/completions",
            vec![
                ("x-claude-code-session-id", "raw-root"),
                ("x-claude-code-agent-id", "raw-child"),
                ("x-claude-code-parent-agent-id", "raw-root"),
            ],
        ),
        (
            "/v1/responses",
            vec![("session-id", "raw-root"), ("thread-id", "raw-root")],
        ),
        (
            "/v1/responses",
            vec![
                ("x-opencode-session", "raw-root"),
                ("x-opencode-session-id", "raw-leaf"),
                ("x-opencode-parent-session-id", "raw-child"),
            ],
        ),
        ("/v1/responses", vec![("x-forwarded-for", "127.0.0.1")]),
        (
            "/v1/responses",
            vec![("session-id", "raw-root"), ("thread-id", "raw-root")],
        ),
    ] {
        let mut req = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .header("x-codex-mixin-internal-loopback-peer", "1")
            .header("x-client-key", "private-header");
        if rows.len() < 7 {
            let key = if rows.len() == 5 {
                "private-lab"
            } else {
                "private-team"
            };
            req = req.header("authorization", format!("Bearer {key}"));
        }
        if rows.len() != 6 {
            req = req.extension(axum::extract::ConnectInfo(
                "127.0.0.1:8181".parse::<SocketAddr>().unwrap(),
            ));
        }
        for (key, value) in extra {
            req = req.header(key, value);
        }
        let mut body = json!({"model":"m1-ctx","stream":false});
        let messages = json!([
            {"role":"user","content":"<environment_context>\n<cwd>/project</cwd>\n</environment_context>"},
            {"role":"user","content":"the question"},
            {"role":"user","content":"<environment_context>\n<cwd>/next</cwd>\n</environment_context>"}
        ]);
        body[if path == "/v1/responses" {
            "input"
        } else {
            "messages"
        }] = messages;
        let service = if rows.len() < 7 { &router } else { &local };
        let response = service
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "case {}",
            rows.len()
        );
        let row: Value = serde_json::from_slice(&fs::read(&event_path).unwrap()).unwrap();
        assert!(
            !row.to_string().contains("private-") && !row.to_string().contains("raw-"),
            "{row}"
        );
        assert_eq!(row["path"], path);
        assert_eq!(row["query"], "the question");
        assert_eq!(row["cwd"], "/next");
        assert_eq!(row["stream"], false);
        rows.push(row);
    }
    assert_eq!(rows[0]["origin"], "gateway-key");
    assert_eq!(rows[0]["key"], json!({"id":"client-team","name":"team"}));
    assert!(rows[0]["session"].is_string());
    for i in [1, 2, 3, 4, 6] {
        assert_eq!(rows[i]["session"], rows[0]["session"]);
    }
    assert_ne!(rows[5]["session"], rows[0]["session"]);
    assert_eq!(rows[4]["protocol"], "chat");
    assert_eq!(rows[1]["kind"], "subagent");
    assert!(rows[1]["subagent"].is_string());
    assert!(rows[1]["parent_subagent"].is_null());
    assert_eq!(rows[1]["subagent"], rows[2]["parent_subagent"]);
    assert_eq!(rows[4]["subagent"], rows[1]["subagent"]);
    assert_eq!(rows[6]["parent_subagent"], rows[1]["subagent"]);
    assert_eq!(rows[6]["subagent"], rows[2]["subagent"]);
    assert_eq!(rows[3]["kind"], "");
    assert!(rows[3]["subagent"].is_null());
    assert_eq!(rows[7]["origin"], "remote");
    assert_eq!(rows[8]["origin"], "local");
    assert!(rows[8]["key"].is_null());

    // The same explicit thread lineage on two paired devices must be stable
    // within one device but never collide in the plugin's session cache.
    save_stored_config_to_path(&root.join("config.json"), &stored).unwrap();
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let _gateway = common::Gateway(
        common::tokio_cli(root)
            .args([
                "--no-tui",
                "serve",
                "--remote-only",
                "--bind",
                &addr.to_string(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while tokio::net::TcpStream::connect(addr).await.is_err() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        client
            .get(format!("{base}/v1/models"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let mut sessions = Vec::new();
    for name in ["laptop", "desktop"] {
        let invite = run_cli_json(
            root,
            &["remote", "invite", "--name", name, "--url", &base, "--json"],
            &[],
        )
        .await;
        let (_, ticket) = invite["link"].as_str().unwrap().split_once('#').unwrap();
        let grant: Value = client
            .post(format!("{base}/mixin/v1/pair"))
            .bearer_auth(ticket)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        for _ in 0..2 {
            fs::remove_file(&event_path).unwrap();
            let reply = client.post(format!("{base}/mixin/v1/responses"))
                .bearer_auth(grant["key"].as_str().unwrap())
                .json(&json!({"model":"m1-ctx","stream":false,"input":"same question",
                    "client_metadata":{"thread_id":"same-child","parent_thread_id":"same-parent","x-openai-subagent":"thread_spawn"}}))
                .send().await.unwrap();
            assert_eq!(reply.status(), StatusCode::FORBIDDEN);
            let event: Value = serde_json::from_slice(&fs::read(&event_path).unwrap()).unwrap();
            assert_eq!(event["origin"], "remote");
            assert!(event["key"].is_null());
            sessions.push((
                event["session"].as_str().unwrap().to_owned(),
                event["subagent"].as_str().unwrap().to_owned(),
            ));
        }
    }
    assert_eq!(sessions[0], sessions[1]);
    assert_eq!(sessions[2], sessions[3]);
    assert_ne!(sessions[0].0, sessions[2].0);
    assert_ne!(sessions[0].1, sessions[2].1);
}

#[tokio::test]
async fn approved_callbacks_change_model_and_parameters_within_the_authorized_provider() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = root.join("policy");
    fs::create_dir(&source).unwrap();
    let base = ["gateway.on_begin@1", "gateway.on_provider@1"];
    let modifiers = ["gateway.model_map@1", "gateway.request_options@1"];
    fs::write(
        source.join("mixin-plugin.json"),
        json!({
            "schema_version":2,"plugin_api":{"major":1,"min_minor":1,"max_minor":1},
            "id":"policy","name":"Model map","version":"1.0.0","description":"Fixture",
            "requires":base,"optional":modifiers,"kinds":["middleware"],
            "permissions":{"read_body":true,"mutate_body":true},
            "runtime":{"kind":"node_stdio","entry":"index.mjs"}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        source.join("mixin-sdk.mjs"),
        include_str!("../../skills/mixin-plugin-development/assets/hello-mixin-sdk/mixin-sdk.mjs"),
    )
    .unwrap();
    fs::write(
        source.join("index.mjs"),
        r#"
import {serve} from './mixin-sdk.mjs';
serve({mixin:{gateway:{
  onBegin({input:{body},mixin}) {
    const command=body.input;
    if(command==='cross') return mixin.gateway.replace({...body,model:'m2-backup'});
    if(command==='missing') return mixin.gateway.replace({...body,model:'missing-primary'});
    if(command==='parameter') return mixin.gateway.replace({...body,temperature:0.25});
    if(command==='tool') {body.tools[0].name='changed';return {body};}
    if(command==='stream') return {body:{...body,stream:false}};
    if(command==='choice') return {body:{...body,tool_choice:{type:'function',name:'other'}}};
    if(command==='invalid') return {body:{...body,temperature:-1}};
    if(command==='late') return {};
    body.tools[0].parameters.required=[];
    return mixin.gateway.replace({...body,model:'m2-primary',temperature:0.25,top_p:0.9});
  },
  onProvider({input,mixin}) {
    if(input.body.input==='late')return {body:{...input.body,model:'m2-primary'}};
    if(input.model_id!=='m2')throw Error('not remapped');
    return mixin.gateway.replace({...input.body,service_tier:'priority'});
  },
}}});
"#,
    )
    .unwrap();
    let wire = Arc::new(Mutex::new(Vec::new()));
    let captured = wire.clone();
    let addr=spawn_router(Router::new().route("/v1/responses",post(move|Json(body):Json<Value>|{
        let wire=captured.clone();
        async move {
            wire.lock().unwrap().push(body);
            let event=json!({"type":"response.completed","response":{"object":"response","id":"resp_mapped","model":"m2","status":"completed","output":[]}});
            ([("content-type","text/event-stream")],format!("event: response.completed\ndata: {event}\n\n"))
        }
    }))).await;
    let mut stored = StoredGatewayConfig::default();
    for id in ["primary", "backup"] {
        let mut provider = ProviderPreset::Custom.create(id, "fixture");
        provider.protocol = ProviderProtocol::OpenAiResponses;
        provider.base_url = format!("http://{addr}/v1");
        provider.api_path = "/responses".into();
        provider.model_source = ProviderModelSource::Static;
        provider.selected_models = vec!["m1".into(), "m2".into()];
        provider.cached_models = provider
            .selected_models
            .iter()
            .map(|model| ProviderModel {
                id: model.clone(),
                ..Default::default()
            })
            .collect();
        stored.providers.push(provider);
    }
    let path = root.join("config.json");
    save_stored_config_to_path(&path, &stored).unwrap();
    let request = |router: Router, command: &str| {
        let req=Request::builder().method("POST").uri("/v1/responses").header("content-type","application/json")
            .body(Body::from(json!({"model":"m1-primary","input":command,"stream":false,
                "tools":[{"type":"function","name":"read","parameters":{"type":"object","properties":{}}}]
            }).to_string())).unwrap();
        router.oneshot(req)
    };
    for approved in [false, true] {
        let mut args = vec!["plugin", "install", source.to_str().unwrap(), "--json"];
        for grant in base {
            args.extend(["--grant", grant]);
        }
        if approved {
            for grant in modifiers {
                args.extend(["--grant", grant]);
            }
        }
        run_cli_json(root, &args, &[]).await;
        let router = build_test_router_with_config_path(gateway_config_from(stored.clone()), &path);
        let invalid: &[_] = if approved {
            &[
                "cross", "missing", "tool", "stream", "late", "choice", "invalid",
            ]
        } else {
            &["map", "parameter"]
        };
        for command in invalid {
            let response = request(router.clone(), command).await.unwrap();
            assert!(
                response.status().is_client_error(),
                "unexpected status for {command}: {}",
                response.status()
            );
        }
        assert!(wire.lock().unwrap().is_empty());
        if approved {
            let response = request(router, "map").await.unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["model"], "m1-primary");
        }
    }
    let sent = wire.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["model"], "m2");
    assert_eq!(sent[0]["temperature"], 0.25);
    assert_eq!(sent[0]["top_p"], 0.9);
    assert_eq!(sent[0]["service_tier"], "priority");
    assert_eq!(sent[0]["tools"][0]["parameters"]["required"], json!([]));
}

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

#[tokio::test]
async fn route_and_request_lifetime_cover_skip_failover_and_nonstream_completion() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let source = root.join("lifecycle");
    fs::create_dir(&source).unwrap();
    let caps = [
        "gateway.on_begin@1",
        "gateway.on_finish@1",
        "gateway.on_route@1",
        "gateway.on_account@1",
        "gateway.on_attempt@1",
        "gateway.on_event@1",
        "gateway.on_provider@1",
        "gateway.on_headers@1",
        "gateway.on_usage@1",
    ];
    fs::write(source.join("mixin-plugin.json"),json!({
        "id":"lifetime","name":"Lifecycle","description":"E2E","version":"1.0.0",
        "schema_version":2,"plugin_api":{"major":1,"min_minor":1,"max_minor":1},"requires":caps,
        "settings_schema":[{"key":"route_strategy","label":"Strategy","kind":"text","default":"custom"}],
        "kinds":["middleware"],"runtime":{"kind":"node_stdio","entry":"index.mjs"},
        "permissions":{"read_body":true,"mutate_body":true,"fs_data":true}
    }).to_string()).unwrap();
    fs::write(
        source.join("mixin-sdk.mjs"),
        include_str!("../../skills/mixin-plugin-development/assets/hello-mixin-sdk/mixin-sdk.mjs"),
    )
    .unwrap();
    fs::write(source.join("index.mjs"),r#"
import {serve} from './mixin-sdk.mjs';
import {writeFileSync} from 'node:fs';
import {join} from 'node:path';
const observed=[];
serve({strategies:{custom:({mixin,input})=>{
  observed.push(input.request_id);
  if(input.seats.length!==3||!input.seats.every(s=>s.account_ref))throw Error('missing seats');
  return mixin.gateway.order([2,0,1])
}},mixin:{gateway:{
  onBegin({input}) {
    if(JSON.stringify(input).includes('client-secret'))throw Error('leaked');
    return {body:{...input.body,instructions:'once'},state:{id:input.request_id}};
  },
  onUsage({input}){
    if(input.provider_id==='second')writeFileSync(join(process.env.MIXIN_PLUGIN_DATA_DIR,'usage'),JSON.stringify(input));
    return {};
  },
  onAccount({input}){observed.push(input.request_id);if(!input.account_ref)throw Error('missing ref');return {skip:input.provider_id==='third',state:{...input.state,selected:input.provider_id}}},
  onProvider({input}){
    if(!input.origin.startsWith('http://127.0.0.1:')||input.state.id!==input.request_id||input.state.selected!==input.provider_id||input.body.instructions!=='once')throw Error('context');
    return {body:{...input.body,instructions:'once-'+input.provider_id}};
  },
  onHeaders({input}){return {headers:{'x-mixin-test':input.provider_id}}},
  onEvent({input}){observed.push(input.request_id);return {state:{...input.state,events:(input.state.events??0)+1}}},
  onAttempt({input,mixin}){observed.push(input.request_id);return input.reported_model==='bad'?mixin.gateway.failover():mixin.gateway.accept()},
  onFinish({input}){writeFileSync(join(process.env.MIXIN_PLUGIN_DATA_DIR,'result'),JSON.stringify({
    ok:input.success && input.state.events>0 && input.state.selected==='second',paired:input.state.id===input.request_id && observed.length>=7 && observed.every(x=>x===input.request_id),reply:input.response?.status
  }));return {}}
}}});
"#).unwrap();
    let mut args = vec!["plugin", "install", source.to_str().unwrap(), "--json"];
    for cap in caps {
        args.extend(["--grant", cap]);
    }
    run_cli_json(root, &args, &[]).await;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut providers = Vec::new();
    for id in ["first", "second", "third"] {
        let seen = calls.clone();
        let addr=spawn_router(Router::new().route("/v1/responses",post(move |headers:HeaderMap, Json(body):Json<Value>|{
            let seen=seen.clone();
            async move{
                assert_eq!(headers["x-mixin-test"],id);
                seen.lock().unwrap().push((id,body["instructions"].clone()));
                let model=if id=="first"{"bad"}else{"good"};
                let event=json!({"type":"response.completed","response":{"object":"response","id":"resp_fixture","model":model,"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":id}]}]}});
                ([("content-type","text/event-stream")],format!("event: response.completed\ndata: {event}\n\n"))
            }
        }))).await;
        let mut provider = ProviderPreset::Custom.create(id, "dummy");
        provider.protocol = ProviderProtocol::OpenAiResponses;
        provider.base_url = format!("http://{addr}/v1");
        provider.api_path = "/responses".into();
        provider.model_source = ProviderModelSource::Static;
        provider.selected_models = vec!["m1".into()];
        provider.cached_models = vec![ProviderModel {
            id: "m1".into(),
            ..Default::default()
        }];
        providers.push(provider);
    }
    let config = root.join("config.json");
    let stored = StoredGatewayConfig {
        providers,
        failover_routes: vec![FailoverRoute {
            id: None,
            source: "m1-first".into(),
            fallbacks: vec!["m1-second".into(), "m1-third".into()],
        }],
        ..Default::default()
    };
    save_stored_config_to_path(&config, &stored).unwrap();
    let router = build_test_router_with_config_path(gateway_config_from(stored), &config);
    let answer = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("x-secret", "client-secret")
                .body(Body::from(
                    json!({"model":"m1-first","input":"hello","stream":false}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = answer.status();
    let body = answer.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let response: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response["output"][0]["content"][0]["text"], "second");
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            ("first", json!("once-first")),
            ("second", json!("once-second"))
        ]
    );
    let report = root.join("native-plugins/data/lifetime/result");
    let usage = root.join("native-plugins/data/lifetime/usage");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(result) = fs::read(&report)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                && let Some(row) = fs::read(&usage)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            {
                assert_eq!(row["model_id"], "m1");
                for field in ["request_id", "session", "error", "body", "headers"] {
                    assert!(row.get(field).is_none(), "{row}");
                }
                assert!(!row.to_string().contains("client-secret"));
                assert_eq!(result, json!({"ok":true,"paired":true,"reply":"completed"}));
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
}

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
        let message = parsed["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(expected_message), "{prompt}: {body}");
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
