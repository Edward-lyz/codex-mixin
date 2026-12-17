//! Real CLI + Node sidecar; envelope projection for API 1.1 sessions and dangerous actions.
use super::*;
use codex_mixin::plugin_host::{SidecarPool, store};
use std::fs;

const FIXTURE: &str = r#"
import fs from 'node:fs';import path from 'node:path';import readline from 'node:readline';
const file=path.join(process.env.MIXIN_PLUGIN_DATA_DIR,'refresh.json');
const actions=['inspect','session_only','api_key_only','mixed','danger'];
function snap(p){return {auth_key:p.auth_key??null,account_ref:p.account_ref??null,provider_id:p.provider_id??null,keys:Object.keys(p.credentials||{}).sort()};}
for await(const line of readline.createInterface({input:process.stdin})){
  const {id,method,params:p}=JSON.parse(line);let result,error;
  try{
    if(method==='plugin.handshake'){
      result={api:p.api,accepted:p.offered,
        implemented_methods:['provider.prepare_request','provider.list_models','action.run','auth.refresh'],
        implemented_actions:[...actions,'renew']};
    }else if(method==='provider.list_models'){
      result={models:[]};
    }else if(method==='provider.prepare_request'){
      result={headers:{}};
    }else if(method==='auth.refresh'){
      fs.writeFileSync(file,JSON.stringify(snap(p)));
      result={credential_update:{key:p.input.purpose,value:JSON.stringify({slot:'cn',token:'projected'}),expected_revision:p.input.credential_revision,expires_at_ms:Date.now()+3600000}};
    }else if(method==='action.run'){
      const data=snap(p);
      if(p.input.action_id==='inspect' && fs.existsSync(file)) data.last_refresh=JSON.parse(fs.readFileSync(file,'utf8'));
      result={ok:true,message:'inspected',data};
    }else{
      throw new Error('unexpected method');
    }
  }catch(e){error={code:-32000,message:'fixture failure'};}
  console.log(JSON.stringify({jsonrpc:'2.0',id,...(error?{error}:{result})}));
}
"#;

const LEGACY_FIXTURE: &str = r#"
import readline from 'node:readline';
for await(const line of readline.createInterface({input:process.stdin})){
  const {id,method,params:p}=JSON.parse(line);let result,error;
  if(method==='plugin.handshake')result={api:p.api,accepted:p.offered};
  else if(method==='action.run')result={ok:true,message:'legacy ran',data:{legacy:true}};
  else error={code:-32000,message:'unexpected'};
  console.log(JSON.stringify({jsonrpc:'2.0',id,...(error?{error}:{result})}));
}
"#;

fn projection_manifest() -> Value {
    json!({
        "schema_version": 2,
        "plugin_api": {"major": 1, "min_minor": 0, "max_minor": 2},
        "id": "proj-fixture", "name": "Projection Fixture", "version": "1.0.0",
        "description": "Local API 1.1 envelope projection fixture",
        "kinds": ["provider"],
        "runtime": {"kind": "node_stdio", "entry": "main.mjs"},
        "requires": ["provider.http@1", "ui.action@1", "auth.refresh@1"],
        "optional": [],
        "capabilities": {"provider": {
            "provider_id": "proj", "display_name": "Proj", "protocol": "openai_chat",
            "base_url": "http://127.0.0.1:9/v1", "credential_purpose": "browser_session_{region}"
        }},
        "permissions": {
            "fs_data": true,
            "secrets": "own_namespace",
            "upstream_origins": ["http://127.0.0.1:9"],
            "credentials": {
                "auth.refresh": ["browser_session_{region}"],
                "action.run/session_only": ["browser_session_{region}"],
                "action.run/api_key_only": ["api_key"],
                "action.run/mixed": ["api_key", "browser_session_{region}"],
                "action.run/danger": ["browser_session_{region}"]
            }
        },
        "settings_schema": [
            {"key": "region", "label": "Region", "kind": "select",
             "options": [{"value": "cn", "label": "CN"}, {"value": "intl", "label": "INTL"}]},
            {"key": "browser_session_cn", "label": "CN session", "kind": "secret"},
            {"key": "browser_session_intl", "label": "INTL session", "kind": "secret"},
            {"key": "api_key", "label": "Key", "kind": "secret"}
        ],
        "ui": {"actions": [
            {"id": "inspect", "label": "Inspect"},
            {"id": "session_only", "label": "Session"},
            {"id": "api_key_only", "label": "Key"},
            {"id": "mixed", "label": "Mixed"},
            {"id": "danger", "label": "Danger", "dangerous": true},
            {"id": "renew", "label": "Renew", "binding": {"kind": "auth_refresh", "purpose": "browser_session_{region}"}}
        ]}
    })
}

