use super::*;
use std::{fs, process::Stdio};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const SIDECAR: &str = r#"
import readline from "node:readline";
import {appendFileSync} from "node:fs";
import {join} from "node:path";
const [plugin, local] = __FIXTURE_PLUGIN__;
const exposed = ["tool.list", "tool.call", "search.list", "search.query", "search.read"];
let held;
let cancelled = false;
const httpHolds=new Map();
const mark=entry=>appendFileSync(join(process.env.MIXIN_PLUGIN_DATA_DIR,"http-holds"),entry+"\n");
const inputSchema = {
  type:"object", properties:{ value:{ type:"string", default:"default" } }, additionalProperties:false,
};
for await (const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p}=JSON.parse(line);
  let result;
  switch (method) {
    case "plugin.handshake":
      result={api:p.api,accepted:p.offered,supports_cancel:true,
        implemented_methods:exposed.filter(name=>p.offered.includes(name+"@1"))}; break;
    case "plugin.cancelled":
      if (p.call_id === held) cancelled = true;
      if (httpHolds.has(p.call_id)) {
        mark(`cancelled:${httpHolds.get(p.call_id)}`);
        httpHolds.delete(p.call_id);
      }
      continue;
    case "tool.list":
      if (p.credentials) throw Error("discovery received credentials");
      result={tools:[{name:local,description:"A fixture tool",inputSchema}]}; break;
    case "tool.call":
      if (p.input.name !== local) throw Error("wrong tool");
      if (p.input.arguments.value === "hold") {
        held = p.call_id;
        continue;
      }
      if (p.input.arguments.value?.startsWith?.("hold:")) {
        const name=p.input.arguments.value.slice(5);
        httpHolds.set(p.call_id,name);
        mark(`started:${name}`);
        continue;
      }
      if (p.input.arguments.value === "inspect") {
        result={content:[{type:"text",text:cancelled?"cancelled":held?"waiting":"starting"}]}; break;
      }
      if (typeof p.input.arguments.value !== "string" && p.input.arguments.value !== undefined) {
        result={isError:true,content:[{type:"text",text:"value must be a string"}]}; break;
      }
      result={content:[
        {type:"text",text:[plugin,p.input.context.agent,p.input.arguments.value ?? "default"].join("|")},
        {type:"image",data:"AA==",mimeType:"image/png"},
      ]}; break;
    case "search.list":
      if (p.credentials) throw Error("discovery received credentials");
      result={searches:[{id:"fixture",name:"Fixture Search",reads:true}]}; break;
    case "search.query":
      if (p.input.id !== "fixture" || p.input.count !== 1) throw Error("incorrect search dispatch");
      if (p.input.query === "hold-web") {
        held = p.call_id;
        continue;
      }
      if (p.input.query === "inspect-web") {
        result={results:[{title:cancelled?"cancelled":held?"waiting":"starting",url:"https://example.com/",text:"status"}]};
        break;
      }
      if (plugin === "web-unavailable") throw Error("unavailable");
      if (plugin === "web-empty") { result={results:[]}; break; }
      result={results:[{title:p.input.query,url:"https://example.com/",text:p.input.context.agent}]}; break;
    case "search.read":
      if (p.input.id !== "fixture") throw Error("incorrect reader dispatch");
      if (plugin === "web-unavailable") throw Error("unavailable");
      if (plugin === "web-empty") { result={url:p.input.url,text:""}; break; }
      result={title:"Fixture Page",url:p.input.url,text:"Offline fixture"}; break;
    default: throw Error("unexpected method");
  }
  console.log(JSON.stringify({jsonrpc:"2.0",id,result}));
}
"#;

async fn install(root: &Path, id: &str, local: &str, grants: &[&str]) -> Value {
    let source = root.join(format!("source-{id}"));
    fs::create_dir(&source).unwrap();
    let manifest = json!({
        "schema_version":2,
        "plugin_api":{"major":1,"min_minor":1,"max_minor":1},
        "id":id,
        "name":"Plugin tools E2E",
        "description":"Offline sidecar fixture",
        "version":"1.0.0",
        "kinds":["tools"],
        "runtime":{"kind":"node_stdio","entry":"sidecar.mjs"},
        "optional":["tool.list@1","tool.call@1","search.list@1","search.query@1","search.read@1"]
    });
    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(
        source.join("sidecar.mjs"),
        SIDECAR.replace("__FIXTURE_PLUGIN__", &json!([id, local]).to_string()),
    )
    .unwrap();
    let mut args = vec!["plugin", "install", source.to_str().unwrap(), "--json"];
    for grant in grants {
        args.extend(["--grant", grant]);
    }
    run_cli_json(root, &args, &[]).await
}

