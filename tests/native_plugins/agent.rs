//! Agent model discovery through the negotiated Node callback.
use super::*;

#[tokio::test]
async fn agent_own_callback_is_granted_and_receives_no_local_config() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let root = root.as_path();
    let source = root.join("agent-source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec(&json!({
            "schema_version": 2,
            "plugin_api": {"major": 1, "min_minor": 1, "max_minor": 1},
            "id": "local-agent-adapter", "name": "Local Agent", "version": "1.0.0",
            "description": "Local agent model discovery", "kinds": ["agent"],
            "runtime": {"kind": "node_stdio", "entry": "index.mjs"},
            "requires": ["agent.patches@1"], "optional": ["agent.own@1", "agent.base@1"],
            "capabilities": {"agent": {
                "id": "local-agent", "name": "Local Agent", "aliases": ["local-tool"],
                "own_models": [{"value": "static", "model": "Static vendor model"}],
                "base": {"relative_path": ".agent-base.json", "format": "json", "fields": [
                    {"key": "theme", "path": ["theme"], "values": ["dark", "light"]}
                ]}
            }}
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(source.join("index.mjs"), r#"
import readline from 'node:readline';
for await (const line of readline.createInterface({input:process.stdin})) {
  const {id, method, params}=JSON.parse(line);
  let result;
  if (method === "plugin.handshake") {
    result={api:params.api, accepted:params.offered, implemented_methods:["agent.render_patches", "agent.own"]};
  } else if (method === "agent.own") {
    const input=params.input;
    if (Object.keys(input).some(k=>!["agent_id","model","base"].includes(k)) || input.agent_id !== "local-agent" || input.model !== null) {
      throw new Error("agent callback exposed more than public metadata");
    }
    if (input.base && (Object.keys(input.base).join(",") !== "theme" || input.base.theme !== "dark")) throw new Error("invalid base projection");
    result={models:[{value:input.base ? "projected" : "native", model:"Native model", direct:"OpenAI"}]};
  } else {
    throw new Error("unexpected agent callback");
  }
  console.log(JSON.stringify({jsonrpc:"2.0", id, result}));
}
"#).unwrap();
    let source = source.to_str().unwrap();
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            source,
            "--grant",
            "agent.patches@1",
            "--json",
        ],
        &[],
    )
    .await;
    let read = ["agent", "model", "local-tool", "--own", "--json"];
    let without_grant = run_cli_json(root, &read, &[]).await;
    assert_eq!(without_grant["models"][0]["value"], "static");
    run_cli_json(
        root,
        &["plugin", "remove", "local-agent-adapter", "--json"],
        &[],
    )
    .await;
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            source,
            "--grant",
            "agent.patches@1",
            "--grant",
            "agent.own@1",
            "--json",
        ],
        &[],
    )
    .await;
    let with_grant = run_cli_json(root, &read, &[]).await;
    assert_eq!(with_grant["id"], "local-agent");
    assert_eq!(
        with_grant["models"],
        json!([{"value":"native", "model":"Native model", "direct":"OpenAI"}])
    );
    run_cli_json(
        root,
        &["plugin", "remove", "local-agent-adapter", "--json"],
        &[],
    )
    .await;
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::write(
        root.join("home/.agent-base.json"),
        "{\"theme\":\"dark\",\"token\":\"fixture-secret\"}",
    )
    .unwrap();
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            source,
            "--grant",
            "agent.patches@1",
            "--grant",
            "agent.own@1",
            "--grant",
            "agent.base@1",
            "--json",
        ],
        &[],
    )
    .await;
    let base = run_cli_json(root, &read, &[]).await;
    assert_eq!(base["models"][0]["value"], "projected");
}