async fn action(root: &Path, args: &[&str]) -> Value {
    run_cli_json(root, args, &[]).await
}

async fn expect_cli_failure(root: &Path, args: &[&str], expected: &str) {
    let output = common::tokio_cli(root)
        .arg("--no-tui")
        .args(args)
        .output()
        .await
        .expect("spawn isolated codex-mixin CLI");
    assert!(
        !output.status.success(),
        "CLI {args:?} unexpectedly succeeded"
    );
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains(expected),
        "CLI {args:?} failed without {expected}: {text}"
    );
}

#[tokio::test]
async fn api_1_1_projects_only_the_unique_resolved_granted_session() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("source");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("mixin-plugin.json"),
        serde_json::to_vec(&projection_manifest()).unwrap(),
    )
    .unwrap();
    fs::write(dir.join("main.mjs"), FIXTURE).unwrap();
    let installed = run_cli_json(
        root,
        &[
            "plugin",
            "install",
            dir.to_str().unwrap(),
            "--json",
            "--grant",
            "provider.http@1",
            "--grant",
            "ui.action@1",
            "--grant",
            "auth.refresh@1",
            "--grant-origin",
            "http://127.0.0.1:9",
            "--grant-credential",
            "auth.refresh:browser_session_{region}",
            "--grant-credential",
            "action.run/session_only:browser_session_{region}",
            "--grant-credential",
            "action.run/api_key_only:api_key",
            "--grant-credential",
            "action.run/mixed:api_key",
            "--grant-credential",
            "action.run/mixed:browser_session_{region}",
            "--grant-credential",
            "action.run/danger:browser_session_{region}",
        ],
        &[],
    )
    .await;
    assert_eq!(
        installed["activation"]["api"],
        json!({"major": 1, "minor": 1})
    );
    run_cli_json(
        root,
        &[
            "plugin", "config", "set", "--id", "proj-fixture", "--secrets-json",
            r#"{"browser_session_cn":"{\"slot\":\"cn\",\"token\":\"fixture\"}","api_key":"fixture-key"}"#,
            "--json",
        ],
        &[],
    )
    .await;

    // No region selected: purpose cannot resolve, so neither field is projected.
    let unselected = action(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "proj-fixture",
            "--action",
            "api_key_only",
            "--json",
        ],
    )
    .await;
    assert_eq!(unselected["data"]["keys"], json!(["api_key"]));
    assert!(unselected["data"]["auth_key"].is_null(), "{unselected}");
    assert!(unselected["data"]["account_ref"].is_null(), "{unselected}");

    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            "proj-fixture",
            "--values-json",
            r#"{"region":"cn"}"#,
            "--json",
        ],
        &[],
    )
    .await;

    // Exactly one granted credential and it is the uniquely resolved purpose key.
    let single = action(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "proj-fixture",
            "--action",
            "session_only",
            "--json",
        ],
    )
    .await;
    assert_eq!(single["ok"], true, "{single}");
    assert_eq!(single["data"]["provider_id"], json!("proj"));
    assert_eq!(single["data"]["keys"], json!(["browser_session_cn"]));
    assert_eq!(single["data"]["auth_key"], json!("browser_session_cn"));
    let account_ref = single["data"]["account_ref"]
        .as_str()
        .expect("account_ref projected")
        .to_owned();
    assert!(
        account_ref.starts_with("acct_") && account_ref.len() == 37,
        "{account_ref}"
    );
    assert!(!account_ref.contains("browser_session"), "{account_ref}");
    assert!(!account_ref.contains("api_key"), "{account_ref}");
    let repeated = action(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "proj-fixture",
            "--action",
            "session_only",
            "--json",
        ],
    )
    .await;
    assert_eq!(repeated["data"]["account_ref"], json!(account_ref));

    // auth.refresh carries the single resolved purpose key and projects both fields.
    let renewed = action(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "proj-fixture",
            "--action",
            "renew",
            "--json",
        ],
    )
    .await;
    assert_eq!(renewed["ok"], true, "{renewed}");
    let inspected = action(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "proj-fixture",
            "--action",
            "inspect",
            "--json",
        ],
    )
    .await;
    assert!(inspected["data"]["auth_key"].is_null(), "{inspected}");
    assert!(inspected["data"]["account_ref"].is_null(), "{inspected}");
    assert_eq!(
        inspected["data"]["last_refresh"],
        json!({
            "auth_key": "browser_session_cn",
            "account_ref": account_ref,
            "provider_id": "proj",
            "keys": ["browser_session_cn"]
        }),
        "{inspected}"
    );

    // Two granted credentials in the same envelope: the plugin may pick the static key,
    // so the host must not claim either as the current session.
    let mixed = action(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "proj-fixture",
            "--action",
            "mixed",
            "--json",
        ],
    )
    .await;
    assert_eq!(
        mixed["data"]["keys"],
        json!(["api_key", "browser_session_cn"])
    );
    assert!(mixed["data"]["auth_key"].is_null(), "{mixed}");
    assert!(mixed["data"]["account_ref"].is_null(), "{mixed}");

    // Purpose key resolved but not granted to this scope.
    let keyed = action(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "proj-fixture",
            "--action",
            "api_key_only",
            "--json",
        ],
    )
    .await;
    assert_eq!(keyed["data"]["keys"], json!(["api_key"]));
    assert!(keyed["data"]["auth_key"].is_null(), "{keyed}");
    assert!(keyed["data"]["account_ref"].is_null(), "{keyed}");

    // The session secret is removed: nothing to project.
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            "proj-fixture",
            "--secrets-json",
            r#"{"browser_session_cn":null,"api_key":"fixture-key"}"#,
            "--json",
        ],
        &[],
    )
    .await;
    let missing = action(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "proj-fixture",
            "--action",
            "session_only",
            "--json",
        ],
    )
    .await;
    assert_eq!(missing["data"]["keys"], json!([]));
    assert!(missing["data"]["auth_key"].is_null(), "{missing}");
    assert!(missing["data"]["account_ref"].is_null(), "{missing}");
}

