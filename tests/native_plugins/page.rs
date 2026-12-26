//! Schema 2/API 1.1 packaged plugin pages (`ui.page`) and their data CLI.
use super::*;
use std::fs;

const PAGE_ID: &str = "page-fixture";
const PAGE_HTML: &str = "<!doctype html><html><body><h1>Usage</h1><script src=\"https://cdn.example/x.js\"></script></body></html>";
const PAGE_CSS: &str = "body { font-family: sans-serif; }";
const PAGE_THEME: &str = "body { color: #222; }";
const PAGE_JS: &str = "console.log('page');";
const PAGE_SCRIPT: &str = r#"
import readline from 'node:readline';
let first=true;
for await(const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p}=JSON.parse(line);
  let result,error;
  if(first && method==="plugin.handshake") {
    first=false; result={api:p.api,accepted:p.offered};
  }else error={code:-32000,message:"unsupported"};
  console.log(JSON.stringify({jsonrpc:"2.0",id,...(error?{error}:{result})}));
}
"#;

#[tokio::test]
async fn page_window_parts_keep_panels_assets_replacements_and_service_scoped() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut main = page_manifest(PAGE_ID);
    main["optional"] = json!(["ui.page.replace@1", "ui.page.service@1"]);
    main["ui"]["page"]["replaces"] = json!("usage");
    main["ui"]["page"]["page_actions"] =
        json!([{"id":"open-usage", "menu":"agent", "title":"Open usage"}]);
    main["ui"]["page"]["service"] = json!({"methods":["echo"]});
    let source = write_fixture(root, "main", &main);
    fs::write(source.join("main.mjs"), r#"
import readline from 'node:readline';
for await(const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p}=JSON.parse(line);
  let result;
  if(method==="plugin.handshake") result={api:p.api,accepted:p.offered,implemented_methods:["page.service"]};
  else if(method==="page.service" && p.input.method==="echo" && !p.credentials) result=p.input.params;
  else throw new Error("unexpected page service method");
  console.log(JSON.stringify({jsonrpc:"2.0",id,result}));
}
"#).unwrap();
    let installed = install_page(
        root,
        &source,
        &["ui.page@1", "ui.page.replace@1", "ui.page.service@1"],
    )
    .await;
    let revision = revision_of(&installed["activation"]);
    let mut panel = page_manifest("panel-plugin");
    panel["ui"] = json!({"panels": [{"id":"agent-card", "slot":"agents", "title":"Agent card", "html":"page/index.html","assets":["page/panel.json"]}]});
    let panel_source = write_fixture(root, "panel", &panel);
    fs::write(panel_source.join("page/panel.json"), b"{}").unwrap();
    let installed = install_page(
        root,
        &panel_source,
        &["ui.page@1", "host.read.usage_summary@1"],
    )
    .await;
    let panel_revision = revision_of(&installed["activation"]);
    let list = run_cli_json(root, &["plugin", "page-list", "--json"], &[]).await;
    assert_eq!(list["pages"][0]["replaces"], "usage");
    assert_eq!(list["pages"][0]["actions"][0]["id"], "open-usage");
    assert_eq!(list["panels"][0]["slot"], "agents");
    let doc = run_cli_json(
        root,
        &[
            "plugin",
            "page-panel",
            "panel-plugin",
            "--panel",
            "agent-card",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(doc["title"], "Agent card");
    assert!(doc.get("service").is_none());
    let asset = run_cli_json(
        root,
        &[
            "plugin",
            "page-asset",
            "panel-plugin",
            "--panel",
            "agent-card",
            "--revision",
            &panel_revision,
            "--path",
            "page/panel.json",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(asset["base64"], "e30=");
    let allowed = run_cli_json(
        root,
        &[
            "plugin",
            "page-service",
            PAGE_ID,
            "--revision",
            &revision,
            "--method",
            "echo",
            "--params-json",
            r#"{"sample":1}"#,
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(allowed, json!({"sample":1}));
    rejected(
        root,
        &[
            "plugin",
            "page-service",
            PAGE_ID,
            "--revision",
            &revision,
            "--method",
            "other",
            "--json",
        ],
        "method is not declared",
    )
    .await;
    run_cli_json(root, &["plugin", "disable", PAGE_ID, "--json"], &[]).await;
    rejected(
        root,
        &[
            "plugin",
            "page-service",
            PAGE_ID,
            "--revision",
            &revision,
            "--method",
            "echo",
            "--json",
        ],
        "stale_revision",
    )
    .await;
    let stale = common::tokio_cli(root)
        .args([
            "--no-tui",
            "--json-errors",
            "plugin",
            "page-service",
            PAGE_ID,
            "--revision",
            &revision,
            "--method",
            "echo",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(!stale.status.success());
    let stderr = String::from_utf8(stale.stderr).unwrap();
    let error: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(error["error"]["code"], "stale_revision");
    let list = run_cli_json(root, &["plugin", "page-list", "--json"], &[]).await;
    assert_eq!(list["pages"], json!([]));
    assert_eq!(list["panels"].as_array().unwrap().len(), 1);
}

async fn rejected(root: &Path, args: &[&str], expected: &str) {
    let out = common::tokio_cli(root)
        .arg("--no-tui")
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(!out.status.success(), "CLI {args:?} unexpectedly succeeded");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains(expected), "missing `{expected}` in:\n{text}");
}

fn page_manifest(id: &str) -> Value {
    json!({
        "schema_version": 2,
        "plugin_api": {"major": 1, "min_minor": 0, "max_minor": 1},
        "id": id,
        "name": "Page fixture",
        "version": "1.0.0",
        "description": "Local page fixture",
        "kinds": ["tools"],
        "runtime": {"kind": "node_stdio", "entry": "main.mjs"},
        "requires": ["ui.page@1"],
        "optional": ["ui.page.options@1", "host.read.usage_summary@1"],
        "settings_schema": [
            {"key": "enabled", "label": "Enabled", "kind": "boolean", "default": true},
            {"key": "limit", "label": "Limit", "kind": "number", "default": 5},
            {"key": "label", "label": "Label", "kind": "text", "default": "hello"},
            {"key": "mode", "label": "Mode", "kind": "select", "default": "fast",
             "options": [{"value": "fast", "label": "Fast"}, {"value": "slow", "label": "Slow"}]},
            {"key": "tags", "label": "Tags", "kind": "string_list", "default": ["a"]},
            {"key": "token", "label": "Token", "kind": "secret"}
        ],
        "ui": {"page": {
            "title": "Usage overview",
            "html": "page/index.html",
            "styles": ["page/style.css", "page/theme.css"],
            "scripts": ["page/app.js"]
        }}
    })
}

fn write_fixture(root: &Path, name: &str, manifest: &Value) -> std::path::PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(dir.join("page")).unwrap();
    fs::write(
        dir.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(manifest).unwrap(),
    )
    .unwrap();
    fs::write(dir.join("main.mjs"), PAGE_SCRIPT).unwrap();
    fs::write(dir.join("page/index.html"), PAGE_HTML).unwrap();
    fs::write(dir.join("page/style.css"), PAGE_CSS).unwrap();
    fs::write(dir.join("page/theme.css"), PAGE_THEME).unwrap();
    fs::write(dir.join("page/app.js"), PAGE_JS).unwrap();
    dir
}

async fn install_page(root: &Path, source: &Path, grants: &[&str]) -> Value {
    let mut args = vec!["plugin", "install", source.to_str().unwrap()];
    for grant in grants {
        args.push("--grant");
        args.push(grant);
    }
    args.push("--json");
    run_cli_json(root, &args, &[]).await
}

fn revision_of(activation: &Value) -> String {
    format!(
        "{}:{}",
        activation["install_revision"].as_str().unwrap(),
        activation["grant_revision"].as_str().unwrap()
    )
}

fn all_grants() -> [&'static str; 3] {
    [
        "ui.page@1",
        "ui.page.options@1",
        "host.read.usage_summary@1",
    ]
}

async fn installed_revision(root: &Path, id: &str) -> String {
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    let plugin = status["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == id)
        .unwrap()
        .clone();
    revision_of(&plugin["activation"])
}

#[tokio::test]
async fn page_manifest_requires_schema2_api11_declaration_and_grant() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let base = page_manifest(PAGE_ID);
    let source = write_fixture(root, "src", &base);
    let path = source.to_str().unwrap();

    let mut api10 = base.clone();
    api10["plugin_api"] = json!({"major": 1, "min_minor": 0, "max_minor": 0});
    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(&api10).unwrap(),
    )
    .unwrap();
    rejected(
        root,
        &["plugin", "install", path, "--grant", "ui.page@1"],
        "ui.page requires schema_version 2 and plugin API 1.1",
    )
    .await;

    let mut orphan_grant = base.clone();
    orphan_grant["ui"] = json!({});
    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(&orphan_grant).unwrap(),
    )
    .unwrap();
    rejected(
        root,
        &["plugin", "install", path, "--grant", "ui.page@1"],
        "ui.page@1 and ui.page.options@1 require a declared ui.page",
    )
    .await;

    let mut missing_requirement = base.clone();
    missing_requirement["requires"] = json!([]);
    missing_requirement["optional"] = json!(["ui.page@1"]);
    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(&missing_requirement).unwrap(),
    )
    .unwrap();
    rejected(
        root,
        &["plugin", "install", path, "--grant", "ui.page@1"],
        "ui.page requires ui.page@1",
    )
    .await;

    let mut escaping = base.clone();
    escaping["ui"]["page"]["html"] = json!("../outside.html");
    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(&escaping).unwrap(),
    )
    .unwrap();
    rejected(
        root,
        &["plugin", "install", path, "--grant", "ui.page@1"],
        "must not escape the plugin directory",
    )
    .await;
    escaping["ui"]["page"]["html"] = json!("page/index.html");
    escaping["ui"]["page"]["styles"] = json!(["page/theme.txt"]);
    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(&escaping).unwrap(),
    )
    .unwrap();
    rejected(
        root,
        &["plugin", "install", path, "--grant", "ui.page@1"],
        "must reference a relative .css file",
    )
    .await;
    escaping["ui"]["page"]["styles"] = json!([]);
    escaping["ui"]["page"]["scripts"] = json!(["page/theme.css"]);
    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(&escaping).unwrap(),
    )
    .unwrap();
    rejected(
        root,
        &["plugin", "install", path, "--grant", "ui.page@1"],
        "must reference a relative .js file",
    )
    .await;

    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(&base).unwrap(),
    )
    .unwrap();
    rejected(
        root,
        &["plugin", "install", path],
        "permission_denied: ui.page@1 requires explicit --grant",
    )
    .await;
    let installed = install_page(root, &source, &["ui.page@1"]).await;
    assert_eq!(installed["activation"]["accepted"], json!(["ui.page@1"]));
    assert_eq!(installed["plugin_api"], json!({"major": 1, "minor": 1}));
    let page = run_cli_json(root, &["plugin", "page", PAGE_ID, "--json"], &[]).await;
    assert_eq!(page["id"], PAGE_ID);
    assert_eq!(page["title"], "Usage overview");
}

