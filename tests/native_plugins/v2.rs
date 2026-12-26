//! Exercise the installed CLI/real host process, not an in-process mock of negotiation.
use super::*;
use std::fs;
async fn rejected(root: &Path, args: &[&str], expected: &str) {
    let out = common::tokio_cli(root)
        .arg("--no-tui")
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains(expected), "{text}");
}
fn write(dir: &Path, name: &str, body: &Value) {
    fs::write(dir.join(name), serde_json::to_vec_pretty(body).unwrap()).unwrap();
}
fn manifest(id: &str) -> Value {
    json!({"schema_version":2,"plugin_api":{"major":1,"min_minor":0,"max_minor":0},"id":id,"name":"Fixture","version":"1.0.0","description":"Local fixture","kinds":["tools"],
        "runtime":{"kind":"node_stdio","entry":"main.mjs"},"requires":["ui.view@1"],"optional":["unknown.future@1","ui.action@1"],
        "ui":{"slots":["plugin_detail"],"actions":[{"id":"refresh_models","label":"A generic action"}]}})
}
const FIXTURE: &str = r#"
import readline from 'node:readline';
let first=true;
for await(const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p}=JSON.parse(line);
  let result,error;
  if(first && method==="plugin.handshake") {
    first=false; result={api:p.api,accepted:p.offered.filter(c=>c!=="ui.action@1")};
  }else if(!first && p.call_id && !('secrets' in p) && !('payload' in p)){
    if(method==="ui.render")result={title:"negotiated",blocks:[{type:"text",body:JSON.stringify(Object.keys(p.input).sort())}]};
    if(method==="observer.on_turn_finished" && p.input.event_id && !p.input.turn)
      result={health_suggestion:{status:"degraded",confidence:0.8,ttl_secs:7200,signals:["fixture_observer"],provider_id:"ignored",updated_at_ms:1}};
    if(method==="extension.attempt" && Object.keys(p.input.fields).sort().join() === "count,outcome.error" && !p.credentials) {
      const {operation_id,state}=p.input;
      result={state_update:{operation_id,expected_revision:state.revision,value:(state.value ?? 0)+1}};
    }
    if(method==="extension.migrate") {
      const {operation_id,state}=p.input;
      result={state_update:{operation_id,expected_revision:state.target_version===3 ? -1 : state.revision,value:{previous:state.value}}};
    }
    if(method==="probe.plan" && p.input.target.model_id==="m1" && p.input.budget.limit)
      result={challenges:[{id:"basic",prompt:"hello",max_tokens:16}]};
    if(method==="probe.analyze" && p.input.observations?.length===1 && p.input.observations[0].ok && Array.isArray(p.input.scoped_health))
      result={summary:"fixture result",health_suggestion:{status:"healthy",confidence:1,ttl_secs:10,signals:["fixture_probe"]}};
    if(method==="provider.list_models")result={models:[{id:"m1",display_name:"m1",wire:{protocol:"openai_chat",api_path:"/fixture/model-chat"}}]};
    if(method==="provider.prepare_request") result={body_patch:p.input.reason==="request"?{first_only:true}:{refreshed:true},cache_ttl_secs:0};
  }else error={code:-32000,message:"invalid call"};
  console.log(JSON.stringify({jsonrpc:"2.0",id,...(error?{error}:{result})}));
}
"#;
#[tokio::test]
async fn validate_checks_the_local_host_before_installing_or_running_a_plugin() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let path = dir.to_str().unwrap();
    let validate = ["--json-errors", "plugin", "validate", path, "--json"];
    let mut m = manifest("local-check");
    // The entry need not exist yet. Only the manifest is available to this command.
    for (api, required, details) in [
        (
            json!({"major":2,"min_minor":3,"max_minor":5}),
            json!(["ui.view@1"]),
            vec!["unsupported_version", "2.3", "2.5", "1.0", "1.1"],
        ),
        (
            json!({"major":1,"min_minor":2,"max_minor":4}),
            json!(["ui.view@1"]),
            vec!["unsupported_version", "1.2", "1.4", "1.1"],
        ),
        (
            json!({"major":1,"min_minor":1,"max_minor":1}),
            json!(["gateway.on_begin@1"]),
            vec!["missing_capability", "gateway.on_begin@1", "permissions"],
        ),
        (
            json!({"major":1,"min_minor":0,"max_minor":0}),
            json!(["host.log@1", "future.required@1"]),
            vec![
                "missing_capability",
                "1.0",
                "host.log@1",
                "1.1",
                "future.required@1",
                "unknown",
            ],
        ),
    ] {
        m["plugin_api"] = api;
        m["requires"] = required;
        write(&dir, "mixin-plugin.json", &m);
        let output = run_cli_output(root, &validate, &[]).await;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        let envelope: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
        let error = &envelope["error"];
        assert_eq!(error["code"], "before_commit");
        assert_eq!(error["committed"], false);
        let message = error["message"].as_str().unwrap();
        for detail in details {
            assert!(message.contains(detail), "{message}");
        }
    }

    // The newest common API supports host.log. Unknown optional capabilities stay optional.
    m["plugin_api"] = json!({"major":1,"min_minor":0,"max_minor":4});
    m["requires"] = json!(["host.log@1"]);
    write(&dir, "mixin-plugin.json", &m);
    let valid = run_cli_json(root, &validate, &[]).await;
    assert_eq!(valid["executed"], false);
    assert_eq!(valid["optional"], m["optional"]);
    assert_eq!(valid["plugin_api"], m["plugin_api"]);

    // A host capability still needs a matching runtime.
    m["runtime"] = json!({"kind":"declarative"});
    write(&dir, "mixin-plugin.json", &m);
    rejected(
        root,
        &["plugin", "validate", path],
        "missing_capability: host.log@1",
    )
    .await;

    m["schema_version"] = json!(1);
    m["plugin_api"] = json!("ignored");
    write(&dir, "mixin-plugin.json", &m);
    let legacy = run_cli_json(root, &validate, &[]).await;
    assert_eq!(legacy["manifest_schema"], 1);
    assert!(legacy["plugin_api"].is_null());
    assert_eq!(legacy["executed"], false);
    assert!(!root.join("native-plugins/state.json").exists());
}

#[tokio::test]
async fn required_refresh_needs_a_declared_key_before_it_can_be_granted() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let path = dir.to_str().unwrap();
    let validate = ["plugin", "validate", path, "--json"];
    let mut m = manifest("refresh-check");
    m["requires"] = json!(["auth.refresh@1"]);
    m["permissions"] = json!({"secrets":"own_namespace"});
    write(&dir, "mixin-plugin.json", &m);
    rejected(root, &validate, "missing_capability: auth.refresh@1").await;

    m["permissions"]["credentials"] = json!({"auth.refresh":[]});
    write(&dir, "mixin-plugin.json", &m);
    rejected(
        root,
        &validate,
        r#"permissions.credentials["auth.refresh"]"#,
    )
    .await;
    fs::write(dir.join("main.mjs"), FIXTURE).unwrap();
    rejected(
        root,
        &["plugin", "plan", path, "--json"],
        "missing_capability: auth.refresh@1",
    )
    .await;

    m["settings_schema"] = json!([{"key":"session","label":"Session","kind":"secret"}]);
    m["permissions"]["credentials"]["auth.refresh"] = json!(["session"]);
    write(&dir, "mixin-plugin.json", &m);
    assert_eq!(run_cli_json(root, &validate, &[]).await["executed"], false);
    rejected(
        root,
        &["plugin", "install", path, "--grant", "auth.refresh@1"],
        "requires an explicit --grant-credential auth.refresh:KEY",
    )
    .await;
}