#[tokio::test]
async fn api_1_1_dangerous_actions_always_need_confirmation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("source");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("mixin-plugin.json"),
        serde_json::to_vec(&projection_manifest()).unwrap(),
    )
    .unwrap();
    fs::write(dir.join("main.mjs"), FIXTURE).unwrap();
    let installed = run_cli_json(
        root,
        &[
            "plugin",
            "install",
            dir.to_str().unwrap(),
            "--json",
            "--grant",
            "provider.http@1",
            "--grant",
            "ui.action@1",
            "--grant",
            "auth.refresh@1",
            "--grant-origin",
            "http://127.0.0.1:9",
            "--grant-credential",
            "auth.refresh:browser_session_{region}",
            "--grant-credential",
            "action.run/danger:browser_session_{region}",
        ],
        &[],
    )
    .await;
    assert_eq!(
        installed["activation"]["api"],
        json!({"major": 1, "minor": 1})
    );
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            "proj-fixture",
            "--values-json",
            r#"{"region":"cn"}"#,
            "--secrets-json",
            r#"{"browser_session_cn":"{\"slot\":\"cn\"}"}"#,
            "--json",
        ],
        &[],
    )
    .await;
    expect_cli_failure(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "proj-fixture",
            "--action",
            "danger",
            "--json",
        ],
        "dangerous operation requires --confirm",
    )
    .await;
    let confirmed = action(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "proj-fixture",
            "--action",
            "danger",
            "--confirm",
            "--json",
        ],
    )
    .await;
    assert_eq!(confirmed["ok"], true, "{confirmed}");
    assert_eq!(confirmed["data"]["auth_key"], json!("browser_session_cn"));
}