#[tokio::test]
async fn page_returns_sources_options_revision_and_permissions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = write_fixture(root, "src", &page_manifest(PAGE_ID));
    let installed = install_page(root, &source, &all_grants()).await;
    let page = run_cli_json(root, &["plugin", "page", PAGE_ID, "--json"], &[]).await;
    assert_eq!(
        page.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            "html",
            "id",
            "options",
            "permissions",
            "revision",
            "scripts",
            "styles",
            "title"
        ]
    );
    assert_eq!(page["html"], PAGE_HTML);
    assert_eq!(page["styles"], json!([PAGE_CSS, PAGE_THEME]));
    assert_eq!(page["scripts"], json!([PAGE_JS]));
    assert_eq!(
        page["options"],
        json!({"enabled": true, "label": "hello", "limit": 5, "mode": "fast", "tags": ["a"]})
    );
    assert_eq!(page["revision"], revision_of(&installed["activation"]));
    assert_eq!(
        page["permissions"],
        json!([
            "host.read.usage_summary@1",
            "ui.page.options@1",
            "ui.page@1"
        ])
    );
    assert_eq!(
        installed["activation"]["accepted"],
        json!([
            "host.read.usage_summary@1",
            "ui.page.options@1",
            "ui.page@1"
        ])
    );
}

