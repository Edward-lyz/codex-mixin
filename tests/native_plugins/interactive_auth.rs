use super::*;
use std::{fs, process::Stdio};
use tokio::io::AsyncWriteExt;

const ID: &str = "interactive-auth-fixture";
const FIXTURE: &str = r#"
import fs from 'node:fs';
import readline from 'node:readline';
const sessions = new Map();
const methods = ['provider.prepare_request','provider.list_models','auth.prompt','auth.validate',
  'auth.authorize','auth.callback','auth.cancel_authorization','auth.import','auth.calls',
  'auth.actions','auth.action','auth.cli_installed','auth.cli_install'];
const update = (input,value) => ({credential_update:{key:input.purpose,value,
  expires_at_ms:Date.now()+300000,expected_revision:input.credential_revision}});
for await (const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p}=JSON.parse(line);
  let result;
  try {
    const input=p.input||{};
    const installed=p.settings?.cancel_marker + '.installed';
    if (method==='plugin.handshake') {
      result={api:p.api,accepted:p.offered,implemented_actions:[],implemented_methods:methods};
    } else if (method==='auth.prompt') {
      result={prompt:input.inputs.password ? null : {
        key:'password',type:'password',message:'Fixture password'}};
    } else if (method==='auth.validate') {
      result={valid:input.value==='SYNTHETIC-PASSWORD'};
    } else if (method==='auth.authorize') {
      if (p.credentials || input.inputs.password!=='SYNTHETIC-PASSWORD') throw Error();
      sessions.set(input.attempt_id,input.method);
      result={session:input.attempt_id,flow:input.method==='denied'?'auto':input.method,
        authorization_url:input.method==='denied'
        ?'https://denied.invalid/verify':'https://fixture.invalid/verify',
        user_code:'DEMO-CODE',expires_at_ms:Date.now()+300000};
    } else if (method==='auth.callback') {
      if (p.credentials || sessions.get(input.session)!==input.method) throw Error();
      if (input.method==='code' && input.code!=='SYNTHETIC-CODE') throw Error();
      sessions.delete(input.session);
      result=update(input,'SYNTHETIC-SESSION-'+input.method);
    } else if (method==='auth.cancel_authorization') {
      if (sessions.delete(input.session)) fs.appendFileSync(p.settings.cancel_marker,'cancelled\n');
      result={};
    } else if (method==='auth.import') {
      if (p.credentials || input.text!=='SYNTHETIC-FORMAT') throw Error();
      result=update(input,'SYNTHETIC-IMPORTED');
    } else if (method==='auth.calls') {
      const id=p.credentials.token==='SYNTHETIC-IMPORTED'?'imported':'login';
      result={calls:[{id,model:'fixture',at_ms:1,input_tokens:1,output_tokens:2}]};
    } else if (method==='auth.actions') {
      if (p.credentials) throw Error();
      const confirm=fs.existsSync(p.settings.cancel_marker+'.reworded')?'Approve rotation?':'Rotate?';
      result={actions:[{id:'rotate',label:'Rotate test account',confirm},{id:'invalid/never',label:'Invalid'}]};
    } else if (method==='auth.action') {
      if (input.action_id!=='rotate' || Object.keys(p.credentials).length!==1 || !p.credentials.token) throw Error();
      fs.writeFileSync(p.settings.cancel_marker + '.rotated','ok');
      result={ok:true};
    } else if (method==='auth.cli_installed') {
      if (p.credentials) throw Error();
      result={installed:fs.existsSync(installed)};
    } else if (method==='auth.cli_install') {
      if (p.credentials) throw Error();
      console.log(JSON.stringify({jsonrpc:'2.0',method:'plugin.cli_progress',
        params:{call_id:p.call_id,done:5,total:10}}));
      await new Promise(resolve=>setTimeout(resolve,150));
      console.log(JSON.stringify({jsonrpc:'2.0',method:'plugin.cli_progress',
        params:{call_id:p.call_id,done:10,total:10}}));
      fs.writeFileSync(installed,'ok');
      result={ok:true};
    } else {
      result={models:[],headers:{}};
    }
    console.log(JSON.stringify({jsonrpc:'2.0',id,result}));
  } catch {
    console.log(JSON.stringify({jsonrpc:'2.0',id,error:{code:-32000,message:'fixture error'}}));
  }
}
"#;