#[tokio::test]
async fn api_1_0_legacy_dangerous_action_without_extensions_is_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("legacy");
    fs::create_dir(&dir).unwrap();
    let manifest = json!({
        "schema_version": 2,
        "plugin_api": {"major": 1, "min_minor": 0, "max_minor": 0},
        "id": "legacy-fixture", "name": "Legacy Fixture", "version": "1.0.0",
        "description": "API 1.0 dangerous action fixture",
        "kinds": ["tools"],
        "runtime": {"kind": "node_stdio", "entry": "main.mjs"},
        "requires": ["ui.action@1"],
        "optional": [],
        "ui": {"actions": [{"id": "legacy_danger", "label": "Legacy", "dangerous": true}]}
    });
    fs::write(
        dir.join("mixin-plugin.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(dir.join("main.mjs"), LEGACY_FIXTURE).unwrap();
    let installed = run_cli_json(
        root,
        &[
            "plugin",
            "install",
            dir.to_str().unwrap(),
            "--json",
            "--grant",
            "ui.action@1",
        ],
        &[],
    )
    .await;
    assert_eq!(
        installed["activation"]["api"],
        json!({"major": 1, "minor": 0})
    );
    let ran = action(
        root,
        &[
            "plugin",
            "action",
            "--id",
            "legacy-fixture",
            "--action",
            "legacy_danger",
            "--json",
        ],
    )
    .await;
    assert_eq!(ran["ok"], true, "{ran}");
    assert_eq!(ran["data"]["legacy"], json!(true));
}

const PREPARE_FIXTURE: &str = r#"
import readline from 'node:readline';
for await(const line of readline.createInterface({input:process.stdin})){
  const {id,method,params:p}=JSON.parse(line);let result,error;
  if(method==='plugin.handshake'){
    result={api:p.api,accepted:p.offered,
      implemented_methods:['provider.prepare_request','provider.list_models','auth.refresh']};
  }else if(method==='provider.list_models'){
    result={models:[]};
  }else if(method==='provider.prepare_request'){
    result={uses_refresh_credential:true,headers:{'x-envelope':JSON.stringify({
      auth_key:p.auth_key??null,account_ref:p.account_ref??null,keys:Object.keys(p.credentials||{}).sort()})}};
  }else{
    error={code:-32000,message:'unexpected'};
  }
  console.log(JSON.stringify({jsonrpc:'2.0',id,...(error?{error}:{result})}));
}
"#;

#[tokio::test]
async fn api_1_1_prepare_request_omits_session_when_plugin_selects_the_credential() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let url = "http://127.0.0.1:9";
    for (id, selected) in [("sel-fixture", true), ("plain-fixture", false)] {
        let dir = home.join(id);
        fs::create_dir(&dir).unwrap();
        let manifest = json!({
            "schema_version": 2,
            "plugin_api": {"major": 1, "min_minor": 0, "max_minor": 2},
            "id": id, "name": "Prepare Fixture", "version": "1.0.0",
            "description": "Local prepare_request envelope fixture",
            "kinds": ["provider"],
            "runtime": {"kind": "node_stdio", "entry": "main.mjs"},
            "requires": ["provider.http@1"],
            "optional": ["provider.selected_credential@1", "auth.refresh@1"],
            "capabilities": {"provider": {
                "provider_id": id, "display_name": "Fixture", "protocol": "openai_chat",
                "base_url": format!("{url}/v1"), "credential_purpose": "browser"
            }},
            "permissions": {
                "secrets": "own_namespace",
                "upstream_origins": [url],
                "credentials": {"provider.prepare_request": ["browser"], "auth.refresh": ["browser"]}
            },
            "settings_schema": [{"key": "browser", "label": "Session", "kind": "secret"}]
        });
        fs::write(
            dir.join("mixin-plugin.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        fs::write(dir.join("main.mjs"), PREPARE_FIXTURE).unwrap();
        let mut args = vec![
            "plugin",
            "install",
            dir.to_str().unwrap(),
            "--json",
            "--grant",
            "provider.http@1",
            "--grant-origin",
            url,
            "--grant-credential",
            "provider.prepare_request:browser",
        ];
        if selected {
            args.extend([
                "--grant",
                "provider.selected_credential@1",
                "--grant",
                "auth.refresh@1",
                "--grant-credential",
                "auth.refresh:browser",
            ]);
        }
        let installed = run_cli_json(home, &args, &[]).await;
        assert_eq!(
            installed["activation"]["api"],
            json!({"major": 1, "minor": 1})
        );
        let secrets = r#"{"browser":"opaque-session"}"#;
        run_cli_json(
            home,
            &[
                "plugin",
                "config",
                "set",
                "--id",
                id,
                "--secrets-json",
                secrets,
                "--json",
            ],
            &[],
        )
        .await;
        let root = home.join("native-plugins");
        let plugin = store::load_plugin(&root, id).unwrap();
        let result = SidecarPool::default()
            .call_plugin(
                &root,
                &plugin,
                "provider.prepare_request",
                json!({"model_id": "m1", "default_url": url, "force_refresh": false}),
            )
            .await
            .unwrap();
        let envelope: Value =
            serde_json::from_str(result["headers"]["x-envelope"].as_str().unwrap()).unwrap();
        assert_eq!(envelope["keys"], json!(["browser"]));
        if selected {
            assert!(envelope["auth_key"].is_null(), "{envelope}");
            assert!(envelope["account_ref"].is_null(), "{envelope}");
        } else {
            assert_eq!(envelope["auth_key"], json!("browser"));
            assert!(envelope["account_ref"].as_str().is_some(), "{envelope}");
        }
    }
}