#[tokio::test]
async fn page_read_usage_summary_and_revision_guards() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = write_fixture(root, "src", &page_manifest(PAGE_ID));
    let installed = install_page(root, &source, &all_grants()).await;
    let revision = revision_of(&installed["activation"]);
    for period in ["today", "7d", "30d"] {
        let summary = run_cli_json(
            root,
            &[
                "plugin",
                "page-read",
                PAGE_ID,
                "--name",
                "usage:summary",
                "--period",
                period,
                "--revision",
                &revision,
                "--json",
            ],
            &[],
        )
        .await;
        assert_eq!(
            summary
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec![
                "cacheRead",
                "calls",
                "cost",
                "errors",
                "input",
                "models",
                "output",
                "period",
                "since",
                "totalModels",
                "truncated",
                "unpricedRequests"
            ]
        );
        assert_eq!(summary["period"], period);
        assert!(summary["since"].is_u64());
        assert_eq!(summary["calls"], 0);
        assert_eq!(summary["models"], json!([]));
    }
    let bad_period = [
        "plugin",
        "page-read",
        PAGE_ID,
        "--name",
        "usage:summary",
        "--period",
        "1y",
        "--revision",
        &revision,
        "--json",
    ];
    rejected(root, &bad_period, "period must be today, 7d or 30d").await;
    let bad_name = [
        "plugin",
        "page-read",
        PAGE_ID,
        "--name",
        "usage:models",
        "--period",
        "today",
        "--revision",
        &revision,
        "--json",
    ];
    rejected(root, &bad_name, "unsupported host.read name").await;
    let stale = [
        "plugin",
        "page-read",
        PAGE_ID,
        "--name",
        "usage:summary",
        "--period",
        "today",
        "--revision",
        "stale",
        "--json",
    ];
    rejected(root, &stale, "stale_revision").await;
    let page = run_cli_json(root, &["plugin", "page", PAGE_ID, "--json"], &[]).await;
    assert_eq!(page["revision"], revision);
    let base = [
        "plugin",
        "page-read",
        PAGE_ID,
        "--name",
        "usage:summary",
        "--period",
        "today",
        "--revision",
        &revision,
        "--json",
    ];
    run_cli_json(root, &["plugin", "disable", PAGE_ID, "--json"], &[]).await;
    rejected(root, &base, "stale_revision").await;
    rejected(
        root,
        &["plugin", "page", PAGE_ID, "--json"],
        "stale_activation",
    )
    .await;
}