async fn send_rpc(
    input: &mut tokio::process::ChildStdin,
    output: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    id: usize,
    method: &str,
    params: Value,
) -> Value {
    let mut line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string();
    line.push('\n');
    input.write_all(line.as_bytes()).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(20), output.next_line())
        .await
        .expect("MCP response before deadline")
        .unwrap()
        .expect("MCP process closed stdout");
    let response: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(response["id"], id);
    response
}

#[tokio::test]
async fn plugin_tools_stdio_routes_granted_tools_and_search_across_plugins() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    install(root, "a", "_b", &["tool.list@1", "tool.call@1"]).await;
    install(
        root,
        "a_",
        "b",
        &[
            "tool.list@1",
            "tool.call@1",
            "search.list@1",
            "search.query@1",
        ],
    )
    .await;
    install(
        root,
        "reader",
        "ignored",
        &["search.list@1", "search.read@1"],
    )
    .await;
    install(root, "partial", "ignored", &["tool.list@1"]).await;
    let list = run_cli_json(root, &["plugin", "tools", "list"], &[]).await;
    let names: Vec<_> = list["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "tool_1_a__b",
            "tool_2_a__b",
            "search_2_a__fixture",
            "read_6_reader_fixture"
        ]
    );

    let mut child = common::tokio_cli(root)
        .args([
            "--no-tui",
            "plugin",
            "tools",
            "mcp",
            "--agent",
            "cli-fixture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let hello = send_rpc(&mut input, &mut output, 1, "initialize", json!({
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}
    })).await;
    assert_eq!(hello["result"]["protocolVersion"], "2025-06-18");
    input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    let catalog = send_rpc(&mut input, &mut output, 2, "tools/list", json!({})).await;
    assert_eq!(catalog["result"], list);
    let first = send_rpc(
        &mut input,
        &mut output,
        3,
        "tools/call",
        json!({"name":"tool_1_a__b"}),
    )
    .await;
    assert_eq!(
        first["result"]["content"][0]["text"],
        "a|cli-fixture|default"
    );
    assert_eq!(first["result"]["content"][1]["mimeType"], "image/png");
    let second = send_rpc(
        &mut input,
        &mut output,
        4,
        "tools/call",
        json!({
            "name":"tool_2_a__b","arguments":{"value":"second"}
        }),
    )
    .await;
    assert_eq!(
        second["result"]["content"][0]["text"],
        "a_|cli-fixture|second"
    );
    let invalid = send_rpc(
        &mut input,
        &mut output,
        5,
        "tools/call",
        json!({
            "name":"tool_2_a__b","arguments":{"value":42}
        }),
    )
    .await;
    assert_eq!(invalid["result"]["isError"], true);
    let search = send_rpc(
        &mut input,
        &mut output,
        6,
        "tools/call",
        json!({
            "name":"search_2_a__fixture","arguments":{"query":"from fixture","count":1}
        }),
    )
    .await;
    assert_eq!(
        search["result"]["structuredContent"]["results"][0]["title"],
        "from fixture"
    );
    let read = send_rpc(
        &mut input,
        &mut output,
        7,
        "tools/call",
        json!({
            "name":"read_6_reader_fixture","arguments":{"url":"https://8.8.8.8/page"}
        }),
    )
    .await;
    assert_eq!(
        read["result"]["structuredContent"]["text"],
        "Offline fixture"
    );
    let private = send_rpc(
        &mut input,
        &mut output,
        8,
        "tools/call",
        json!({
            "name":"read_6_reader_fixture","arguments":{"url":"http://127.0.0.1/secret"}
        }),
    )
    .await;
    assert_eq!(private["result"]["isError"], true);

    input.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":20,\"method\":\"tools/call\",\"params\":{\"name\":\"tool_1_a__b\",\"arguments\":{\"value\":\"hold\"}}}\n").await.unwrap();
    let inspect = json!({"name":"tool_1_a__b","arguments":{"value":"inspect"}});
    for id in 21..31 {
        let response = send_rpc(&mut input, &mut output, id, "tools/call", inspect.clone()).await;
        if response["result"]["content"][0]["text"] == "waiting" {
            break;
        }
        assert!(id < 30, "the sidecar did not receive the held tool call");
    }
    input.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":20}}\n").await.unwrap();
    for id in 31..41 {
        let response = send_rpc(&mut input, &mut output, id, "tools/call", inspect.clone()).await;
        if response["result"]["content"][0]["text"] == "cancelled" {
            break;
        }
        assert!(
            id < 40,
            "the sidecar did not receive cancellation for the held tool call"
        );
    }

    run_cli_json(root, &["plugin", "disable", "a_", "--json"], &[]).await;
    let revoked = send_rpc(
        &mut input,
        &mut output,
        9,
        "tools/call",
        json!({"name":"tool_2_a__b"}),
    )
    .await;
    assert_eq!(revoked["error"]["code"], -32602);
    let allowlisted = run_cli_json(root, &["plugin", "tools", "list", "--plugin", "a"], &[]).await;
    assert_eq!(allowlisted["tools"].as_array().unwrap().len(), 1);
    drop(input);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn plugin_tools_http_requires_opt_in_and_authenticates_the_transport() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    install(root, "http-local", "echo", &["tool.list@1", "tool.call@1"]).await;
    install(
        root,
        "http-key",
        "echo",
        &[
            "tool.list@1",
            "tool.call@1",
            "search.list@1",
            "search.query@1",
        ],
    )
    .await;
    let mut config = gateway_config_from(StoredGatewayConfig::default());
    config.gateway_api_key = Some("test-only-http-gateway-key".to_owned());
    let app = build_test_router_with_config_path(config, &root.join("config.json"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let loopback = listener.local_addr().unwrap();
    let server_app = app.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            server_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let key = "test-only-http-gateway-key";
    let url = format!("http://{loopback}/mcp/mixin/tools");
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    let initialize = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}
    }});

    let response = client
        .post(&url)
        .bearer_auth(key)
        .json(&list)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["result"]["tools"],
        json!([])
    );
    run_cli_json(
        root,
        &["plugin", "tools", "http-access", "http-local", "loopback"],
        &[],
    )
    .await;
    run_cli_json(
        root,
        &[
            "plugin",
            "tools",
            "http-access",
            "http-key",
            "gateway-key",
            "--daily-calls",
            "1",
        ],
        &[],
    )
    .await;
    let response = client
        .post(&url)
        .bearer_auth(key)
        .json(&initialize)
        .send()
        .await
        .unwrap();
    let handshake = response.json::<Value>().await.unwrap();
    assert_eq!(handshake["result"]["protocolVersion"], "2025-06-18");
    let response = client
        .post(&url)
        .bearer_auth(key)
        .header("mcp-protocol-version", "2025-06-18")
        .json(&list)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let response = client
        .post(format!("{url}/http-local"))
        .bearer_auth(key)
        .json(
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":"tool_10_http-local_echo","arguments":{"value":"real HTTP"}
            }}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.json::<Value>().await.unwrap()["result"]["content"][0]["text"],
        "http-local|gateway|real HTTP"
    );
    let response = client
        .post(format!("http://{loopback}/mcp/mixin/search/http-key"))
        .bearer_auth(key)
        .json(&list)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.json::<Value>().await.unwrap()["result"]["tools"][0]["name"],
        "search_8_http-key_fixture"
    );
    let response = client
        .post(&url)
        .bearer_auth(key)
        .header("Origin", "https://browser.example")
        .json(&list)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = client
        .post(&url)
        .header("host", "rebinding.example")
        .json(&list)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = client
        .post(&url)
        .bearer_auth(key)
        .header("mcp-protocol-version", "2099-01-01")
        .json(&list)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = client.get(&url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);

    let remote = |token: Option<&str>, payload: &Value| {
        let mut request = Request::builder()
            .method("POST")
            .uri("/mcp/mixin/tools")
            .header("host", "gateway.example")
            .header("content-type", "application/json")
            .header("x-codex-mixin-internal-loopback-peer", "1")
            .extension(axum::extract::ConnectInfo(
                "192.168.12.34:9999".parse::<SocketAddr>().unwrap(),
            ));
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        request.body(Body::from(payload.to_string())).unwrap()
    };
    let rejected = app.clone().oneshot(remote(None, &list)).await.unwrap();
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
    let authorized = app.clone().oneshot(remote(Some(key), &list)).await.unwrap();
    assert_eq!(authorized.status(), StatusCode::OK);
    let body = authorized.into_body().collect().await.unwrap().to_bytes();
    let catalog: Value = serde_json::from_slice(&body).unwrap();
    let names: Vec<_> = catalog["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["tool_8_http-key_echo", "search_8_http-key_fixture"]);

    let search_call = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
        "name":"search_8_http-key_fixture","arguments":{"query":"fixture","count":1}
    }});
    let result = app
        .clone()
        .oneshot(remote(Some(key), &search_call))
        .await
        .unwrap();
    let body = result.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["result"]["structuredContent"]["results"]
            [0]["title"],
        "fixture"
    );
    let over_budget = app
        .clone()
        .oneshot(remote(Some(key), &search_call))
        .await
        .unwrap();
    let body = over_budget.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["result"]["isError"],
        true
    );

    run_cli_json(
        root,
        &["plugin", "tools", "http-access", "http-key", "off"],
        &[],
    )
    .await;
    let revoked = app.oneshot(remote(Some(key), &json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"tool_8_http-key_echo"}
    }))).await.unwrap();
    let body = revoked.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
        -32602
    );
    server.abort();
}