#[tokio::test]
async fn optional_auth_status_checks_the_key_for_each_method() {
    for (credentials, refresh, browser) in [
        (
            json!({"auth.complete":["session"]}),
            "unsupported",
            "not_granted",
        ),
        (
            json!({"auth.refresh":["session"],"auth.complete":[]}),
            "not_granted",
            "unsupported",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join("src");
        fs::create_dir(&dir).unwrap();
        let path = dir.to_str().unwrap();
        let mut m = manifest("optional-auth");
        m["optional"] = json!(["auth.refresh@1", "auth.browser@1"]);
        m["settings_schema"] = json!([{"key":"session","label":"Session","kind":"secret"}]);
        m["permissions"] = json!({
            "secrets":"own_namespace", "auth_origins":["https://login.example.invalid"],
            "credentials":credentials
        });
        write(&dir, "mixin-plugin.json", &m);
        fs::write(dir.join("main.mjs"), FIXTURE).unwrap();
        let valid = run_cli_json(root, &["plugin", "validate", path, "--json"], &[]).await;
        assert_eq!(valid["optional"], m["optional"]);
        run_cli_json(
            root,
            &["plugin", "install", path, "--grant", "ui.view@1", "--json"],
            &[],
        )
        .await;
        let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
        let unavailable = &status["plugins"][0]["unavailable_optional"];
        assert_eq!(unavailable["auth.refresh@1"], refresh);
        assert_eq!(unavailable["auth.browser@1"], browser);
    }
}

const PROVIDER_SCOPES: [&str; 8] = [
    "auth.browser@1",
    "auth.interactive@1",
    "auth.checkin@1",
    "auth.calls@1",
    "auth.actions@1",
    "auth.import@1",
    "provider.account_pool@1",
    "host.reports.accounts@1",
];

fn provider_scopes(complete: bool) -> Value {
    // Browser login and account reporting already have a key. Their missing
    // prerequisites are the HTTPS origin and a reporting capability respectively.
    let keys = if complete {
        json!(["session"])
    } else {
        json!([])
    };
    let mut m = json!({
        "schema_version":2, "plugin_api":{"major":1,"min_minor":1,"max_minor":1},
        "id":"scope-check", "name":"Scope check", "version":"1.0.0",
        "description":"Local provider fixture", "kinds":["provider"],
        "runtime":{"kind":"node_stdio","entry":"main.mjs"},
        "requires":["provider.http@1"], "optional":PROVIDER_SCOPES,
        "capabilities":{"provider":{
            "provider_id":"fixture", "display_name":"Fixture", "credential_purpose":"session",
            "base_url":"https://api.example.invalid/v1"
        }},
        "settings_schema":[{"key":"session","label":"Session","kind":"secret"}],
        "permissions":{
            "secrets":"own_namespace", "upstream_origins":["https://api.example.invalid"],
            "credentials":{
                "auth.refresh":["session"], "auth.complete":["session"], "auth.callback":["session"],
                "auth.checkin":keys, "auth.calls":keys, "auth.action":keys, "auth.import":keys,
                "provider.account_pool":keys, "host.reports.accounts":["session"]
            }
        }
    });
    if complete {
        m["permissions"]["auth_origins"] = json!(["https://login.example.invalid"]);
        m["optional"]
            .as_array_mut()
            .unwrap()
            .push(json!("host.models.tag@1"));
    }
    m
}

#[tokio::test]
async fn required_provider_scopes_report_missing_declarations_before_grants() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let path = dir.to_str().unwrap();
    let validate = ["--json-errors", "plugin", "validate", path, "--json"];
    let mut required = vec!["provider.http@1"];
    required.extend(PROVIDER_SCOPES);
    let mut m = provider_scopes(false);
    m["requires"] = json!(required);
    m["optional"] = json!([]);
    write(&dir, "mixin-plugin.json", &m);
    let out = run_cli_output(root, &validate, &[]).await;
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    let envelope: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains("missing_capability:"), "{message}");
    for cap in PROVIDER_SCOPES {
        assert!(message.contains(cap), "{message}");
    }
    assert!(message.contains("permissions.auth_origins"), "{message}");
    assert!(
        message.contains(r#"permissions.credentials["auth.checkin"]"#),
        "{message}"
    );
    assert!(message.contains("host.models.tag@1"), "{message}");

    let mut m = provider_scopes(true);
    m["requires"] = json!(required);
    m["optional"] = json!(["host.models.tag@1"]);
    write(&dir, "mixin-plugin.json", &m);
    assert_eq!(run_cli_json(root, &validate, &[]).await["executed"], false);
    fs::write(dir.join("main.mjs"), REV_FIXTURE).unwrap();
    // The optional report can be granted, but the minimum plan has not granted it.
    rejected(
        root,
        &["plugin", "plan", path, "--json"],
        "account-scoped reporting requires a reporting grant",
    )
    .await;
}

#[tokio::test]
async fn optional_provider_scopes_still_validate_supplied_origins_and_keys() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let validate = ["plugin", "validate", dir.to_str().unwrap()];
    let mut m = provider_scopes(false);
    m["permissions"]["auth_origins"] = json!(["http://login.example.invalid"]);
    write(&dir, "mixin-plugin.json", &m);
    rejected(root, &validate, "browser auth requires HTTPS").await;

    m["permissions"]["auth_origins"] = json!([]);
    m["permissions"]["credentials"]["auth.checkin"] = json!(["unknown"]);
    write(&dir, "mixin-plugin.json", &m);
    rejected(
        root,
        &validate,
        "credentials must be declared secret settings",
    )
    .await;

    m["permissions"]["credentials"]["auth.checkin"] = json!([]);
    m["optional"]
        .as_array_mut()
        .unwrap()
        .retain(|cap| cap != "auth.checkin@1");
    write(&dir, "mixin-plugin.json", &m);
    rejected(
        root,
        &validate,
        "credentials require a provider and declared auth.checkin@1",
    )
    .await;
}

#[tokio::test]
async fn optional_provider_scopes_distinguish_missing_declarations_from_missing_grants() {
    for (complete, expected) in [(false, "unsupported"), (true, "not_granted")] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join("src");
        fs::create_dir(&dir).unwrap();
        let path = dir.to_str().unwrap();
        let m = provider_scopes(complete);
        write(&dir, "mixin-plugin.json", &m);
        fs::write(dir.join("main.mjs"), REV_FIXTURE).unwrap();
        let valid = run_cli_json(root, &["plugin", "validate", path, "--json"], &[]).await;
        assert_eq!(valid["optional"], m["optional"]);
        run_cli_json(
            root,
            &[
                "plugin",
                "install",
                path,
                "--grant",
                "provider.http@1",
                "--grant-origin",
                "https://api.example.invalid",
                "--json",
            ],
            &[],
        )
        .await;
        let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
        let unavailable = &status["plugins"][0]["unavailable_optional"];
        for cap in PROVIDER_SCOPES {
            assert_eq!(unavailable[cap], expected, "{cap}");
        }
    }
}