#[tokio::test]
async fn page_bridge_reads_calendar_providers_current_options_and_declared_asset() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut manifest = page_manifest(PAGE_ID);
    manifest["optional"] = json!(["host.read.providers_list@1", "host.read.usage_day@1"]);
    manifest["ui"]["page"]["assets"] = json!(["page/extra.json"]);
    let source = write_fixture(root, "src", &manifest);
    fs::write(source.join("page/extra.json"), b"{}").unwrap();
    let installed = install_page(
        root,
        &source,
        &[
            "ui.page@1",
            "host.read.providers_list@1",
            "host.read.usage_day@1",
        ],
    )
    .await;
    let revision = revision_of(&installed["activation"]);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let today = (now.as_secs() / 86_400) as i64;
    let mut config = codex_mixin::config::StoredGatewayConfig::default();
    config
        .providers
        .push(codex_mixin::provider::ProviderPreset::DeepSeek.create("p1", "fixture-secret"));
    codex_mixin::config::save_stored_config_to_path(&root.join("config.json"), &config).unwrap();
    let ledger = rusqlite::Connection::open(root.join("usage.sqlite3")).unwrap();
    ledger.execute_batch("CREATE TABLE token_usage_daily (day INTEGER, provider_id TEXT, model_id TEXT, request_count INTEGER, input_tokens INTEGER, output_tokens INTEGER)").unwrap();
    ledger
        .execute(
            "INSERT INTO token_usage_daily VALUES (?1, 'p1', 'demo', 2, 60, 15)",
            [today],
        )
        .unwrap();
    ledger
        .execute_batch(
            "CREATE TABLE token_usage_turns (
        id INTEGER PRIMARY KEY, at_ms INTEGER, session TEXT, provider_id TEXT,
        upstream_model_id TEXT, input_tokens INTEGER, output_tokens INTEGER,
        cache_read_tokens INTEGER, cache_creation_tokens INTEGER, reasoning_tokens INTEGER,
        client TEXT, error TEXT
    )",
        )
        .unwrap();
    let at_ms = today * 86_400_000;
    ledger.execute("INSERT INTO token_usage_turns VALUES (
        1, ?1, 'fixture-private-session', 'p1', 'demo', 30, 10, 0, 0, 4, 'codex', 'fixture-private-error'
    )", [at_ms]).unwrap();
    drop(ledger);

    let read = |name, params| {
        [
            "plugin",
            "page-read",
            PAGE_ID,
            "--revision",
            revision.as_str(),
            "--name",
            name,
            "--params-json",
            params,
            "--json",
        ]
    };
    let day = run_cli_json(
        root,
        &read("usage:day", r#"{"from":"all","tz":"UTC"}"#),
        &[],
    )
    .await;
    assert_eq!(day["calls"], 2);
    assert_eq!(day["agents"][0]["models"][0]["model"], "demo");
    assert_eq!(day["days"][0]["tokens"], 75);
    assert_eq!(day["retainedTurnsOnly"], false);
    assert!(
        day["icons"]["deepseek"]["src"]
            .as_str()
            .unwrap()
            .starts_with("data:image/svg+xml;base64,")
    );
    let cny = run_cli_json(
        root,
        &read("usage:day", r#"{"currency":"CNY","rate":7.2}"#),
        &[],
    )
    .await;
    assert_eq!(cny["currency"], "CNY");
    assert_eq!(cny["rate"], 7.2);
    let date = chrono::DateTime::from_timestamp_millis(at_ms)
        .unwrap()
        .date_naive()
        .to_string();
    let local_params = json!({"tz": "Asia/Shanghai", "date": date}).to_string();
    let local = run_cli_json(root, &read("usage:day", &local_params), &[]).await;
    assert_eq!(local["zone"], "Asia/Shanghai");
    assert_eq!(local["retainedTurnsOnly"], true);
    assert_eq!(local["agents"][0]["id"], "codex");
    assert_eq!(local["input"], 30);
    assert!(!local.to_string().contains("fixture-private"));
    rejected(
        root,
        &read("usage:day", r#"{"date":"2099-01-01"}"#),
        "after today",
    )
    .await;
    rejected(
        root,
        &read("usage:day", r#"{"tz":"Mars/Olympus"}"#),
        "IANA time zone",
    )
    .await;
    let providers = run_cli_json(root, &read("providers:list", "{}"), &[]).await;
    assert!(!providers.to_string().contains("fixture-secret"));
    let p1 = providers
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "p1")
        .unwrap();
    assert!(
        p1["icon"]["src"]
            .as_str()
            .unwrap()
            .starts_with("data:image/svg+xml;base64,")
    );
    for provider in providers.as_array().unwrap() {
        assert!(
            provider
                .as_object()
                .unwrap()
                .keys()
                .all(|key| matches!(key.as_str(), "id" | "name" | "icon"))
        );
        assert!(provider["id"].is_string());
        assert!(provider["name"].is_string());
    }

    let options = run_cli_json(
        root,
        &[
            "plugin",
            "page-options",
            PAGE_ID,
            "--revision",
            &revision,
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(options["label"], "hello");
    assert!(options.get("token").is_none());
    let asset = |path| {
        [
            "plugin",
            "page-asset",
            PAGE_ID,
            "--revision",
            revision.as_str(),
            "--path",
            path,
            "--json",
        ]
    };
    assert_eq!(
        run_cli_json(root, &asset("page/extra.json"), &[]).await,
        json!({"type":"application/json","base64":"e30="})
    );
    rejected(root, &asset("page/style.css"), "asset is not declared").await;
    rejected(root, &asset("../extra.json"), "must not escape").await;

    run_cli_json(root, &["plugin", "disable", PAGE_ID, "--json"], &[]).await;
    rejected(root, &read("usage:day", "{}"), "stale_revision").await;
    rejected(root, &asset("page/extra.json"), "stale_revision").await;
}

#[tokio::test]
async fn page_read_and_options_require_their_explicit_grants() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = write_fixture(root, "src", &page_manifest(PAGE_ID));
    let installed = install_page(root, &source, &["ui.page@1"]).await;
    let revision = revision_of(&installed["activation"]);
    let read = [
        "plugin",
        "page-read",
        PAGE_ID,
        "--name",
        "usage:summary",
        "--period",
        "today",
        "--revision",
        &revision,
        "--json",
    ];
    rejected(root, &read, "host.read.usage_summary@1 is not active").await;
    let options = [
        "plugin",
        "page-options",
        PAGE_ID,
        "--revision",
        &revision,
        "--values-json",
        r#"{"limit": 1}"#,
        "--json",
    ];
    rejected(root, &options, "ui.page.options@1 is not active").await;
    let page = run_cli_json(root, &["plugin", "page", PAGE_ID, "--json"], &[]).await;
    assert_eq!(
        page.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            "html",
            "id",
            "options",
            "permissions",
            "revision",
            "scripts",
            "styles",
            "title"
        ]
    );
    assert_eq!(page["permissions"], json!(["ui.page@1"]));
}

#[tokio::test]
async fn page_options_updates_declared_values_without_rotating_revision() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = write_fixture(root, "src", &page_manifest(PAGE_ID));
    let installed = install_page(root, &source, &all_grants()).await;
    let revision = revision_of(&installed["activation"]);
    let update = run_cli_json(
        root,
        &[
            "plugin",
            "page-options",
            PAGE_ID,
            "--revision",
            &revision,
            "--values-json",
            r#"{"enabled":false,"limit":9,"label":"hi","mode":"slow","tags":["x","y"]}"#,
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(
        update,
        json!({"enabled": false, "label": "hi", "limit": 9, "mode": "slow", "tags": ["x", "y"]})
    );
    assert_eq!(installed_revision(root, PAGE_ID).await, revision);
    let page = run_cli_json(root, &["plugin", "page", PAGE_ID, "--json"], &[]).await;
    assert_eq!(page["options"], update);
    assert_eq!(page["revision"], revision);
    let summary = run_cli_json(
        root,
        &[
            "plugin",
            "page-read",
            PAGE_ID,
            "--name",
            "usage:summary",
            "--period",
            "today",
            "--revision",
            &revision,
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(summary["period"], "today");

    let reset = run_cli_json(
        root,
        &[
            "plugin",
            "page-options",
            PAGE_ID,
            "--revision",
            &revision,
            "--values-json",
            r#"{"label":null,"mode":null,"tags":null}"#,
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(reset["label"], "hello");
    assert_eq!(reset["mode"], "fast");
    assert_eq!(reset["tags"], json!(["a"]));

    let too_many = json!({"tags": (0..65).map(|i| i.to_string()).collect::<Vec<_>>()});
    let oversized = json!({"label": "a".repeat(4097), "tags": ["b".repeat(4097)]});
    let cases = [
        (r#"{"nope":1}"#.to_owned(), "unknown setting `nope`"),
        (r#"{"token":"x"}"#.to_owned(), "setting `token` is a secret"),
        (
            r#"{"limit":"9"}"#.to_owned(),
            "setting `limit` must be a number",
        ),
        (
            r#"{"enabled":1}"#.to_owned(),
            "setting `enabled` must be a boolean",
        ),
        (
            r#"{"label":3}"#.to_owned(),
            "setting `label` must be a string",
        ),
        (
            r#"{"mode":"turbo"}"#.to_owned(),
            "setting `mode` must be one of the declared options",
        ),
        (
            r#"{"tags":"x"}"#.to_owned(),
            "setting `tags` must be an array of strings",
        ),
        (
            r#"{"tags":["x",1]}"#.to_owned(),
            "setting `tags` must be an array of strings",
        ),
        (too_many.to_string(), "setting `tags` has too many items"),
        (oversized.to_string(), "exceeds 4096 bytes"),
        (r#"[1]"#.to_owned(), "--values-json must be a JSON object"),
        (r#"{not json"#.to_owned(), "parse --values-json object"),
    ];
    for (values, expected) in cases {
        let options = [
            "plugin",
            "page-options",
            PAGE_ID,
            "--revision",
            &revision,
            "--values-json",
            &values,
            "--json",
        ];
        rejected(root, &options, expected).await;
    }
    let stale = [
        "plugin",
        "page-options",
        PAGE_ID,
        "--revision",
        "stale",
        "--values-json",
        r#"{"limit": 2}"#,
        "--json",
    ];
    rejected(root, &stale, "stale_revision").await;
    let unchanged = run_cli_json(root, &["plugin", "page", PAGE_ID, "--json"], &[]).await;
    assert_eq!(unchanged["options"], reset);

    run_cli_json(root, &["plugin", "disable", PAGE_ID, "--json"], &[]).await;
    let disabled = [
        "plugin",
        "page-options",
        PAGE_ID,
        "--revision",
        &revision,
        "--values-json",
        r#"{"limit": 2}"#,
        "--json",
    ];
    rejected(root, &disabled, "stale_revision").await;
    run_cli_json(root, &["plugin", "enable", PAGE_ID, "--json"], &[]).await;
    assert_ne!(installed_revision(root, PAGE_ID).await, revision);

    let mut next = page_manifest(PAGE_ID);
    next["version"] = json!("1.0.1");
    fs::write(
        source.join("mixin-plugin.json"),
        serde_json::to_vec_pretty(&next).unwrap(),
    )
    .unwrap();
    let updated_revision = installed_revision(root, PAGE_ID).await;
    run_cli_json(root, &["plugin", "update", PAGE_ID, "--json"], &[]).await;
    let after_update = installed_revision(root, PAGE_ID).await;
    assert_ne!(after_update, revision);
    let updated = [
        "plugin",
        "page-options",
        PAGE_ID,
        "--revision",
        &updated_revision,
        "--values-json",
        r#"{"limit": 2}"#,
        "--json",
    ];
    rejected(root, &updated, "stale_revision").await;
    run_cli_json(root, &["plugin", "remove", PAGE_ID, "--json"], &[]).await;
    let removed = [
        "plugin",
        "page-read",
        PAGE_ID,
        "--name",
        "usage:summary",
        "--period",
        "today",
        "--revision",
        &after_update,
        "--json",
    ];
    rejected(root, &removed, "stale_revision").await;
    rejected(
        root,
        &["plugin", "page", PAGE_ID, "--json"],
        "is not installed",
    )
    .await;
}

#[tokio::test]
async fn host_config_and_page_options_require_declared_select_values_before_writing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let id = "select-options";
    let mut manifest = page_manifest(id);
    manifest["runtime"] = json!({"kind":"declarative"});
    manifest["optional"] = json!(["ui.page.options@1"]);
    let source = write_fixture(root, "choices", &manifest);
    install_page(root, &source, &["ui.page@1", "ui.page.options@1"]).await;
    let set = ["plugin", "config", "set", "--id", id, "--values-json"];
    let saved = run_cli_json(
        root,
        &[&set[..], &[r#"{"mode":"slow","limit":7}"#, "--json"]].concat(),
        &[],
    )
    .await;
    assert_eq!(saved["values"]["mode"], "slow");
    let revision = installed_revision(root, id).await;
    let registry = root.join("native-plugins/state.json");
    let before = fs::read(&registry).unwrap();
    let page = [
        "plugin",
        "page-options",
        id,
        "--revision",
        &revision,
        "--values-json",
    ];
    // Labels and values deliberately differ. A failed mixed patch must not
    // change the other setting, the approval digest or the page revision.
    for command in [&set[..], &page[..]] {
        let output = run_cli_output(
            root,
            &[
                &["--json-errors"][..],
                command,
                &[r#"{"mode":"Slow","limit":99}"#, "--json"],
            ]
            .concat(),
            &[],
        )
        .await;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        let envelope: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
        let error = &envelope["error"];
        assert_eq!(error["code"], "before_commit");
        assert_eq!(error["committed"], false);
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("setting `mode`"), "{message}");
        assert!(message.contains(r#"["fast","slow"]"#), "{message}");
        assert!(!message.contains("Slow"), "{message}");
        assert_eq!(fs::read(&registry).unwrap(), before);
    }
    let options = run_cli_json(
        root,
        &[
            "plugin",
            "page-options",
            id,
            "--revision",
            &revision,
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(options, saved["values"]);
    let reset = run_cli_json(
        root,
        &[&set[..], &[r#"{"mode":null}"#, "--json"]].concat(),
        &[],
    )
    .await;
    assert_eq!(reset["values"]["mode"], "fast");
    assert_eq!(reset["values"]["limit"], 7);

    // Schema 1 historically treated select options as suggestions.
    manifest["schema_version"] = json!(1);
    manifest["id"] = json!("legacy-select");
    manifest["ui"] = json!({});
    let legacy = write_fixture(root, "legacy", &manifest);
    run_cli_json(
        root,
        &["plugin", "install", legacy.to_str().unwrap(), "--json"],
        &[],
    )
    .await;
    let saved = run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            "legacy-select",
            "--values-json",
            r#"{"mode":"custom"}"#,
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(saved["values"]["mode"], "custom");
}

#[tokio::test]
async fn page_hides_undeclared_stored_settings_and_blocks_host_bound_writes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut manifest = page_manifest("decl-page");
    manifest["kinds"] = json!(["middleware"]);
    manifest["runtime"] = json!({"kind": "declarative"});
    manifest["requires"] = json!(["ui.page@1", "declarative.rules@1"]);
    manifest["optional"] = json!(["ui.page.options@1"]);
    manifest["permissions"] = json!({"read_body": true, "mutate_body": true});
    manifest["declarative"] = json!({
        "setting_bindings": {"reversible": "enabled"},
        "redaction_rules": [{"id": "fixture", "label": "sample", "kind_tag": "TEST", "pattern": "SAMPLE_LITERAL", "action": "mask_permanent", "enabled": true}]
    });
    manifest["settings_schema"] = json!([
        {"key": "enabled", "label": "Enabled", "kind": "boolean", "default": true},
        {"key": "limit", "label": "Limit", "kind": "number", "default": 5},
        {"key": "token", "label": "Token", "kind": "secret"}
    ]);
    let source = write_fixture(root, "decl", &manifest);
    let installed = install_page(
        root,
        &source,
        &["ui.page@1", "ui.page.options@1", "declarative.rules@1"],
    )
    .await;
    let revision = revision_of(&installed["activation"]);
    let blocked = [
        "plugin",
        "page-options",
        "decl-page",
        "--revision",
        &revision,
        "--values-json",
        r#"{"enabled": false}"#,
        "--json",
    ];
    rejected(root, &blocked, "is host-managed").await;
    let allowed = [
        "plugin",
        "page-options",
        "decl-page",
        "--revision",
        &revision,
        "--values-json",
        r#"{"limit": 7}"#,
        "--json",
    ];
    let effective = run_cli_json(root, &allowed, &[]).await;
    assert_eq!(effective, json!({"enabled": true, "limit": 7}));

    let mut selector = page_manifest("selector-page");
    selector["optional"] = json!(["ui.page.options@1"]);
    selector["permissions"] = json!({"secrets": "own_namespace", "credentials": {"provider.prepare_request": ["session_{region}"]}});
    selector["settings_schema"] = json!([
        {"key": "region", "label": "Region", "kind": "select", "default": "home",
         "options": [{"value": "home", "label": "Home"}, {"value": "away", "label": "Away"}]},
        {"key": "session_home", "label": "Home session", "kind": "secret"},
        {"key": "session_away", "label": "Away session", "kind": "secret"},
        {"key": "limit", "label": "Limit", "kind": "number", "default": 5}
    ]);
    let source = write_fixture(root, "selector", &selector);
    let installed = install_page(root, &source, &["ui.page@1", "ui.page.options@1"]).await;
    let revision = revision_of(&installed["activation"]);
    let page = run_cli_json(root, &["plugin", "page", "selector-page", "--json"], &[]).await;
    assert_eq!(page["options"], json!({"limit": 5, "region": "home"}));
    let blocked = [
        "plugin",
        "page-options",
        "selector-page",
        "--revision",
        &revision,
        "--values-json",
        r#"{"region": "away"}"#,
        "--json",
    ];
    rejected(root, &blocked, "is host-managed").await;
    let allowed = [
        "plugin",
        "page-options",
        "selector-page",
        "--revision",
        &revision,
        "--values-json",
        r#"{"limit": 6}"#,
        "--json",
    ];
    assert_eq!(
        run_cli_json(root, &allowed, &[]).await,
        json!({"limit": 6, "region": "home"})
    );
    // Only the host can set a credential selector. Reject mistakes before
    // they disable the currently selected slot or rotate the grant revision.
    rejected(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            "selector-page",
            "--values-json",
            r#"{"region":"elsewhere"}"#,
        ],
        r#"["home","away"]"#,
    )
    .await;
    assert_eq!(installed_revision(root, "selector-page").await, revision);
    let current = run_cli_json(
        root,
        &["plugin", "config", "get", "selector-page", "--json"],
        &[],
    )
    .await;
    assert_eq!(current["values"]["region"], "home");
}

#[tokio::test]
async fn page_assets_reject_oversize_and_non_utf8() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = write_fixture(root, "src", &page_manifest(PAGE_ID));
    fs::write(source.join("page/app.js"), vec![b'a'; 256 * 1024]).unwrap();
    install_page(root, &source, &all_grants()).await;
    let page = ["plugin", "page", PAGE_ID, "--json"];
    rejected(root, &page, "exceed 262144 bytes").await;
    run_cli_json(root, &["plugin", "remove", PAGE_ID, "--json"], &[]).await;

    let binary = write_fixture(root, "binary", &page_manifest(PAGE_ID));
    fs::write(binary.join("page/index.html"), [0xff_u8, 0xfe, 0x00]).unwrap();
    install_page(root, &binary, &all_grants()).await;
    rejected(root, &page, "not valid UTF-8").await;
    run_cli_json(root, &["plugin", "remove", PAGE_ID, "--json"], &[]).await;

    let linked = write_fixture(root, "linked", &page_manifest(PAGE_ID));
    let outside = root.join("outside.js");
    fs::write(&outside, "console.log('outside');").unwrap();
    fs::remove_file(linked.join("page/app.js")).unwrap();
    std::os::unix::fs::symlink(&outside, linked.join("page/app.js")).unwrap();
    rejected(
        root,
        &[
            "plugin",
            "install",
            linked.to_str().unwrap(),
            "--grant",
            "ui.page@1",
        ],
        "must not contain symlinks: page/app.js",
    )
    .await;
    rejected(root, &page, "not installed").await;
}

fn provider_page_manifest(id: &str) -> Value {
    let mut manifest = page_manifest(id);
    manifest["kinds"] = json!(["provider"]);
    manifest["requires"] = json!(["provider.http@1", "ui.page@1"]);
    manifest["optional"] = json!(["ui.page.options@1", "host.read.usage_summary@1"]);
    manifest["capabilities"] = json!({
        "provider": {
            "provider_id": id,
            "display_name": "Provider page fixture",
            "protocol": "openai_chat",
            "base_url": "http://127.0.0.1:9"
        }
    });
    manifest["permissions"] = json!({"upstream_origins": ["http://127.0.0.1:9"]});
    manifest
}

const PROVIDER_PAGE_SCRIPT: &str = r#"
import readline from 'node:readline';
for await(const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p}=JSON.parse(line);
  let result,error;
  if(method==="plugin.handshake") {
    result={api:p.api,accepted:p.offered,implemented_methods:["provider.prepare_request","provider.list_models"]};
  }else if(method==="provider.list_models") result={models:[]};
  else if(method==="provider.prepare_request") result={headers:{}};
  else error={code:-32000,message:"unsupported"};
  console.log(JSON.stringify({jsonrpc:"2.0",id,...(error?{error}:{result})}));
}
"#;

#[tokio::test]
async fn provider_page_options_require_rejected_and_optional_not_granted() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();

    let mut required_options = provider_page_manifest("provider-req");
    required_options["requires"] = json!(["provider.http@1", "ui.page@1", "ui.page.options@1"]);
    required_options["optional"] = json!([]);
    let source = write_fixture(root, "required", &required_options);
    rejected(
        root,
        &[
            "plugin",
            "install",
            source.to_str().unwrap(),
            "--grant",
            "provider.http@1",
            "--grant",
            "ui.page@1",
            "--grant",
            "ui.page.options@1",
            "--grant-origin",
            "http://127.0.0.1:9",
            "--json",
        ],
        "provider plugins cannot require ui.page.options@1",
    )
    .await;

    let source = write_fixture(root, "provider", &provider_page_manifest(PAGE_ID));
    fs::write(source.join("main.mjs"), PROVIDER_PAGE_SCRIPT).unwrap();
    let installed = run_cli_json(
        root,
        &[
            "plugin",
            "install",
            source.to_str().unwrap(),
            "--grant",
            "provider.http@1",
            "--grant",
            "ui.page@1",
            "--grant",
            "ui.page.options@1",
            "--grant",
            "host.read.usage_summary@1",
            "--grant-origin",
            "http://127.0.0.1:9",
            "--json",
        ],
        &[],
    )
    .await;
    let accepted = installed["activation"]["accepted"].as_array().unwrap();
    assert!(
        !accepted.iter().any(|cap| cap == "ui.page.options@1"),
        "provider activation must not record ui.page.options@1: {accepted:?}"
    );
    let revision = revision_of(&installed["activation"]);

    let page = run_cli_json(root, &["plugin", "page", PAGE_ID, "--json"], &[]).await;
    assert_eq!(page["options"]["limit"], 5);
    assert!(
        !page["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cap| cap == "ui.page.options@1"),
        "provider page permissions must not advertise ui.page.options@1"
    );

    // Simulate a legacy activation that was granted ui.page.options@1 before
    // provider pages became read-only.
    let state_path = root.join("native-plugins/state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    let record = &mut state["plugins"][PAGE_ID];
    let mut activation: codex_mixin::plugin::negotiation::Activation =
        serde_json::from_value(record["activation"].clone()).unwrap();
    activation.accepted.insert("ui.page.options@1".to_owned());
    activation.offered.insert("ui.page.options@1".to_owned());
    let digest = sha256_hex(&serde_json::to_vec(&activation).unwrap());
    record["activation"] = serde_json::to_value(&activation).unwrap();
    record["plan"]["activation_digest"] = json!(digest);
    fs::write(&state_path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    let blocked = [
        "plugin",
        "page-options",
        PAGE_ID,
        "--revision",
        &revision,
        "--values-json",
        r#"{"limit": 9}"#,
        "--json",
    ];
    rejected(
        root,
        &blocked,
        "provider plugin settings cannot be changed from a plugin page",
    )
    .await;
    let unchanged = run_cli_json(root, &["plugin", "page", PAGE_ID, "--json"], &[]).await;
    assert_eq!(unchanged["options"]["limit"], 5);
}