#[tokio::test]
async fn plugin_tools_http_cancellation_is_session_scoped_and_releases_capacity() {
    use codex_mixin::gateway_access::GatewayApiKey;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let plugin = "http-hold";
    install(root, plugin, "echo", &["tool.list@1", "tool.call@1"]).await;
    run_cli_json(
        root,
        &["plugin", "tools", "http-access", plugin, "gateway-key"],
        &[],
    )
    .await;
    let mut config = gateway_config_from(StoredGatewayConfig::default());
    config.request_timeout = Duration::from_secs(8);
    config.gateway_api_keys = ["fixture-client-a", "fixture-client-b"]
        .into_iter()
        .map(|key| GatewayApiKey {
            id: key.into(),
            name: "same display name".into(),
            key: key.into(),
            created_at: String::new(),
        })
        .collect();
    let app = build_test_router_with_config_path(config, &root.join("config.json"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp/mixin/tools", listener.local_addr().unwrap());
    let server = tokio::spawn(
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let post = |key: &str, session: Option<&str>, payload: Value| {
        let mut request = client.post(&url).bearer_auth(key).json(&payload);
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        request
    };
    let a = "fixture-client-a";
    let b = "fixture-client-b";
    let initialize = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}
    }});
    let session = |response: reqwest::Response| {
        assert_eq!(response.status(), StatusCode::OK);
        response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned()
    };
    let session_a = session(post(a, None, initialize.clone()).send().await.unwrap());
    let another_session_a = session(post(a, None, initialize.clone()).send().await.unwrap());
    let session_b = session(post(b, None, initialize).send().await.unwrap());
    assert_ne!(session_a, another_session_a);
    assert_ne!(session_a, session_b);
    let hold = |id: usize, name: &str| {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
            "name":"tool_9_http-hold_echo","arguments":{"value":format!("hold:{name}")}
        }})
    };
    let cancel = |id: usize| json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}});
    let held_b = tokio::spawn(post(b, Some(&session_b), hold(1, "b")).send());
    let mut held = BTreeMap::new();
    for id in 1..=15 {
        held.insert(
            id,
            tokio::spawn(post(a, Some(&session_a), hold(id, &format!("a-{id}"))).send()),
        );
    }
    let events = root.join("native-plugins/data/http-hold/http-holds");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if fs::read_to_string(&events)
                .unwrap_or_default()
                .lines()
                .count()
                == 16
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the sidecar received all 16 held requests");
    let list = json!({"jsonrpc":"2.0","id":99,"method":"tools/list"});
    let status = |response: reqwest::Response| response.status();
    assert_eq!(
        status(
            post(b, Some(&session_b), list.clone())
                .send()
                .await
                .unwrap()
        ),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        status(post(b, Some(&session_a), cancel(1)).send().await.unwrap()),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        status(post(b, None, cancel(1)).send().await.unwrap()),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        status(
            post(a, Some(&another_session_a), cancel(1))
                .send()
                .await
                .unwrap()
        ),
        StatusCode::ACCEPTED
    );
    assert!(!held[&1].is_finished());
    assert_eq!(
        status(
            client
                .post(format!("{url}/{plugin}"))
                .bearer_auth(a)
                .header("mcp-session-id", &session_a)
                .json(&cancel(1))
                .send()
                .await
                .unwrap()
        ),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        status(post(a, Some(&session_a), cancel(1)).send().await.unwrap()),
        StatusCode::ACCEPTED
    );
    let first = tokio::time::timeout(Duration::from_secs(2), held.remove(&1).unwrap())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        first.json::<Value>().await.unwrap()["error"]["code"],
        -32800
    );
    assert!(
        !held_b.is_finished(),
        "A's cancellation must not cancel B's request with the same id"
    );
    // Cleanup must finish before the cancelled request's response becomes
    // visible. A client may immediately reuse its numeric request id.
    let reused = post(
        a,
        Some(&session_a),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(reused["id"], 1);
    assert!(reused["result"]["tools"].is_array(), "{reused}");
    assert_eq!(
        status(
            post(b, Some(&session_b), list.clone())
                .send()
                .await
                .unwrap()
        ),
        StatusCode::OK
    );

    assert_eq!(
        status(post(b, Some(&session_b), cancel(1)).send().await.unwrap()),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        held_b
            .await
            .unwrap()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["error"]["code"],
        -32800
    );
    let deadline = held.remove(&15).unwrap();
    for (id, waiting) in held {
        assert_eq!(
            status(post(a, Some(&session_a), cancel(id)).send().await.unwrap()),
            StatusCode::ACCEPTED
        );
        assert_eq!(
            waiting
                .await
                .unwrap()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()["error"]["code"],
            -32800
        );
    }
    assert_eq!(
        deadline.await.unwrap().unwrap().status(),
        StatusCode::REQUEST_TIMEOUT
    );
    assert_eq!(
        status(post(a, Some(&session_a), list).send().await.unwrap()),
        StatusCode::OK
    );
    let events = fs::read_to_string(events).unwrap();
    assert!(events.lines().any(|line| line == "cancelled:a-1"));
    assert!(events.lines().any(|line| line == "cancelled:b"));
    assert!(events.lines().any(|line| line == "cancelled:a-15"));
    server.abort();
}