async fn login(
    home: &Path,
    method: &str,
    lines: &[u8],
    additional: &[&str],
) -> std::process::Output {
    let mut command = common::tokio_cli(home);
    command
        .args([
            "--no-tui",
            "plugin",
            "account",
            "login",
            "--id",
            ID,
            "--purpose",
            "token",
            "--method",
            method,
            "--no-open",
            "--json",
        ])
        .args(additional);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn interactive login");
    child
        .stdin
        .take()
        .expect("login stdin")
        .write_all(lines)
        .await
        .expect("supply fixture auth input");
    tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .expect("auth command completed")
        .expect("auth output")
}

#[tokio::test]
async fn authorized_cli_prompts_exchange_codes_and_parse_imports() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let temp = tempfile::tempdir().expect("isolated home");
    let home = temp.path();
    let plugin = home.join("fixture");
    let marker = home.join("cancelled");
    fs::create_dir(&plugin).expect("fixture directory");
    let manifest = json!({
        "schema_version":2, "id":ID, "name":"Interactive Auth Fixture", "version":"1.0.0",
        "description":"Local authentication lifecycle fixture", "kinds":["provider"],
        "runtime":{"kind":"node_stdio","entry":"main.mjs"},
        "plugin_api":{"major":1,"min_minor":1,"max_minor":1},
        "requires":["provider.http@1","auth.interactive@1","auth.import@1","auth.calls@1",
            "auth.actions@1","auth.vendor_cli@1"],
        "capabilities":{"provider":{"provider_id":"interactive", "display_name":"Interactive",
            "protocol":"openai_chat","base_url":"https://fixture.invalid/v1"}},
        "permissions":{"secrets":"own_namespace","fs_data":true,
            "upstream_origins":["https://fixture.invalid"],"auth_origins":["https://fixture.invalid"],
            "credentials":{"auth.callback":["token"],"auth.import":["token"],"auth.calls":["token"],
                "auth.action":["token"]}},
        "settings_schema":[
            {"key":"token","label":"Provider session","kind":"secret"},
            {"key":"cancel_marker","label":"Cancellation log","kind":"text","default":marker}
        ]
    });
    fs::write(plugin.join("mixin-plugin.json"), manifest.to_string()).expect("write manifest");
    fs::write(plugin.join("main.mjs"), FIXTURE).expect("write sidecar");
    run_cli_json(
        home,
        &[
            "plugin",
            "install",
            plugin.to_str().expect("path"),
            "--json",
            "--grant",
            "provider.http@1",
            "--grant",
            "auth.interactive@1",
            "--grant",
            "auth.import@1",
            "--grant",
            "auth.calls@1",
            "--grant",
            "auth.actions@1",
            "--grant",
            "auth.vendor_cli@1",
            "--grant-origin",
            "https://fixture.invalid",
            "--grant-auth-origin",
            "https://fixture.invalid",
            "--grant-credential",
            "auth.callback:token",
            "--grant-credential",
            "auth.import:token",
            "--grant-credential",
            "auth.calls:token",
            "--grant-credential",
            "auth.action:token",
        ],
        &[],
    )
    .await;

    let rejected = login(home, "code", b"bad\nSYNTHETIC-PASSWORD\n", &[]).await;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("authorization input ended"));
    assert_eq!(
        fs::read_to_string(&marker).expect("cancellation event"),
        "cancelled\n"
    );

    let rejected = login(home, "denied", b"SYNTHETIC-PASSWORD\n", &[]).await;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("authorization origin"));
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains("denied.invalid"));
    assert_eq!(
        fs::read_to_string(&marker).expect("cancellation log"),
        "cancelled\ncancelled\n"
    );

    let completed = login(home, "code", b"SYNTHETIC-PASSWORD\nSYNTHETIC-CODE\n", &[]).await;
    assert!(
        completed.status.success(),
        "{}",
        String::from_utf8_lossy(&completed.stderr)
    );
    let result: Value = serde_json::from_slice(&completed.stdout).expect("login result");
    assert_eq!(result["committed"], true);
    assert!(!String::from_utf8_lossy(&completed.stderr).contains("SYNTHETIC"));
    assert!(!result.to_string().contains("SYNTHETIC"));

    let device = login(
        home,
        "device",
        b"SYNTHETIC-PASSWORD\n",
        &["--name", "device"],
    )
    .await;
    assert!(
        device.status.success(),
        "{}",
        String::from_utf8_lossy(&device.stderr)
    );
    assert!(String::from_utf8_lossy(&device.stderr).contains("DEMO-CODE"));
    for method in ["auto", "direct"] {
        let complete = login(home, method, b"SYNTHETIC-PASSWORD\n", &["--name", method]).await;
        assert!(
            complete.status.success(),
            "{}",
            String::from_utf8_lossy(&complete.stderr)
        );
    }
    let profiles = run_cli_json(
        home,
        &[
            "plugin",
            "account",
            "list",
            "--id",
            ID,
            "--purpose",
            "token",
            "--json",
        ],
        &[],
    )
    .await;
    assert!(
        profiles["profiles"]
            .as_array()
            .expect("profiles")
            .iter()
            .any(|entry| entry["name"] == "default" && entry["selected"] == true)
    );
    assert!(
        profiles["profiles"]
            .as_array()
            .expect("profiles")
            .iter()
            .any(|entry| entry["name"] == "device" && entry["selected"] == false)
    );
    let path = home.join("source.txt");
    fs::write(&path, "SYNTHETIC-FORMAT").expect("write local fixture file");
    let imported = run_cli_json(
        home,
        &[
            "plugin",
            "account",
            "import",
            "alternate",
            "--file",
            path.to_str().expect("fixture path"),
            "--format",
            "provider",
            "--id",
            ID,
            "--purpose",
            "token",
            "--json",
        ],
        &[],
    )
    .await;
    assert!(
        imported["profiles"]
            .as_array()
            .expect("profiles")
            .iter()
            .any(|entry| entry["name"] == "alternate"
                && entry["selected"] == false
                && entry["expires_at_ms"].is_u64())
    );
    assert!(!imported.to_string().contains("SYNTHETIC"));
    run_cli_json(
        home,
        &[
            "plugin",
            "account",
            "use",
            "alternate",
            "--id",
            ID,
            "--purpose",
            "token",
            "--json",
        ],
        &[],
    )
    .await;
    let calls = run_cli_json(
        home,
        &[
            "plugin",
            "account",
            "calls",
            "--id",
            ID,
            "--purpose",
            "token",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(calls["calls"][0]["id"], sha256_hex(b"imported"));
    let available = account_command(home, &["actions"]).await;
    let available: Value = serde_json::from_slice(&available.stdout).expect("available actions");
    assert_eq!(available["actions"].as_array().expect("actions").len(), 1);
    let confirmation = available["actions"][0]["confirmation"].as_str().unwrap();
    assert!(
        !account_command(home, &["action", "rotate"])
            .await
            .status
            .success()
    );
    assert!(
        !account_command(home, &["action", "unexpected", "--confirm"])
            .await
            .status
            .success()
    );
    assert!(!marker.with_extension("rotated").exists());
    account_command(home, &["use", "default"]).await;
    assert!(
        !account_command(
            home,
            &[
                "action",
                "rotate",
                "--confirm",
                "--confirmation",
                confirmation
            ]
        )
        .await
        .status
        .success()
    );
    assert!(!marker.with_extension("rotated").exists());
    account_command(home, &["use", "alternate"]).await;
    fs::write(marker.with_extension("reworded"), "").unwrap();
    assert!(
        !account_command(
            home,
            &[
                "action",
                "rotate",
                "--confirm",
                "--confirmation",
                confirmation
            ]
        )
        .await
        .status
        .success()
    );
    assert!(!marker.with_extension("rotated").exists());
    let updated = account_command(home, &["actions"]).await;
    let updated: Value = serde_json::from_slice(&updated.stdout).unwrap();
    let confirmation = updated["actions"][0]["confirmation"].as_str().unwrap();
    assert!(
        account_command(
            home,
            &[
                "action",
                "rotate",
                "--confirm",
                "--confirmation",
                confirmation
            ]
        )
        .await
        .status
        .success()
    );
    assert!(marker.with_extension("rotated").exists());
    let cli_status = account_command(home, &["vendor-cli", "status"]).await;
    let cli_status: Value = serde_json::from_slice(&cli_status.stdout).expect("CLI status");
    assert_eq!(cli_status["installed"], false);
    assert!(
        !account_command(home, &["vendor-cli", "install"])
            .await
            .status
            .success()
    );
    assert!(!marker.with_extension("installed").exists());
    let install = account_command(home, &["vendor-cli", "install", "--confirm"]).await;
    assert!(
        install.status.success(),
        "{}",
        String::from_utf8_lossy(&install.stderr)
    );
    assert!(String::from_utf8_lossy(&install.stderr).contains("Downloaded 5 of 10 bytes"));
    let install: Value = serde_json::from_slice(&install.stdout).expect("CLI install result");
    assert_eq!(install["progress"], json!({"done":10,"total":10}));
    assert_eq!(install["installed"], true);
}

async fn account_command(home: &Path, command: &[&str]) -> std::process::Output {
    common::tokio_cli(home)
        .args([
            "--no-tui",
            "plugin",
            "account",
            "--id",
            ID,
            "--purpose",
            "token",
            "--json",
        ])
        .args(command)
        .output()
        .await
        .expect("account CLI")
}