#[tokio::test]
async fn staged_negotiation_optional_grants_and_legacy_first_frame() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let path = dir.to_str().unwrap();
    let mut m = manifest("neg-fixture");
    m["optional"] = json!([
        "unknown.future@1",
        "ui.action@1",
        "host.log@1",
        "ui.target@1"
    ]);
    write(&dir, "mixin-plugin.json", &m);
    fs::write(dir.join("main.mjs"), FIXTURE).unwrap();
    let interface = run_cli_json(root, &["interface", "--json"], &[]).await;
    assert_eq!(
        interface["plugin_platform"]["plugin_apis"],
        json!([{"major":1,"minor":0},{"major":1,"minor":1}])
    );
    assert_eq!(
        interface["plugin_platform"]["manifest_schemas"],
        json!([1, 2])
    );
    let validation = run_cli_json(root, &["plugin", "validate", path, "--json"], &[]).await;
    assert_eq!(validation["executed"], false);
    rejected(root, &["plugin", "install", path], "permission_denied").await;
    let install = [
        "plugin",
        "install",
        path,
        "--grant",
        "ui.view@1",
        "--grant",
        "ui.action@1",
        "--json",
    ];
    let installed = run_cli_json(root, &install, &[]).await;
    assert_eq!(installed["activation"]["accepted"], json!(["ui.view@1"]));
    assert_eq!(installed["plugin_api"], json!({"major":1,"minor":0}));
    let rev = installed["activation"]["install_revision"].clone();
    let view = ["plugin", "view", "neg-fixture", "--json"];
    let result = run_cli_json(root, &view, &[]).await;
    assert_eq!(
        result["blocks"][0]["body"],
        r#"["slot","supported_blocks"]"#
    );
    rejected(
        root,
        &["plugin", "view", "neg-fixture", "--slot", "dashboard_card"],
        "inactive UI slot",
    )
    .await;
    rejected(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "neg-fixture",
            "--action",
            "refresh_models",
        ],
        "permission_denied",
    )
    .await;
    fs::write(
        dir.join("main.mjs"),
        FIXTURE.replace("api:p.api", "api:{major:2,minor:0}"),
    )
    .unwrap();
    rejected(root, &install, "unsupported_version").await;
    m["requires"] = json!(["future.needed@1"]);
    write(&dir, "mixin-plugin.json", &m);
    rejected(root, &["plugin", "install", path], "missing_capability").await;
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    assert_eq!(status["plugins"][0]["activation"]["install_revision"], rev);
    assert_eq!(run_cli_json(root, &view, &[]).await["title"], "negotiated");
    assert_eq!(
        status["plugins"][0]["unavailable_optional"]["unknown.future@1"],
        "unsupported"
    );
    assert_eq!(
        status["plugins"][0]["unavailable_optional"]["ui.action@1"],
        "declined"
    );
    assert_eq!(
        status["plugins"][0]["unavailable_optional"]["host.log@1"],
        "unsupported"
    );
    assert_eq!(
        status["plugins"][0]["unavailable_optional"]["ui.target@1"],
        "not_granted"
    );
    write(&dir, "mixin-plugin.json", &manifest("neg-fixture"));
    fs::write(dir.join("main.mjs"), FIXTURE).unwrap();
    let updated = run_cli_json(root, &["plugin", "update", "neg-fixture", "--json"], &[]).await;
    assert_ne!(updated["activation"]["install_revision"], rev);
    assert_eq!(
        updated["activation"]["offered"],
        installed["activation"]["offered"]
    );
    let logs = run_cli_json(root, &["plugin", "logs", "neg-fixture", "--json"], &[]).await;
    assert_eq!(logs.as_array().unwrap().len(), 2);
    assert!(
        logs.as_array()
            .unwrap()
            .iter()
            .all(|e| e.as_object().unwrap().len() == 2)
    );
    let mut custom = manifest("action-input");
    custom["ui"]["actions"][0]["input_schema"] = json!({"type":"object","properties":{"limit":{"type":"integer"}},"required":["limit"],"additionalProperties":false});
    write(&dir, "mixin-plugin.json", &custom);
    fs::write(dir.join("main.mjs"),FIXTURE.replace("p.offered.filter(c=>c!==\"ui.action@1\")","p.offered").replace("if(method===\"ui.render\")","if(method===\"action.run\")result={ok:true,message:'echo',data:p.input.input}; if(method===\"ui.render\")")).unwrap();
    run_cli_json(root, &install, &[]).await;
    let action = [
        "plugin",
        "action",
        "--id",
        "action-input",
        "--action",
        "refresh_models",
    ];
    rejected(root, &action, "invalid_input").await;
    rejected(
        root,
        &[&action[..], &["--params-json", r#"{"limit":"bad"}"#]].concat(),
        "invalid_input",
    )
    .await;
    let good = run_cli_json(
        root,
        &[&action[..], &["--params-json", r#"{"limit":3}"#, "--json"]].concat(),
        &[],
    )
    .await;
    assert_eq!(good["data"]["limit"], 3);
    // Schema 1 ignored extension names. Its first business call still receives the original envelope.
    m["id"] = json!("legacy-fixture");
    m["schema_version"] = json!(1);
    m["plugin_api"] = json!("uninterpreted");
    m["version"] = json!("legacy");
    write(&dir, "mixin-plugin.json", &m);
    fs::write(dir.join("main.mjs"),r#"import readline from 'node:readline';for await (const line of readline.createInterface({input:process.stdin})){const {id,method,params}=JSON.parse(line);console.log(JSON.stringify({jsonrpc:'2.0',id,result:{plugin_id:'legacy-fixture',title:method==='ui.render'&&params.secrets&&params.payload?'legacy':'wrong'}}));}"#).unwrap();
    run_cli_json(root, &["plugin", "install", path, "--json"], &[]).await;
    assert_eq!(
        run_cli_json(root, &["plugin", "view", "legacy-fixture", "--json"], &[]).await["title"],
        "legacy"
    );
}
#[tokio::test]
async fn plan_identifies_only_the_upstream_origins_needed_for_install() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let path = dir.to_str().unwrap();
    let mut m = manifest("origin-fixture");
    m["kinds"] = json!(["provider"]);
    m["capabilities"] = json!({"provider":{
        "provider_id":"fixture", "display_name":"Fixture", "protocol":"openai_chat",
        "base_url":"https://api.example.test/v2", "api_path":"/chat/completions"
    }});
    m["requires"] = json!([
        "provider.http@1",
        "extensions.plan@1",
        "task.interval@1",
        "service.read@1"
    ]);
    m["extensions"] = json!([{
        "type":"interval@1", "id":"status", "seconds":60, "fetch_json":"https://status.example.test/health"
    }]);
    m["permissions"] = json!({
        "upstream_origins":["https://optional.example.test", "https://API.example.test:443/", "https://status.example.test"],
        "auth_origins":["https://optional.example.test"]
    });
    write(&dir, "mixin-plugin.json", &m);
    fs::write(dir.join("main.mjs"), FIXTURE).unwrap();

    let plan = run_cli_json(root, &["plugin", "plan", path, "--json"], &[]).await;
    assert_eq!(
        plan["required_upstream_origins"],
        json!([
            "https://API.example.test:443/",
            "https://status.example.test"
        ])
    );
    let mut args = vec![
        "plugin",
        "install",
        path,
        "--json",
        "--approve-plan",
        plan["plan_digest"].as_str().unwrap(),
        "--grant-scope",
        "status",
    ];
    for cap in plan["requires"].as_array().unwrap() {
        args.extend(["--grant", cap.as_str().unwrap()]);
    }
    rejected(root, &args, "--grant-origin").await;
    for origin in plan["required_upstream_origins"].as_array().unwrap() {
        args.extend(["--grant-origin", origin.as_str().unwrap()]);
    }
    let installed = run_cli_json(root, &args, &[]).await;
    assert_eq!(
        installed["activation"]["upstream_origins"],
        json!(["https://api.example.test", "https://status.example.test"])
    );
    assert_eq!(installed["activation"]["auth_origins"], json!([]));
}

#[tokio::test]
async fn plan_recommends_one_complete_browser_session_for_the_default_provider() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let path = dir.to_str().unwrap();
    let session = "session_{region}";
    let site = "https://account.example.test";
    let other = "https://other.example.test";
    let api = "https://api.example.test";
    let mut m = manifest("login-fixture");
    m["kinds"] = json!(["provider"]);
    m["capabilities"] = json!({"provider":{
        "provider_id":"fixture", "display_name":"Fixture", "base_url":api,
        "supports_auth_login":true, "supports_quota":true, "credential_purpose":session,
        "website_url":"https://ACCOUNT.example.test:443/profile"
    }});
    m["requires"] = json!(["provider.http@1", "provider.selected_credential@1"]);
    m["optional"] = json!([
        "auth.browser@1",
        "auth.refresh@1",
        "ui.action@1",
        "ui.view@1",
        "unknown.future@1"
    ]);
    m["settings_schema"] = json!([
        {"key":"region","label":"Region","kind":"select","default":"home",
         "options":[{"value":"home","label":"Home"},{"value":"away","label":"Away"}]},
        {"key":"session_home","label":"Home session","kind":"secret"},
        {"key":"session_away","label":"Away session","kind":"secret"},
        {"key":"api_key","label":"Key","kind":"secret"}
    ]);
    m["ui"]["actions"] = json!([
        {"id":"sign-in","label":"Sign in","primary":true,
         "binding":{"kind":"auth_browser","purpose":session,"post_sync_models":true}},
        {"id":"renew","label":"Renew","binding":{"kind":"auth_refresh","purpose":session}},
        {"id":"test_auth","label":"Test"},
        {"id":"refresh_quota","label":"Quota"},
        {"id":"daily_checkin","label":"Check in"},
        {"id":"custom","label":"Custom"}
    ]);
    m["permissions"] = json!({
        "secrets":"own_namespace", "upstream_origins":[other, api, site], "auth_origins":[other, site],
        "credentials":{"auth.complete":[session], "auth.refresh":[session],
            "provider.prepare_request":["api_key",session], "provider.list_models":["api_key",session],
            "provider.fetch_quota":[session],"action.run/custom":[session],
            "action.run/test_auth":["api_key",session],"action.run/refresh_quota":[session],
            "action.run/daily_checkin":[session]}
    });
    write(&dir, "mixin-plugin.json", &m);
    fs::write(
        dir.join("main.mjs"),
        FIXTURE.replace("p.offered.filter(c=>c!==\"ui.action@1\")", "p.offered"),
    )
    .unwrap();

    let plan = run_cli_json(root, &["plugin", "plan", path, "--json"], &[]).await;
    assert_eq!(plan["executed"], false);
    let recommended = &plan["recommended_grants"];
    assert_eq!(recommended["grant-auth-origin"], json!([site]));
    let mut args = vec![
        "plugin",
        "install",
        path,
        "--json",
        "--approve-plan",
        plan["plan_digest"].as_str().unwrap(),
    ];
    for (flag, values) in [
        ("--grant", &plan["requires"]),
        ("--grant-origin", &plan["required_upstream_origins"]),
        ("--grant", &recommended["grant"]),
        ("--grant-origin", &recommended["grant-origin"]),
        ("--grant-credential", &recommended["grant-credential"]),
    ] {
        for value in values.as_array().unwrap() {
            // An existing browser installation has not approved action credentials yet.
            let value = value.as_str().unwrap();
            if !value.starts_with("action.run/") {
                args.extend([flag, value]);
            }
        }
    }
    rejected(root, &args, "browser auth requires --grant-auth-origin").await;
    args.extend([
        "--grant-auth-origin",
        recommended["grant-auth-origin"][0].as_str().unwrap(),
    ]);
    let installed = run_cli_json(root, &args, &[]).await;
    let activation = &installed["activation"];
    assert_eq!(activation["auth_origins"], json!([site]));
    assert_eq!(activation["upstream_origins"], json!([site, api]));
    assert_eq!(
        activation["credentials"],
        json!({
            "auth.complete":[session], "auth.refresh":[session], "provider.prepare_request":[session],
            "provider.list_models":[session], "provider.fetch_quota":[session]
        })
    );
    assert_eq!(
        activation["accepted"],
        json!([
            "auth.browser@1",
            "auth.refresh@1",
            "provider.http@1",
            "provider.selected_credential@1",
            "ui.action@1",
            "ui.view@1"
        ])
    );

    let disabled = common::tokio_cli(root)
        .args(["--no-tui", "provider", "disable", "plugin-fixture"])
        .output()
        .await
        .unwrap();
    assert!(disabled.status.success(), "{disabled:?}");
    let update = run_cli_json(
        root,
        &["plugin", "plan", "--update", "login-fixture", "--json"],
        &[],
    )
    .await;
    assert_eq!(&update["recommended_grants"], recommended);
    let mut args = vec![
        "plugin",
        "update",
        "login-fixture",
        "--json",
        "--approve-plan",
        update["plan_digest"].as_str().unwrap(),
    ];
    for spec in update["recommended_grants"]["grant-credential"]
        .as_array()
        .unwrap()
    {
        args.extend(["--grant-credential", spec.as_str().unwrap()]);
    }
    let updated = run_cli_json(root, &args, &[]).await;
    assert_eq!(updated["enabled"], true);
    let providers = run_cli_json(root, &["provider", "list", "--json"], &[]).await;
    let provider = providers["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "plugin-fixture")
        .unwrap();
    assert_eq!(provider["enabled"], false);
    let mut expected = activation["credentials"].clone();
    for action in ["test_auth", "refresh_quota", "daily_checkin"] {
        expected[format!("action.run/{action}")] = json!([session]);
    }
    assert_eq!(updated["activation"]["credentials"], expected);
}

#[tokio::test]
async fn provider_replays_pristine_body_after_401() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let capture = Arc::new(Mutex::new(Vec::<Value>::new()));
    let state = capture.clone();
    let addr=spawn_router(Router::new().route("/v1/fixture/model-chat",post(move|Json(body):Json<Value>|{
        let state=state.clone();async move{
            let streaming=body["stream"]==true; let n={let mut log=state.lock().unwrap();log.push(body);log.len()};
            if n==1 {return StatusCode::UNAUTHORIZED.into_response()}
            if !streaming {return Json(json!({"model":"m1","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]})).into_response()}
            let data="data: {\"id\":\"1\",\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            ([(axum::http::header::CONTENT_TYPE,"text/event-stream")],data).into_response()
        }
    }))).await;
    let url = format!("http://{addr}");
    let mut m = manifest("retry-fixture");
    m["kinds"] = json!(["provider", "observer", "probe"]);
    m["capabilities"] = json!({"provider":{"provider_id":"retry","display_name":"Retry","protocol":"openai_chat","base_url":format!("{url}/v1"),"api_path":"/chat/completions"}});
    m["requires"] = json!(["provider.http@1", "probe.active@1"]);
    m["optional"] = json!(["observer.health@1", "provider.wire_policy@1"]);
    m["capabilities"]["hooks"] = json!(["on_turn_finished"]);
    m["capabilities"]["probe"] = json!({"enabled":true,"max_daily_probes":2});
    m["permissions"] = json!({"upstream_origins":[url]});
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    write(&dir, "mixin-plugin.json", &m);
    fs::write(dir.join("main.mjs"), FIXTURE).unwrap();
    let path = dir.to_str().unwrap();
    rejected(
        root,
        &[
            "plugin",
            "install",
            path,
            "--grant",
            "provider.http@1",
            "--grant",
            "probe.active@1",
        ],
        "--grant-origin",
    )
    .await;
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            path,
            "--grant",
            "provider.http@1",
            "--grant",
            "observer.health@1",
            "--grant",
            "provider.wire_policy@1",
            "--grant",
            "probe.active@1",
            "--grant-origin",
            &url,
            "--json",
        ],
        &[],
    )
    .await;
    let path = root.join("config.json");
    let stored = load_stored_config_from_path(&path).unwrap().unwrap();
    let observer = root.join("usage-observer");
    fs::create_dir(&observer).unwrap();
    let mut m = manifest("usage-observer");
    m["requires"] = json!([
        "extensions.plan@1",
        "observe.attempt@1",
        "observe.turn@1",
        "state.own@1",
        "metrics.own@1"
    ]);
    m["extensions"] = json!([
        {"type":"subscription@1","id":"attempts","event":"attempt.finished","fields":["count","outcome.error"],"handler":true},
        {"type":"subscription@1","id":"turns","event":"turn.finished","fields":["count"]},
        {"type":"counter@1","id":"calls","from":"attempts","sum":"count"},
        {"type":"counter@1","id":"failed","from":"attempts","sum":"outcome.error"},
        {"type":"counter@1","id":"completed","from":"turns","sum":"count"},
        {"type":"state@1","id":"history","version":1}
    ]);
    write(&observer, "mixin-plugin.json", &m);
    fs::write(observer.join("main.mjs"), FIXTURE).unwrap();
    let source = observer.to_str().unwrap();
    let plan = run_cli_json(root, &["plugin", "plan", source, "--json"], &[]).await;
    let mut install = vec![
        "plugin",
        "install",
        source,
        "--approve-plan",
        plan["plan_digest"].as_str().unwrap(),
        "--json",
    ];
    for cap in m["requires"].as_array().unwrap() {
        install.extend(["--grant", cap.as_str().unwrap()]);
    }
    for ext in m["extensions"].as_array().unwrap() {
        install.extend(["--grant-scope", ext["id"].as_str().unwrap()]);
    }
    run_cli_json(root, &install, &[]).await;
    let router = build_test_router_with_config_path(gateway_config_from(stored), &path);
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":"m1-plugin-retry","input":"hello","stream":true}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    {
        let seen = capture.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["first_only"], true);
        assert_eq!(seen[1]["refreshed"], true);
        assert!(seen[1].get("first_only").is_none());
        assert_eq!(seen[0]["messages"], seen[1]["messages"]);
    }
    let plugin_root = root.join("native-plugins");
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let rows = codex_mixin::plugin_host::load_health_records(&plugin_root).unwrap();
            if let Some(r) = rows.iter().find(|r| r.signals == ["fixture_observer"]) {
                assert_eq!(r.provider_id, "plugin-retry");
                assert_eq!(r.model_id, "m1");
                assert_eq!(r.expires_at_ms - r.updated_at_ms, 3_600_000);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("host-bound negotiated observer");
    let query = ["plugin", "query", "usage-observer", "--json"];
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let result = run_cli_json(root, &query, &[]).await;
            if result["finalized"] == 3 {
                assert_eq!(
                    result["values"],
                    json!({"calls":2,"failed":1,"completed":1})
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("both attempts and one turn");
    for version in [2, 3] {
        m["extensions"][5]["version"] = json!(version);
        m["version"] = json!(format!("{version}.0.0"));
        write(&observer, "mixin-plugin.json", &m);
        let plan = run_cli_json(
            root,
            &["plugin", "plan", "--update", "usage-observer", "--json"],
            &[],
        )
        .await;
        let update = [
            "plugin",
            "update",
            "usage-observer",
            "--approve-plan",
            plan["plan_digest"].as_str().unwrap(),
            "--grant-scope",
            "history",
            "--json",
        ];
        if version == 2 {
            run_cli_json(root, &update, &[]).await;
        } else {
            rejected(root, &update, "stale extension state").await;
        }
    }
    let installed: Value = serde_json::from_slice(
        &fs::read(plugin_root.join("installed/usage-observer/mixin-plugin.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(installed["version"], "2.0.0");
    let result = run_cli_json(root, &query, &[]).await;
    assert_eq!(result["values"]["calls"], 2);
    let mut snapshots = fs::read_dir(plugin_root.join("extensions"))
        .unwrap()
        .map(|e| {
            let data: Value =
                serde_json::from_slice(&fs::read(e.unwrap().path()).unwrap()).unwrap();
            (data["version"].as_u64().unwrap(), data["state"].clone())
        })
        .collect::<Vec<_>>();
    snapshots.sort_by_key(|(version, _)| *version);
    assert_eq!(snapshots, vec![(1, json!(2)), (2, json!({"previous":2}))]);
    let result = run_cli_json(
        root,
        &[
            "plugin",
            "probe",
            "--id",
            "retry-fixture",
            "--provider",
            "plugin-retry",
            "--model",
            "m1",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(result["message"], "fixture result");
    assert_eq!(result["health_updates"][0]["plugin_id"], "retry-fixture");
}
#[tokio::test]
async fn declarative_native_messages_masks_both_wire_views_and_rejects_opaque_when_required() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let mut m = manifest("native-mask");
    m["runtime"] = json!({"kind":"declarative"});
    m["kinds"] = json!(["middleware"]);
    m["requires"] = json!(["declarative.rules@1"]);
    m["permissions"] = json!({"read_body":true,"mutate_body":true});
    m["declarative"] = json!({"redaction_rules":[{"id":"fixture","label":"sample","kind_tag":"TEST","pattern":"SAMPLE_LITERAL","action":"mask_permanent","enabled":true}]});
    write(&dir, "mixin-plugin.json", &m);
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            dir.to_str().unwrap(),
            "--grant",
            "declarative.rules@1",
            "--json",
        ],
        &[],
    )
    .await;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let c = captured.clone();
    let addr = spawn_router(Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let c = c.clone();
            async move {
                c.lock().unwrap().push(body);
                (StatusCode::BAD_REQUEST, "fixture accepted input")
            }
        }),
    ))
    .await;
    let mut p = ProviderPreset::Custom.create("fixture", "local-fixture-only");
    p.protocol = ProviderProtocol::AnthropicMessages;
    p.base_url = format!("http://{addr}");
    p.api_path = "/v1/messages".into();
    p.model_source = ProviderModelSource::Static;
    p.selected_models = vec!["m1".into()];
    p.cached_models = vec![ProviderModel {
        id: "m1".into(),
        ..Default::default()
    }];
    let router = build_test_router_with_config_path(
        gateway_config_from(StoredGatewayConfig {
            providers: vec![p],
            ..Default::default()
        }),
        &root.join("config.json"),
    );
    let mut body = json!({"model":"m1-fixture","max_tokens":30,"messages":[{"role":"user","content":"SAMPLE_LITERAL"}],"system":"SAMPLE_LITERAL"});
    async fn post_message(router: Router, body: &Value) -> (StatusCode, String) {
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/messages")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        (
            status,
            String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
                .into(),
        )
    }
    let got = post_message(router.clone(), &body).await;
    {
        let seen = captured.lock().unwrap();
        assert_eq!(seen.len(), 1, "{got:?}");
        assert!(!seen[0].to_string().contains("SAMPLE_LITERAL"));
        assert!(seen[0].get("system").is_some());
    }
    body["tools"] = json!([{"type":"web_search_20250305","name":"web_search"}]);
    let (status, error) = post_message(router, &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error.contains("active plugin policy"));
    assert_eq!(captured.lock().unwrap().len(), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn browser_and_refresh_keep_host_revision_and_never_print_the_credential() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("package");
    fs::create_dir(&dir).unwrap();
    // Fake OS launcher, never opens a browser or contacts an identity provider.
    let bin = root.join("fixture-bin");
    fs::create_dir(&bin).unwrap();
    let opener = bin.join("xdg-open");
    fs::write(&opener, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&opener, fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let env = [("PATH", path.as_str())];
    let mut m = manifest("auth-fixture");
    m["requires"] = json!(["auth.browser@1", "auth.refresh@1"]);
    m["optional"] = json!([]);
    m["permissions"] = json!({"secrets":"own_namespace","auth_origins":["https://login.example.invalid"],"credentials":{"auth.complete":["account"],"auth.refresh":["account"]}});
    m["settings_schema"] = json!([{"key":"account","label":"Account","kind":"secret"}]);
    m["ui"] = json!({"actions":[
        {"id":"open-demo","label":"Sign in","binding":{"kind":"auth_browser","purpose":"account","post_sync_models":true}},
        {"id":"renew-demo","label":"Renew","binding":{"kind":"auth_refresh","purpose":"account"}}]});
    write(&dir, "mixin-plugin.json", &m);
    fs::write(dir.join("main.mjs"),r#"
import readline from 'node:readline';let initial;
for await(const line of readline.createInterface({input:process.stdin})){
 const {id,method,params:p}=JSON.parse(line);let result,error;
 if(method==='plugin.handshake')result={api:p.api,accepted:p.offered};
 if(method==='auth.begin'){initial=p.input.credential_revision;result={authorization_url:'https://login.example.invalid/demo',state:'one',expires_at_ms:Date.now()+60000};}
 if(method==='auth.complete' && initial===p.input.credential_revision && !p.credentials && p.input.state==='one')
   result={credential_update:{key:'account',value:'FAKE-PRIVATE-FIRST',expected_revision:initial,expires_at_ms:Date.now()+600000}};
 if(method==='auth.refresh' && p.credentials.account==='FAKE-PRIVATE-FIRST' && p.input.credential_revision)
   result={credential_update:{key:'account',value:'FAKE-PRIVATE-NEXT',expected_revision:p.input.credential_revision}};
 if(!result)error={code:-32001,message:'FAKE-PRIVATE-FIRST',data:{code:'conflict',retryable:true,committed:false,stage:'commit'}};
 console.log(JSON.stringify({jsonrpc:'2.0',id,...(error?{error}:{result})}));
}"#).unwrap();
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            dir.to_str().unwrap(),
            "--grant",
            "auth.browser@1",
            "--grant",
            "auth.refresh@1",
            "--grant-auth-origin",
            "https://login.example.invalid",
            "--grant-credential",
            "auth.complete:account",
            "--grant-credential",
            "auth.refresh:account",
            "--json",
        ],
        &env,
    )
    .await;
    let result = run_cli_json(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "auth-fixture",
            "--action",
            "open-demo",
            "--json",
        ],
        &env,
    )
    .await;
    assert_eq!(result["data"]["committed"], true);
    assert_eq!(result["data"]["stage"], "sync_pending");
    assert!(!result.to_string().contains("FAKE-PRIVATE"));
    let r = run_cli_json(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "auth-fixture",
            "--action",
            "renew-demo",
            "--json",
        ],
        &env,
    )
    .await;
    assert!(r["ok"] == true && !r.to_string().contains("FAKE-PRIVATE"));
    let out = common::tokio_cli(root)
        .args([
            "--no-tui",
            "plugin",
            "action",
            "--id",
            "auth-fixture",
            "--action",
            "renew-demo",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    let errs = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!errs.contains("FAKE-PRIVATE"));
    assert!(errs.contains("conflict"), "{errs}");
    let plugin_root = root.join("native-plugins");
    let stored =
        codex_mixin::plugin_host::load_plugin_secrets(&plugin_root, "auth-fixture").unwrap();
    assert_eq!(stored["account"], "FAKE-PRIVATE-NEXT");
    let loaded = codex_mixin::plugin_host::load_plugin(&plugin_root, "auth-fixture").unwrap();
    let before = codex_mixin::plugin_host::store::credential_snapshot(
        &plugin_root,
        "auth-fixture",
        "account",
    )
    .unwrap();
    codex_mixin::plugin_host::update_plugin_secrets(&plugin_root, "auth-fixture", |map| {
        map.insert("account".into(), "USER-REPLACEMENT".into());
        true
    })
    .unwrap();
    let old = json!({"credential_update":{"key":"account","value":"FAKE-STALE","expected_revision":before.revision}});
    assert!(
        codex_mixin::plugin_host::store::commit_credential(
            &plugin_root,
            &loaded,
            "account",
            "auth.complete",
            &before,
            old,
            u64::MAX
        )
        .is_err()
    );
    assert_eq!(
        codex_mixin::plugin_host::load_plugin_secrets(&plugin_root, "auth-fixture").unwrap()["account"],
        "USER-REPLACEMENT"
    );
}

#[tokio::test]
async fn shipped_hello_package_retains_legacy_interface() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("skills/mixin-plugin-development/assets/hello-mixin");
    let before = run_cli_json(root, &["interface", "--json"], &[]).await;
    assert_eq!(before["plugin_platform"]["manifest_schemas"], json!([1, 2]));
    let plugin = run_cli_json(
        root,
        &["plugin", "install", path.to_str().unwrap(), "--json"],
        &[],
    )
    .await;
    assert_eq!(plugin["compatibility"], "experimental_legacy");
    assert!(plugin["plugin_api"].is_null());
    let view = run_cli_json(root, &["plugin", "view", "hello-mixin", "--json"], &[]).await;
    assert_eq!(view["plugin_id"], "hello-mixin");
    let action = run_cli_json(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "hello-mixin",
            "--action",
            "hello",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(action["ok"], true);
}

const REV_FIXTURE: &str = r#"
import readline from 'node:readline';
const pending=new Map();let next=1;let handshake=null;let planCallId=null;
function send(m){process.stdout.write(JSON.stringify(m)+'\n');}
function host(method,params){return new Promise(resolve=>{const id='p:'+(next++);pending.set(id,resolve);send({jsonrpc:'2.0',id,method,params});});}
const declared={implemented_methods:["ui.render","action.run","probe.plan","probe.analyze","provider.list_models","provider.prepare_request"],implemented_actions:["check"]};
readline.createInterface({input:process.stdin}).on('line',async line=>{
  let msg;try{msg=JSON.parse(line);}catch{return;}
  if(!msg.method){const resolve=pending.get(msg.id);if(resolve){pending.delete(msg.id);resolve(msg);}return;}
  const {id,method,params:p}=msg;
  if(method==='plugin.handshake'){
    handshake=p;
    send({jsonrpc:'2.0',id,result:{api:p.api,accepted:p.offered,...declared}});
    return;
  }
  let result,error;
  try{
    if(method==='ui.render'){
      const log=await host('host.log',{call_id:p.call_id,level:'warn',message:'quota_unavailable'});
      const status=await host('host.credentials.status',{call_id:p.call_id,slot:'token'});
      result={title:'rev',blocks:[{type:'text',body:JSON.stringify({host_methods:handshake&&handshake.host_methods,provider_id:p.provider_id,log,status})}]};
    }else if(method==='action.run'){
      const status=await host('host.credentials.status',{call_id:p.call_id,slot:'token'});
      const log=await host('host.log',{call_id:p.call_id,level:'info',message:'SECRET-TOKEN-VALUE leaked?'});
      const unknownMethod=await host('host.http.request',{call_id:p.call_id});
      result={ok:true,message:'checked',data:{status,log,unknownMethod,provider_id:p.provider_id}};
    }else if(method==='probe.plan'){
      planCallId=p.call_id;
      result={challenges:[{id:'basic',prompt:'hello',max_tokens:16}]};
    }else if(method==='probe.analyze'){
      const stale=await host('host.log',{call_id:planCallId,level:'info',message:'late'});
      result={summary:'probed',data:{stale},health_suggestion:{status:'healthy',confidence:1,ttl_secs:10,signals:['rev_probe']}};
    }else if(method==='provider.list_models'){
      result={models:[{id:'m1',display_name:'m1'}]};
    }else if(method==='provider.prepare_request'){
      result={headers:{}};
    }
  }catch(e){error={code:-32000,message:'fixture failure'};}
  send({jsonrpc:'2.0',id,...(error?{error}:{result})});
});
"#;

#[tokio::test]
async fn api_1_1_negotiation_reverse_calls_and_implementation_checks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let addr = spawn_router(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            Json(json!({"model":"m1","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}))
        }),
    ))
    .await;
    let url = format!("http://{addr}");
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let m = json!({
        "schema_version": 2,
        "plugin_api": {"major":1,"min_minor":0,"max_minor":2},
        "id": "rev-fixture", "name": "Rev Fixture", "version": "1.0.0",
        "description": "Local API 1.1 reverse-call fixture",
        "kinds": ["provider", "probe", "tools"],
        "runtime": {"kind":"node_stdio","entry":"main.mjs"},
        "requires": ["provider.http@1","probe.active@1","ui.view@1","ui.action@1","host.log@1","host.credentials.status@1"],
        "optional": [],
        "capabilities": {
            "provider": {"provider_id":"rev","display_name":"Rev","protocol":"openai_chat","base_url":format!("{url}/v1"),"api_path":"/chat/completions"},
            "probe": {"enabled":true,"max_daily_probes":2}
        },
        "permissions": {
            "secrets": "own_namespace",
            "upstream_origins": [url],
            "credentials": {"action.run/check":["token"],"provider.prepare_request":["token"],"provider.list_models":["token"]}
        },
        "settings_schema": [{"key":"token","label":"Token","kind":"secret"}],
        "ui": {"slots":["plugin_detail"],"actions":[{"id":"check","label":"Check"}]}
    });
    write(&dir, "mixin-plugin.json", &m);
    fs::write(dir.join("main.mjs"), REV_FIXTURE).unwrap();
    let path = dir.to_str().unwrap();
    let install: Vec<&str> = vec![
        "plugin",
        "install",
        path,
        "--json",
        "--grant",
        "provider.http@1",
        "--grant",
        "probe.active@1",
        "--grant",
        "ui.view@1",
        "--grant",
        "ui.action@1",
        "--grant",
        "host.log@1",
        "--grant",
        "host.credentials.status@1",
        "--grant-origin",
        url.as_str(),
        "--grant-credential",
        "action.run/check:token",
    ];
    let installed = run_cli_json(root, &install, &[]).await;
    assert_eq!(installed["plugin_api"], json!({"major":1,"minor":1}));
    assert_eq!(installed["activation"]["api"], json!({"major":1,"minor":1}));
    let install_revision = installed["activation"]["install_revision"].clone();
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            "rev-fixture",
            "--secrets-json",
            r#"{"token":"SECRET-TOKEN-VALUE"}"#,
            "--json",
        ],
        &[],
    )
    .await;

    let view = run_cli_json(root, &["plugin", "view", "rev-fixture", "--json"], &[]).await;
    assert_eq!(view["title"], "rev");
    let body: Value = serde_json::from_str(view["blocks"][0]["body"].as_str().unwrap()).unwrap();
    assert_eq!(
        body["host_methods"],
        json!(["host.credentials.status", "host.log"])
    );
    assert_eq!(body["provider_id"], json!("rev"));
    assert!(body["log"]["result"].is_null(), "{body}");
    assert_eq!(body["status"]["error"]["data"]["code"], "permission_denied");

    let action = run_cli_json(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "rev-fixture",
            "--action",
            "check",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(action["ok"], true);
    assert_eq!(action["data"]["provider_id"], json!("rev"));
    assert_eq!(
        action["data"]["status"]["result"],
        json!({"configured": true})
    );
    assert!(action["data"]["log"]["result"].is_null());
    assert_eq!(
        action["data"]["unknownMethod"]["error"]["data"]["code"],
        "missing_capability"
    );

    let probe = run_cli_json(
        root,
        &[
            "plugin",
            "probe",
            "--id",
            "rev-fixture",
            "--provider",
            "plugin-rev",
            "--model",
            "m1",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(probe["message"], "probed");
    assert_eq!(
        probe["data"]["stale"]["error"]["data"]["code"],
        "call_expired"
    );

    let logs = run_cli_json(root, &["plugin", "logs", "rev-fixture", "--json"], &[]).await;
    let entries = logs.as_array().unwrap();
    assert!(
        entries.iter().any(|e| e["stage"] == "plugin_log"
            && e["level"] == "warn"
            && e["code"] == "quota_unavailable"
            && e["method"] == "ui.render"),
        "{logs}"
    );
    assert!(
        entries.iter().any(|e| e["stage"] == "plugin_log"
            && e["level"] == "info"
            && e["code"] == "plugin_log"
            && e["method"] == "action.run"),
        "{logs}"
    );
    assert!(entries.iter().all(|e| e.get("message").is_none()));
    assert!(!logs.to_string().contains("SECRET-TOKEN-VALUE"));

    fs::write(
        dir.join("main.mjs"),
        REV_FIXTURE.replace(",...declared}", "}"),
    )
    .unwrap();
    rejected(
        root,
        &["plugin", "update", "rev-fixture", "--json"],
        "missing_implementation: provider.prepare_request",
    )
    .await;
    fs::write(
        dir.join("main.mjs"),
        REV_FIXTURE.replace("implemented_actions:[\"check\"]", "implemented_actions:[]"),
    )
    .unwrap();
    rejected(
        root,
        &["plugin", "update", "rev-fixture", "--json"],
        "missing_implementation: action.run/check",
    )
    .await;
    let status = run_cli_json(root, &["plugin", "status", "--json"], &[]).await;
    let row = status["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "rev-fixture")
        .unwrap();
    assert_eq!(row["activation"]["install_revision"], install_revision);
    assert_eq!(
        run_cli_json(root, &["plugin", "view", "rev-fixture", "--json"], &[]).await["title"],
        "rev"
    );
}

const USAGE_FIXTURE: &str = r#"
import readline from 'node:readline';
const pending=new Map();let next=1;let handshake=null;
function send(m){process.stdout.write(JSON.stringify(m)+'\n');}
function host(method,params){return new Promise(resolve=>{const id='p:'+(next++);pending.set(id,resolve);send({jsonrpc:'2.0',id,method,params});});}
const declared={implemented_methods:["ui.render","action.run"],implemented_actions:["run"]};
readline.createInterface({input:process.stdin}).on('line',async line=>{
  let msg;try{msg=JSON.parse(line);}catch{return;}
  if(!msg.method){const resolve=pending.get(msg.id);if(resolve){pending.delete(msg.id);resolve(msg);}return;}
  const {id,method,params:p}=msg;
  if(method==='plugin.handshake'){
    handshake=p;
    send({jsonrpc:'2.0',id,result:{api:p.api,accepted:p.offered,...declared}});
    return;
  }
  let result,error;
  try{
    if(method==='ui.render'){
      const read=(period)=>host('host.read',{call_id:p.call_id,name:'usage:summary',params:{period}});
      const today=await read('today');
      const week=await read('7d');
      const month=await read('30d');
      const badName=await host('host.read',{call_id:p.call_id,name:'usage:other',params:{period:'today'}});
      const badPeriod=await host('host.read',{call_id:p.call_id,name:'usage:summary',params:{period:'90d'}});
      const badExtra=await host('host.read',{call_id:p.call_id,name:'usage:summary',params:{period:'today',provider:'x'}});
      const badCall=await host('host.read',{call_id:'stale-call-id',name:'usage:summary',params:{period:'today'}});
      result={title:'usage',blocks:[{type:'text',body:JSON.stringify({host_methods:handshake&&handshake.host_methods,today,week,month,badName,badPeriod,badExtra,badCall})}]};
    }else if(method==='action.run'){
      const summary=await host('host.read',{call_id:p.call_id,name:'usage:summary',params:{period:'today'}});
      const bogus=await host('host.read',{call_id:'not-in-flight',name:'usage:summary',params:{period:'today'}});
      result={ok:true,message:'read',data:{summary,bogus}};
    }
  }catch(e){error={code:-32000,message:'fixture failure'};}
  send({jsonrpc:'2.0',id,...(error?{error}:{result})});
});
"#;

const USAGE_OPTIONAL_FIXTURE: &str = r#"
import readline from 'node:readline';
const pending=new Map();let next=1;let handshake=null;
function send(m){process.stdout.write(JSON.stringify(m)+'\n');}
function host(method,params){return new Promise(resolve=>{const id='p:'+(next++);pending.set(id,resolve);send({jsonrpc:'2.0',id,method,params});});}
readline.createInterface({input:process.stdin}).on('line',async line=>{
  let msg;try{msg=JSON.parse(line);}catch{return;}
  if(!msg.method){const resolve=pending.get(msg.id);if(resolve){pending.delete(msg.id);resolve(msg);}return;}
  const {id,method,params:p}=msg;
  if(method==='plugin.handshake'){
    handshake=p;
    send({jsonrpc:'2.0',id,result:{api:p.api,accepted:p.offered,implemented_methods:['ui.render']}});
    return;
  }
  let result,error;
  try{
    if(method==='ui.render'){
      const read=await host('host.read',{call_id:p.call_id,name:'usage:summary',params:{period:'today'}});
      result={title:'opt',blocks:[{type:'text',body:JSON.stringify({host_methods:handshake&&handshake.host_methods,read})}]};
    }
  }catch(e){error={code:-32000,message:'fixture failure'};}
  send({jsonrpc:'2.0',id,...(error?{error}:{result})});
});
"#;

const USAGE_DAILY_SCHEMA: &str = "
CREATE TABLE token_usage_daily (
    day INTEGER NOT NULL,
    provider_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    request_count INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    cache_creation_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    observed_cache_read_tokens INTEGER NOT NULL,
    observed_uncached_input_tokens INTEGER NOT NULL,
    timing_sample_count INTEGER NOT NULL DEFAULT 0,
    total_ttft_micros INTEGER NOT NULL DEFAULT 0,
    total_generation_micros INTEGER NOT NULL DEFAULT 0,
    timed_output_tokens INTEGER NOT NULL DEFAULT 0,
    total_output_tps REAL NOT NULL DEFAULT 0,
    tps_sample_count INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0,
    estimated_cost_usd REAL,
    unpriced_request_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, provider_id, model_id)
);";

fn utc_day() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        / 86_400_000
}

async fn usage_view(root: &Path, id: &str) -> Value {
    let view = run_cli_json(root, &["plugin", "view", id, "--json"], &[]).await;
    serde_json::from_str(view["blocks"][0]["body"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn api_1_1_host_read_usage_summary_and_permissions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let today = utc_day();
    let day_ms = 86_400_000u64;
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let path = dir.to_str().unwrap();
    let manifest = json!({
        "schema_version": 2,
        "plugin_api": {"major": 1, "min_minor": 0, "max_minor": 1},
        "id": "usage-fixture",
        "name": "Usage Fixture",
        "version": "1.0.0",
        "description": "Local API 1.1 host.read fixture",
        "kinds": ["tools"],
        "runtime": {"kind": "node_stdio", "entry": "main.mjs"},
        "requires": ["ui.view@1", "ui.action@1", "host.read.usage_summary@1"],
        "optional": [],
        "ui": {"slots": ["plugin_detail"], "actions": [{"id": "run", "label": "Run"}]}
    });
    write(&dir, "mixin-plugin.json", &manifest);
    fs::write(dir.join("main.mjs"), USAGE_FIXTURE).unwrap();

    rejected(
        root,
        &[
            "plugin",
            "install",
            path,
            "--json",
            "--grant",
            "ui.view@1",
            "--grant",
            "ui.action@1",
        ],
        "permission_denied: host.read.usage_summary@1 requires explicit --grant",
    )
    .await;

    let old_dir = root.join("old");
    fs::create_dir(&old_dir).unwrap();
    let mut old_manifest = manifest.clone();
    old_manifest["plugin_api"] = json!({"major": 1, "min_minor": 0, "max_minor": 0});
    old_manifest["id"] = json!("usage-old");
    old_manifest["requires"] = json!(["ui.view@1", "host.read.usage_summary@1"]);
    old_manifest["ui"] = json!({"slots": ["plugin_detail"]});
    write(&old_dir, "mixin-plugin.json", &old_manifest);
    fs::write(old_dir.join("main.mjs"), USAGE_OPTIONAL_FIXTURE).unwrap();
    rejected(
        root,
        &[
            "plugin",
            "install",
            old_dir.to_str().unwrap(),
            "--json",
            "--grant",
            "ui.view@1",
            "--grant",
            "host.read.usage_summary@1",
        ],
        "undeclared or unsupported grant: host.read.usage_summary@1",
    )
    .await;
    rejected(
        root,
        &[
            "plugin",
            "install",
            old_dir.to_str().unwrap(),
            "--json",
            "--grant",
            "ui.view@1",
        ],
        "missing_capability: host.read.usage_summary@1",
    )
    .await;

    let installed = run_cli_json(
        root,
        &[
            "plugin",
            "install",
            path,
            "--json",
            "--grant",
            "ui.view@1",
            "--grant",
            "ui.action@1",
            "--grant",
            "host.read.usage_summary@1",
        ],
        &[],
    )
    .await;
    assert_eq!(installed["plugin_api"], json!({"major": 1, "minor": 1}));
    assert_eq!(
        installed["activation"]["accepted"],
        json!(["host.read.usage_summary@1", "ui.action@1", "ui.view@1"])
    );

    let db_path = root.join("usage.sqlite3");
    assert!(!db_path.exists());
    let body = usage_view(root, "usage-fixture").await;
    assert_eq!(body["host_methods"], json!(["host.read"]));
    let empty = &body["today"]["result"];
    assert_eq!(empty["period"], "today");
    assert_eq!(empty["since"], json!(today * day_ms));
    assert_eq!(empty["calls"], 0);
    assert_eq!(empty["errors"], 0);
    assert_eq!(empty["input"], 0);
    assert_eq!(empty["output"], 0);
    assert_eq!(empty["cacheRead"], 0);
    assert!(empty["cost"].is_null(), "{empty}");
    assert_eq!(empty["unpricedRequests"], 0);
    assert_eq!(empty["models"], json!([]));
    assert_eq!(empty["totalModels"], 0);
    assert_eq!(empty["truncated"], false);
    assert!(!db_path.exists(), "host.read must not create the ledger");

    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(USAGE_DAILY_SCHEMA).unwrap();
    let insert = "INSERT INTO token_usage_daily (day, provider_id, model_id, request_count, input_tokens, cache_read_tokens, cache_creation_tokens, output_tokens, observed_cache_read_tokens, observed_uncached_input_tokens, error_count, estimated_cost_usd, unpriced_request_count) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, 0, 0, ?8, ?9, ?10)";
    db.execute(
        insert,
        rusqlite::params![
            today as i64,
            "prov-alpha",
            "model-a",
            3i64,
            100i64,
            20i64,
            50i64,
            1i64,
            0.5f64,
            0i64
        ],
    )
    .unwrap();
    db.execute(
        insert,
        rusqlite::params![
            (today - 1) as i64,
            "prov-beta",
            "model-b",
            2i64,
            40i64,
            0i64,
            10i64,
            2i64,
            None::<f64>,
            2i64
        ],
    )
    .unwrap();
    db.execute(
        insert,
        rusqlite::params![
            (today - 10) as i64,
            "prov-gamma",
            "model-a",
            5i64,
            500i64,
            5i64,
            60i64,
            0i64,
            1.25f64,
            0i64
        ],
    )
    .unwrap();
    drop(db);

    let body = usage_view(root, "usage-fixture").await;
    let raw = body.to_string();
    for hidden in ["prov-alpha", "prov-beta", "prov-gamma"] {
        assert!(!raw.contains(hidden), "{raw}");
    }
    assert_eq!(
        body["today"]["result"],
        json!({
            "period": "today",
            "since": today * day_ms,
            "calls": 3,
            "errors": 1,
            "input": 100,
            "output": 50,
            "cacheRead": 20,
            "cost": 0.5,
            "unpricedRequests": 0,
            "totalModels": 1,
            "truncated": false,
            "models": [{
                "model": "model-a",
                "calls": 3,
                "errors": 1,
                "input": 100,
                "output": 50,
                "cacheRead": 20,
                "cost": 0.5,
                "unpricedRequests": 0
            }]
        }),
        "{body}"
    );
    assert_eq!(
        body["week"]["result"],
        json!({
            "period": "7d",
            "since": (today - 6) * day_ms,
            "calls": 5,
            "errors": 3,
            "input": 140,
            "output": 60,
            "cacheRead": 20,
            "cost": 0.5,
            "unpricedRequests": 2,
            "totalModels": 2,
            "truncated": false,
            "models": [
                {"model": "model-a", "calls": 3, "errors": 1, "input": 100, "output": 50, "cacheRead": 20, "cost": 0.5, "unpricedRequests": 0},
                {"model": "model-b", "calls": 2, "errors": 2, "input": 40, "output": 10, "cacheRead": 0, "cost": null, "unpricedRequests": 2}
            ]
        }),
        "{body}"
    );
    assert_eq!(
        body["month"]["result"],
        json!({
            "period": "30d",
            "since": (today - 29) * day_ms,
            "calls": 10,
            "errors": 3,
            "input": 640,
            "output": 120,
            "cacheRead": 25,
            "cost": 1.75,
            "unpricedRequests": 2,
            "totalModels": 2,
            "truncated": false,
            "models": [
                {"model": "model-a", "calls": 8, "errors": 1, "input": 600, "output": 110, "cacheRead": 25, "cost": 1.75, "unpricedRequests": 0},
                {"model": "model-b", "calls": 2, "errors": 2, "input": 40, "output": 10, "cacheRead": 0, "cost": null, "unpricedRequests": 2}
            ]
        }),
        "{body}"
    );
    assert_eq!(body["badName"]["error"]["data"]["code"], "invalid_input");
    assert_eq!(body["badPeriod"]["error"]["data"]["code"], "invalid_input");
    assert_eq!(body["badExtra"]["error"]["data"]["code"], "invalid_input");
    assert_eq!(
        body["badCall"]["error"]["data"]["code"],
        "permission_denied"
    );

    let action = run_cli_json(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "usage-fixture",
            "--action",
            "run",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(action["ok"], true);
    assert_eq!(
        action["data"]["summary"]["error"]["data"]["code"],
        "permission_denied"
    );
    assert_eq!(
        action["data"]["bogus"]["error"]["data"]["code"],
        "permission_denied"
    );

    let corrupt = b"not a sqlite database".to_vec();
    fs::write(&db_path, &corrupt).unwrap();
    let body = usage_view(root, "usage-fixture").await;
    assert_eq!(
        body["today"]["error"]["data"]["code"], "unavailable",
        "{body}"
    );
    assert_eq!(
        body["week"]["error"]["data"]["code"], "unavailable",
        "{body}"
    );
    assert_eq!(fs::read(&db_path).unwrap(), corrupt);

    fs::remove_file(&db_path).unwrap();
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(
        "CREATE TABLE token_usage_daily (
            day INTEGER NOT NULL, provider_id TEXT NOT NULL, model_id TEXT NOT NULL,
            request_count INTEGER NOT NULL, input_tokens INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL, cache_creation_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            PRIMARY KEY (day, provider_id, model_id));",
    )
    .unwrap();
    db.execute(
        "INSERT INTO token_usage_daily VALUES (?1, 'legacy-provider', 'legacy-model', 4, 30, 2, 0, 7)",
        rusqlite::params![today as i64],
    )
    .unwrap();
    drop(db);
    let body = usage_view(root, "usage-fixture").await;
    assert!(!body.to_string().contains("legacy-provider"), "{body}");
    assert_eq!(
        body["today"]["result"],
        json!({
            "period": "today",
            "since": today * day_ms,
            "calls": 4,
            "errors": 0,
            "input": 30,
            "output": 7,
            "cacheRead": 2,
            "cost": null,
            "unpricedRequests": 0,
            "totalModels": 1,
            "truncated": false,
            "models": [{
                "model": "legacy-model",
                "calls": 4,
                "errors": 0,
                "input": 30,
                "output": 7,
                "cacheRead": 2,
                "cost": null,
                "unpricedRequests": 0
            }]
        }),
        "{body}"
    );

    fs::remove_file(&db_path).unwrap();
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(
        "CREATE TABLE token_usage_daily (
            day INTEGER NOT NULL, provider_id TEXT NOT NULL,
            request_count INTEGER NOT NULL, input_tokens INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
            error_count INTEGER NOT NULL);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO token_usage_daily VALUES (?1, 'hidden-provider', 2, 9, 1, 3, 1)",
        rusqlite::params![today as i64],
    )
    .unwrap();
    drop(db);
    let body = usage_view(root, "usage-fixture").await;
    assert!(!body.to_string().contains("hidden-provider"), "{body}");
    assert_eq!(
        body["today"]["result"],
        json!({
            "period": "today",
            "since": today * day_ms,
            "calls": 2,
            "errors": 1,
            "input": 9,
            "output": 3,
            "cacheRead": 1,
            "cost": null,
            "unpricedRequests": 0,
            "totalModels": 1,
            "truncated": false,
            "models": [{
                "model": "unknown",
                "calls": 2,
                "errors": 1,
                "input": 9,
                "output": 3,
                "cacheRead": 1,
                "cost": null,
                "unpricedRequests": 0
            }]
        }),
        "{body}"
    );

    fs::remove_file(&db_path).unwrap();
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(
        "CREATE TABLE token_usage_daily (
            provider_id TEXT NOT NULL, model_id TEXT NOT NULL,
            request_count INTEGER NOT NULL, input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL);
         INSERT INTO token_usage_daily VALUES ('hidden-provider', 'model-x', 1, 1, 1);",
    )
    .unwrap();
    drop(db);
    let body = usage_view(root, "usage-fixture").await;
    assert_eq!(
        body["today"]["error"]["data"]["code"], "unavailable",
        "{body}"
    );
    assert_eq!(
        body["week"]["error"]["data"]["code"], "unavailable",
        "{body}"
    );

    fs::remove_file(&db_path).unwrap();
    let mut db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(USAGE_DAILY_SCHEMA).unwrap();
    let tx = db.transaction().unwrap();
    for i in 0..101i64 {
        tx.execute(
            "INSERT INTO token_usage_daily (day, provider_id, model_id, request_count, input_tokens, cache_read_tokens, cache_creation_tokens, output_tokens, observed_cache_read_tokens, observed_uncached_input_tokens, error_count, estimated_cost_usd, unpriced_request_count) VALUES (?1, 'trunc-provider', ?2, ?3, 10, 0, 0, 1, 0, 0, 0, NULL, ?3)",
            rusqlite::params![today as i64, format!("model-{i}"), i + 1],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(db);
    let body = usage_view(root, "usage-fixture").await;
    let res = &body["today"]["result"];
    assert!(!body.to_string().contains("trunc-provider"), "{body}");
    assert_eq!(res["calls"], 5151);
    assert_eq!(res["errors"], 0);
    assert_eq!(res["input"], 1010);
    assert_eq!(res["output"], 101);
    assert_eq!(res["cacheRead"], 0);
    assert!(res["cost"].is_null(), "{res}");
    assert_eq!(res["unpricedRequests"], 5151);
    assert_eq!(res["totalModels"], 101);
    assert_eq!(res["truncated"], true);
    let models = res["models"].as_array().unwrap();
    assert_eq!(models.len(), 100);
    assert_eq!(models[0]["model"], "model-100");
    assert_eq!(models[0]["calls"], 101);
    assert_eq!(models[99]["model"], "model-1");
    assert_eq!(models[99]["calls"], 2);

    let temp2 = tempfile::tempdir().unwrap();
    let root2 = temp2.path();
    let dir2 = root2.join("opt");
    fs::create_dir(&dir2).unwrap();
    let opt_manifest = json!({
        "schema_version": 2,
        "plugin_api": {"major": 1, "min_minor": 0, "max_minor": 1},
        "id": "usage-opt",
        "name": "Usage Opt",
        "version": "1.0.0",
        "description": "Optional host.read fixture",
        "kinds": ["tools"],
        "runtime": {"kind": "node_stdio", "entry": "main.mjs"},
        "requires": ["ui.view@1"],
        "optional": ["host.read.usage_summary@1"],
        "ui": {"slots": ["plugin_detail"]}
    });
    write(&dir2, "mixin-plugin.json", &opt_manifest);
    fs::write(dir2.join("main.mjs"), USAGE_OPTIONAL_FIXTURE).unwrap();
    run_cli_json(
        root2,
        &[
            "plugin",
            "install",
            dir2.to_str().unwrap(),
            "--json",
            "--grant",
            "ui.view@1",
        ],
        &[],
    )
    .await;
    let body = usage_view(root2, "usage-opt").await;
    assert_eq!(body["host_methods"], json!([]));
    assert_eq!(body["read"]["error"]["data"]["code"], "missing_capability");
    assert!(
        body["read"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("host.read.usage_summary@1 was not negotiated"),
        "{body}"
    );
}

const REVERSE_BURST_FIXTURE: &str = r#"
import readline from 'node:readline';
const pending=new Map();let next=1;
function send(m){process.stdout.write(JSON.stringify(m)+'\n');}
function host(method,params){return new Promise(resolve=>{const id='p:'+(next++);pending.set(id,resolve);send({jsonrpc:'2.0',id,method,params});});}
readline.createInterface({input:process.stdin}).on('line',async line=>{
  let msg;try{msg=JSON.parse(line);}catch{return;}
  if(!msg.method){const resolve=pending.get(msg.id);if(resolve){pending.delete(msg.id);resolve(msg);}return;}
  const {id,method,params:p}=msg;
  if(method==='plugin.handshake'){
    send({jsonrpc:'2.0',id,result:{api:p.api,accepted:p.offered,implemented_methods:['ui.render']}});
    return;
  }
  if(method==='ui.render'){
    const outcomes=await Promise.all(Array.from({length:40},()=>host('host.log',{call_id:p.call_id,level:'info',message:'plugin_log'})));
    const ok=outcomes.filter(m=>m&&m.result===null).length;
    const rateLimited=outcomes.filter(m=>m&&m.error&&m.error.data&&m.error.data.code==='rate_limited').length;
    send({jsonrpc:'2.0',id,result:{title:'burst',blocks:[{type:'text',body:JSON.stringify({total:outcomes.length,ok,rateLimited})}]}});
    return;
  }
  send({jsonrpc:'2.0',id,error:{code:-32000,message:'invalid call'}});
});
"#;

#[tokio::test]
async fn api_1_1_reverse_burst_exceeding_old_32_limit_never_hangs() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("src");
    fs::create_dir(&dir).unwrap();
    let manifest = json!({
        "schema_version": 2,
        "plugin_api": {"major":1,"min_minor":0,"max_minor":1},
        "id":"burst-fixture","name":"Burst Fixture","version":"1.0.0",
        "description":"Local API 1.1 reverse burst fixture",
        "kinds":["tools"],
        "runtime":{"kind":"node_stdio","entry":"main.mjs"},
        "requires":["ui.view@1","host.log@1"],
        "optional":[],
        "ui":{"slots":["plugin_detail"]}
    });
    write(&dir, "mixin-plugin.json", &manifest);
    fs::write(dir.join("main.mjs"), REVERSE_BURST_FIXTURE).unwrap();
    let path = dir.to_str().unwrap();
    let installed = run_cli_json(
        root,
        &[
            "plugin",
            "install",
            path,
            "--json",
            "--grant",
            "ui.view@1",
            "--grant",
            "host.log@1",
        ],
        &[],
    )
    .await;
    assert_eq!(installed["plugin_api"], json!({"major":1,"minor":1}));
    let view = tokio::time::timeout(
        Duration::from_secs(15),
        run_cli_json(root, &["plugin", "view", "burst-fixture", "--json"], &[]),
    )
    .await
    .expect("reverse burst must not hang");
    assert_eq!(view["title"], "burst");
    let body: Value = serde_json::from_str(view["blocks"][0]["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["total"], 40, "{body}");
    let ok = body["ok"].as_u64().unwrap();
    let rate_limited = body["rateLimited"].as_u64().unwrap();
    assert_eq!(ok + rate_limited, 40, "{body}");
    assert!(ok >= 1, "{body}");
}