#[tokio::test]
async fn plugin_tools_search_refreshes_only_the_granted_active_account() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let upstream = "http://127.0.0.1:9";
    let manifest = json!({
        "schema_version":2,"plugin_api":{"major":1,"min_minor":1,"max_minor":1},
        "id":"search-account","name":"Search account","description":"Offline account fixture","version":"1.0.0",
        "kinds":["provider","tools"],"runtime":{"kind":"node_stdio","entry":"sidecar.mjs"},
        "capabilities":{"provider":{"provider_id":"search-account","display_name":"Offline",
            "protocol":"openai_chat","base_url":upstream,"credential_purpose":"session"}},
        "settings_schema":[
            {"key":"session","label":"Session","kind":"secret"},
            {"key":"api_key","label":"Read key","kind":"secret"}
        ],
        "permissions":{"secrets":"own_namespace","upstream_origins":[upstream],
            "credentials":{"search.query":["session"],"search.read":["api_key"],"auth.refresh":["session"]}},
        "requires":["provider.http@1","search.list@1","search.query@1","search.read@1","auth.refresh@1"]
    });
    let fixture = r#"
import readline from "node:readline";
for await (const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p} = JSON.parse(line);
  let result;
  switch (method) {
    case "plugin.handshake": result={api:p.api,accepted:p.offered,implemented_methods:[
      "provider.prepare_request","provider.list_models","provider.fetch_quota","auth.refresh",
      "search.list","search.query","search.read"
    ]}; break;
    case "provider.list_models": result={models:[{id:"fixture"}]}; break;
    case "search.list": result={searches:[{id:"bound",name:"Bound",reads:true}]}; break;
    case "auth.refresh":
      if (Object.keys(p.credentials).join(",") !== "session" || p.credentials.session !== "expired-fixture") {
        throw Error("refresh credentials not scoped")
      }
      result={credential_update:{key:"session",expected_revision:p.input.credential_revision,
        value:"renewed-fixture",expires_at_ms:Date.now()+3600000}}; break;
    case "search.query":
      if (Object.keys(p.credentials).join(",") !== "session" || p.auth_key !== "session"
          || p.credentials.session !== "renewed-fixture") throw Error("query received wrong account");
      result={results:[{url:"https://example.com",text:"renewed query completed"}]}; break;
    case "search.read":
      if (Object.keys(p.credentials).join(",") !== "api_key" || p.auth_key !== undefined
          || p.credentials.api_key !== "read-fixture") throw Error("reader received account");
      result={url:p.input.url,text:"reader used scoped key"}; break;
    default: result={};
  }
  console.log(JSON.stringify({jsonrpc:"2.0",id,result}));
}
"#;
    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(source.join("sidecar.mjs"), fixture).unwrap();
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            source.to_str().unwrap(),
            "--json",
            "--grant",
            "provider.http@1",
            "--grant",
            "search.list@1",
            "--grant",
            "search.query@1",
            "--grant",
            "search.read@1",
            "--grant",
            "auth.refresh@1",
            "--grant-origin",
            upstream,
            "--grant-credential",
            "search.query:session",
            "--grant-credential",
            "search.read:api_key",
            "--grant-credential",
            "auth.refresh:session",
        ],
        &[],
    )
    .await;
    use codex_mixin::plugin_host::store;
    let plugin_root = root.join("native-plugins");
    let plugin = store::load_plugin(&plugin_root, "search-account").unwrap();
    store::update_plugin_secrets(&plugin_root, "search-account", |values| {
        values.insert("api_key".into(), "read-fixture".into());
        true
    })
    .unwrap();
    let old = store::credential_snapshot(&plugin_root, "search-account", "session").unwrap();
    let now = store::now_ms();
    store::commit_credential(
        &plugin_root,
        &plugin,
        "session",
        "auth.refresh",
        &old,
        json!({"credential_update":{"key":"session","value":"expired-fixture",
            "expected_revision":old.revision,"expires_at_ms":now+15000}}),
        now + 60000,
    )
    .unwrap();

    let read = run_cli_json(
        root,
        &[
            "plugin",
            "tools",
            "call",
            "read_14_search-account_bound",
            "--arguments-json",
            r#"{"url":"https://8.8.8.8/fixture"}"#,
        ],
        &[],
    )
    .await;
    assert_eq!(read["structuredContent"]["text"], "reader used scoped key");
    let search = run_cli_json(
        root,
        &[
            "plugin",
            "tools",
            "call",
            "search_14_search-account_bound",
            "--arguments-json",
            r#"{"query":"test"}"#,
        ],
        &[],
    )
    .await;
    assert_eq!(
        search["structuredContent"]["results"][0]["text"],
        "renewed query completed"
    );
    let updated = store::credential_snapshot(&plugin_root, "search-account", "session").unwrap();
    assert!(updated.expires_at_ms.unwrap() > now + 60000);
}

#[tokio::test]
async fn plugin_tools_system_web_search_and_fetch_honor_order_and_revocation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let grants = ["search.list@1", "search.query@1", "search.read@1"];
    for plugin in ["web-unavailable", "web-empty", "web-good", "web-unused"] {
        install(root, plugin, "irrelevant", &grants).await;
        run_cli_json(
            root,
            &["plugin", "tools", "http-access", plugin, "gateway-key"],
            &[],
        )
        .await;
    }
    let mut config = gateway_config_from(StoredGatewayConfig::default());
    let key = "fixture-web-system-key";
    config.gateway_api_key = Some(key.to_owned());
    let app = build_test_router_with_config_path(config, &root.join("config.json"));
    let query = |id: usize, method: &str, params: Value| {
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp/mixin/web-search")
                .header("host", "gateway.fixture")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {key}"))
                .body(Body::from(
                    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string(),
                ))
                .unwrap(),
        )
    };
    let read_json = |response: Response| async move {
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };

    let empty = read_json(query(1, "tools/list", json!({})).await.unwrap()).await;
    assert_eq!(empty["result"]["tools"], json!([]));
    let routes = run_cli_json(
        root,
        &[
            "plugin",
            "tools",
            "web-routes",
            "--search",
            "web-unavailable:fixture",
            "--search",
            "web-empty:fixture",
            "--search",
            "web-good:fixture",
            "--reader",
            "web-unavailable:fixture",
            "--reader",
            "web-empty:fixture",
            "--reader",
            "web-good:fixture",
        ],
        &[],
    )
    .await;
    assert_eq!(routes["search"][2], "web-good:fixture");
    let list = read_json(query(2, "tools/list", json!({})).await.unwrap()).await;
    assert_eq!(list["result"]["tools"][0]["name"], "web_search");
    assert_eq!(list["result"]["tools"][1]["name"], "web_fetch");

    let search_args = json!({"name":"web_search","arguments":{"query":"fixture","count":1}});
    let hits = read_json(query(3, "tools/call", search_args.clone()).await.unwrap()).await;
    assert_eq!(
        hits["result"]["structuredContent"]["vendor"],
        "web-good:fixture"
    );
    assert_eq!(
        hits["result"]["structuredContent"]["results"][0]["title"],
        "fixture"
    );
    let fetch_args = json!({"name":"web_fetch","arguments":{"url":"https://8.8.8.8/page"}});
    let page = read_json(query(4, "tools/call", fetch_args.clone()).await.unwrap()).await;
    assert_eq!(
        page["result"]["structuredContent"]["vendor"],
        "web-good:fixture"
    );
    assert_eq!(
        page["result"]["structuredContent"]["text"],
        "Offline fixture"
    );

    let local = run_cli_json(
        root,
        &[
            "plugin",
            "tools",
            "call",
            "web_search",
            "--system-web",
            "--agent",
            "fixture",
            "--arguments-json",
            r#"{"query":"native CLI","count":1}"#,
        ],
        &[],
    )
    .await;
    assert_eq!(local["structuredContent"]["vendor"], "web-good:fixture");
    let private = read_json(
        query(
            5,
            "tools/call",
            json!({
                "name":"web_fetch","arguments":{"url":"http://127.0.0.1/admin"}
            }),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(private["result"]["isError"], true);

    run_cli_json(
        root,
        &["plugin", "tools", "http-access", "web-good", "off"],
        &[],
    )
    .await;
    let after = read_json(query(6, "tools/call", search_args).await.unwrap()).await;
    assert_eq!(after["result"]["structuredContent"]["results"], json!([]));
    let failed = read_json(query(7, "tools/call", fetch_args.clone()).await.unwrap()).await;
    assert_eq!(failed["result"]["isError"], true);

    run_cli_json(root, &["plugin", "tools", "web-routes", "--clear"], &[]).await;
    let after_clear = read_json(query(8, "tools/call", fetch_args).await.unwrap()).await;
    assert_eq!(after_clear["error"]["code"], -32602);
    let empty = read_json(query(9, "tools/list", json!({})).await.unwrap()).await;
    assert_eq!(empty["result"]["tools"], json!([]));
}

#[tokio::test]
async fn plugin_tools_responses_runs_explicit_web_tools_and_replays_the_results() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let grants = ["search.list@1", "search.query@1", "search.read@1"];
    for plugin in ["web-empty", "web-good"] {
        install(root, plugin, "unused", &grants).await;
        run_cli_json(
            root,
            &["plugin", "tools", "http-access", plugin, "gateway-key"],
            &[],
        )
        .await;
    }
    run_cli_json(
        root,
        &[
            "plugin",
            "tools",
            "web-routes",
            "--search",
            "web-empty:fixture",
            "--search",
            "web-good:fixture",
            "--reader",
            "web-good:fixture",
        ],
        &[],
    )
    .await;

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent = Arc::clone(&seen);
    let upstream = spawn_router(Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let sent = Arc::clone(&sent);
            async move {
                sent.lock().unwrap().push(body.clone());
                let messages = body["messages"].as_array().unwrap();
                let text = messages
                    .iter()
                    .find(|m| m["role"] == "user")
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or_default();
                let emit = |delta, reason| {
                    format!(
                        "data: {}\n\n",
                        json!({
                            "id":"chat-fixture","object":"chat.completion.chunk","model":"m1",
                            "choices":[{"index":0,"delta":delta,"finish_reason":reason}]
                        })
                    )
                };
                let mut sse = String::new();
                if messages.iter().any(|m| m["role"] == "tool") {
                    let result = messages.iter().find(|m| m["role"] == "tool").unwrap();
                    let content: Value =
                        serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
                    assert_eq!(content["vendor"], "web-good:fixture");
                    let answer = if text.contains("fetch") {
                        "page replayed"
                    } else {
                        "results replayed"
                    };
                    sse.push_str(&emit(
                        json!({"role":"assistant","content":answer}),
                        Value::Null,
                    ));
                    sse.push_str(&emit(json!({}), json!("stop")));
                } else {
                    let fetch = text.contains("fetch");
                    let name = if fetch {
                        "mixin_web_fetch"
                    } else {
                        "mixin_web_search"
                    };
                    let arguments = if fetch {
                        r#"{"url":"https://8.8.8.8/page"}"#.to_owned()
                    } else {
                        let query = if text.contains("hold") {
                            "hold-web"
                        } else {
                            "fixture"
                        };
                        json!({"query":query,"count":1}).to_string()
                    };
                    let calls = if text.contains("overbudget") { 5 } else { 1 };
                    for index in 0..calls {
                        let (first, second) = arguments.split_at(12);
                        sse.push_str(&emit(
                            json!({"role":"assistant","tool_calls":[{
                                "index":index,"type":"function","id":format!("call_{index}"),
                                "function":{"name":name,"arguments":first}
                            }]}),
                            Value::Null,
                        ));
                        sse.push_str(&emit(
                            json!({"tool_calls":[{
                                "index":index,"function":{"arguments":second}
                            }]}),
                            Value::Null,
                        ));
                    }
                    sse.push_str(&emit(json!({}), json!("tool_calls")));
                }
                sse.push_str("data: [DONE]\n\n");
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    sse,
                )
            }
        }),
    ))
    .await;
    let mut provider = ProviderPreset::Custom.create("test-upstream", "fixture-key");
    provider.protocol = ProviderProtocol::OpenAiChat;
    provider.base_url = format!("http://{upstream}/v1");
    provider.api_path = "/chat/completions".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["m1".into()];
    provider.cached_models = vec![ProviderModel {
        id: "m1".into(),
        ..Default::default()
    }];
    let mut config = gateway_config_from(StoredGatewayConfig {
        providers: vec![provider],
        ..Default::default()
    });
    let key = "fixture-model-web-key";
    config.gateway_api_key = Some(key.to_owned());
    let app = build_test_router_with_config_path(config, &root.join("config.json"));
    let call = |text, tool, auth| {
        let mut request = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("content-type", "application/json")
            .header("host", "gateway.fixture");
        if auth {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        app.clone().oneshot(request.body(Body::from(json!({
            "model":"m1-test-upstream","stream":true,"input":text,"tools":[{"type":tool}]
        }).to_string())).unwrap())
    };
    let unauth = call("search please", "mixin_web_search", false)
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    for (text, tool, answer) in [
        ("search please", "mixin_web_search", "results replayed"),
        ("fetch please", "mixin_web_fetch", "page replayed"),
    ] {
        let response = call(text, tool, true).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let wire = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(wire.contains(answer), "{wire}");
        assert!(!wire.contains(tool), "{wire}");
        assert_eq!(wire.matches("event: response.created").count(), 1, "{wire}");
        assert_eq!(
            wire.matches("event: response.completed").count(),
            1,
            "{wire}"
        );
    }
    let over = call("overbudget", "mixin_web_search", true).await.unwrap();
    let bytes = over.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&bytes).contains("system web call limit"));
    let hosted = call("ordinary hosted request", "web_search", true)
        .await
        .unwrap();
    let bytes = hosted.into_body().collect().await.unwrap().to_bytes();
    let wire = String::from_utf8_lossy(&bytes);
    // A coincidentally named upstream function call does not opt this request in.
    assert!(
        wire.contains("mixin_web_search") && !wire.contains("results replayed"),
        "{wire}"
    );

    // Drive the model stream while its sidecar search waits, then drop it as a
    // disconnected Responses client would. The same sidecar exposes its abort observation.
    run_cli_json(
        root,
        &[
            "plugin",
            "tools",
            "web-routes",
            "--search",
            "web-good:fixture",
        ],
        &[],
    )
    .await;
    let response = call("hold", "mixin_web_search", true).await.unwrap();
    let mut body = response.into_body();
    assert!(body.frame().await.unwrap().is_ok());
    let pull = tokio::spawn(async move { while body.frame().await.is_some() {} });
    let inspect = || {
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp/mixin/web-search")
                .header("host", "gateway.fixture")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                       "name":"web_search","arguments":{"query":"inspect-web","count":1}
                    }})
                    .to_string(),
                ))
                .unwrap(),
        )
    };
    let observe = |reply: Response| async move {
        let bytes = reply.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&bytes).unwrap()["result"]["structuredContent"]["results"]
            [0]["title"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if observe(inspect().await.unwrap()).await == "waiting" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    pull.abort();
    assert!(pull.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if observe(inspect().await.unwrap()).await == "cancelled" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(seen.lock().unwrap().len(), 7);
}
