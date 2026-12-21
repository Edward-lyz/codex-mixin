use super::*;
use std::{fs, time::Instant};

const ID: &str = "checkin-fixture";
const FIXTURE: &str = r#"
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';

for await (const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p}=JSON.parse(line);
  let result;
  if (method==='plugin.handshake') {
    result={api:p.api,accepted:p.offered,implemented_actions:[],implemented_methods:
      ['provider.prepare_request','provider.list_models','provider.fetch_quota','auth.checkin','auth.calls','gateway.on_sign_in']};
  } else if (method==='provider.list_models') {
    result={models:[]};
  } else if (method==='provider.fetch_quota') {
    result={windows:[
      {quota_id:'plan',label:'Plan',used:80,limit:100,remaining:20,unit:'credits',reset_at:1798761600,
       credits:true,free:false,marker:105,outlasts:5,sessions:{used:2,limit:4}},
      {quota_id:'wallet',label:'Wallet',kind:'balance',balance:17,unit:'credits'},
      {quota_id:'hidden',label:'Unknown',error:'SYNTHETIC-CREDENTIAL'}
    ]};
  } else if (method==='auth.checkin') {
    const keys=Object.keys(p.credentials).sort();
    const outcome=fs.existsSync(path.join(p.settings.fixture_dir,'accept'))?'claimed':'credential_expired';
    fs.appendFileSync(path.join(p.settings.fixture_dir,'calls'),JSON.stringify({
      keys, auth_key:p.auth_key, account_ref:p.account_ref, input:p.input, outcome, version:'1.0.0'
    })+'\n');
    result={outcome,credit:7,streak:3,private_message:'SYNTHETIC-PRIVATE'};
  } else if (method==='auth.calls') {
    const active=p.credentials[p.input.purpose];
    result={calls:[{id:'opaque-vendor-' + (active.endsWith('SECOND')?'second':'first'),
      at_ms:p.input.since_ms+1,model:'fixture-model',input_tokens:10,output_tokens:5,private:active}]};
  } else if (method==='gateway.on_sign_in') {
    fs.appendFileSync(path.join(p.settings.fixture_dir,'notices'),JSON.stringify(p)+'\n');
    result={};
  } else {
    result={headers:{}};
  }
  console.log(JSON.stringify({jsonrpc:'2.0',id,result}));
}
"#;

fn read_lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("fixture event"))
        .collect()
}

async fn wait_for(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "background account operation timed out"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn gateway(home: &Path) -> common::Gateway {
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind test port")
        .local_addr()
        .expect("test address");
    common::Gateway(
        common::tokio_cli(home)
            .args(["serve", "--bind", &addr.to_string(), "--no-client-sync"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("start formal gateway"),
    )
}

async fn set_options(home: &Path, settings: Value, secrets: Value) {
    run_cli_json(
        home,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            ID,
            "--values-json",
            &settings.to_string(),
            "--secrets-json",
            &secrets.to_string(),
            "--json",
        ],
        &[],
    )
    .await;
}

async fn account(home: &Path, command: &[&str]) -> Value {
    let mut args = vec![
        "plugin",
        "account",
        "--id",
        ID,
        "--purpose",
        "token",
        "--json",
    ];
    args.extend_from_slice(command);
    run_cli_json(home, &args, &[]).await
}

#[tokio::test]
async fn formal_gateway_checks_in_without_traffic_and_deduplicates_restart() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let temp = tempfile::tempdir().expect("isolated home");
    let home = temp.path();
    let source = home.join("fixture");
    fs::create_dir(&source).expect("fixture directory");
    let mut manifest = json!({
        "schema_version":2, "id":ID, "name":"Check-in Fixture", "version":"1.0.0",
        "description":"Local account lifecycle fixture", "kinds":["provider","middleware"],
        "runtime":{"kind":"node_stdio","entry":"main.mjs"},
        "plugin_api":{"major":1,"min_minor":1,"max_minor":1},
        "requires":["provider.http@1","auth.checkin@1","auth.calls@1","gateway.on_sign_in@1"],
        "capabilities":{"provider":{"provider_id":"checkin", "display_name":"Check-in",
            "protocol":"openai_chat","base_url":"https://fixture.invalid/v1","supports_quota":true,
            "credential_purpose":"session_{region}"}},
        "permissions":{"secrets":"own_namespace","fs_data":true,
            "upstream_origins":["https://fixture.invalid"],
            "credentials":{"auth.refresh":["session_{region}"],
                "auth.checkin":["session_{region}","token"],"auth.calls":["token"]}},
        "settings_schema":[
            {"key":"auto_checkin","label":"Auto check-in","kind":"boolean","default":false},
            {"key":"fixture_dir","label":"Fixture directory","kind":"text"},
            {"key":"region","label":"Region","kind":"select","default":"cn",
                "options":[{"value":"cn","label":"China"},{"value":"intl","label":"International"}]},
            {"key":"session_cn","label":"China session","kind":"secret"},
            {"key":"session_intl","label":"International session","kind":"secret"},
            {"key":"token","label":"Manual OAuth","kind":"secret"},
            {"key":"api_key","label":"Inference key","kind":"secret"}
        ]
    });
    fs::write(source.join("mixin-plugin.json"), manifest.to_string()).expect("manifest");
    fs::write(source.join("main.mjs"), FIXTURE).expect("sidecar");
    run_cli_json(
        home,
        &[
            "plugin",
            "install",
            source.to_str().expect("path"),
            "--json",
            "--grant",
            "provider.http@1",
            "--grant",
            "auth.checkin@1",
            "--grant",
            "gateway.on_sign_in@1",
            "--grant",
            "auth.calls@1",
            "--grant-origin",
            "https://fixture.invalid",
            "--grant-credential",
            "auth.checkin:session_{region}",
            "--grant-credential",
            "auth.checkin:token",
            "--grant-credential",
            "auth.calls:token",
        ],
        &[],
    )
    .await;
    set_options(home, json!({"auto_checkin":true,"fixture_dir":home}),
        json!({"token":"SYNTHETIC-MANUAL","session_intl":"SYNTHETIC-INTL","api_key":"SYNTHETIC-KEY"})).await;
    let import = home.join("account-fixture.txt");
    fs::write(&import, "SYNTHETIC-SECOND").expect("fixture credential file");
    let listed = account(
        home,
        &[
            "import",
            "second",
            "--file",
            import.to_str().expect("fixture path"),
        ],
    )
    .await;
    assert_eq!(
        listed["profiles"]
            .as_array()
            .expect("account profiles")
            .len(),
        2
    );
    assert!(!listed.to_string().contains("SYNTHETIC"));
    let original_calls = account(home, &["calls", "--since-ms", "100"]).await;
    assert_eq!(original_calls["calls"][0]["at_ms"], 101);
    assert!(!original_calls.to_string().contains("SYNTHETIC"));
    let quota = run_cli_json(home, &["quota", "--json"], &[]).await;
    let quota = quota.as_array().expect("quota rows");
    let plan = quota
        .iter()
        .find(|row| row["quota_id"] == "plan")
        .expect("plan window");
    assert_eq!(plan["marker"], 100.0);
    assert_eq!(plan["sessions"], json!({"used":2,"limit":4}));
    assert_eq!(plan["credits"], true);
    assert_eq!(plan["reset_at"], "2027-01-01T00:00:00Z");
    assert_eq!(plan["outlasts"], 5.0);
    let wallet = quota
        .iter()
        .find(|row| row["quota_id"] == "wallet")
        .expect("wallet window");
    assert_eq!(wallet["balance"], 17.0);
    assert_eq!(wallet["remaining"], 17.0);
    assert!(wallet["used"].is_null());
    assert!(
        !serde_json::to_string(quota)
            .expect("quota json")
            .contains("SYNTHETIC")
    );
    account(home, &["use", "second"]).await;
    let other_calls = account(home, &["calls"]).await;
    assert_ne!(
        original_calls["calls"][0]["id"],
        other_calls["calls"][0]["id"]
    );
    account(home, &["use", "default"]).await;
    assert_eq!(
        original_calls,
        account(home, &["calls", "--since-ms", "100"]).await
    );
    let calls = home.join("calls");
    let notices = home.join("notices");
    assert!(
        !calls.exists(),
        "CLI commands leave account work to the formal gateway"
    );
    let control = account(
        home,
        &[
            "checkin",
            "schedule",
            "--at",
            "23:30",
            "--timezone",
            "America/New_York",
        ],
    )
    .await;
    assert_eq!(
        control["schedule"],
        json!({"time":"23:30","timezone":"America/New_York"})
    );
    account(home, &["checkin", "clear-schedule"]).await;
    let paused = account(home, &["checkin", "disable"]).await;
    assert_eq!(paused["accounts"][0]["enabled"], false);
    let mut first = gateway(home);
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(!calls.exists(), "explicitly paused account was scheduled");
    account(home, &["checkin", "enable"]).await;
    wait_for(|| !read_lines(&notices).is_empty()).await;
    let failed = &read_lines(&calls)[0];
    assert_eq!(failed["keys"], json!(["token"]));
    assert_eq!(failed["auth_key"], "token");
    let notice = &read_lines(&notices)[0];
    assert!(notice.get("credentials").is_none() && notice.get("auth_key").is_none());
    assert_eq!(notice["input"]["state"], "signed-out");
    assert_eq!(notice["input"]["provider_id"], "checkin");
    assert_eq!(notice["input"]["account_ref"], failed["account_ref"]);
    assert!(!notice.to_string().contains("SYNTHETIC"));
    first.0.kill().await.expect("stop first gateway");

    let ledger = home
        .join("native-plugins")
        .join("account-checkins")
        .join(format!("{ID}.json"));
    let mut state: Value =
        serde_json::from_slice(&fs::read(&ledger).expect("check-in ledger")).expect("ledger JSON");
    assert_eq!(state["token"]["outcome"], "credential_expired");
    assert!(
        state["token"]["retry_at_ms"]
            .as_u64()
            .expect("retry deadline")
            > codex_mixin::plugin_host::now_ms()
    );
    assert!(!state.to_string().contains("SYNTHETIC"));
    // Use the persisted schedule to advance the fixture's backoff without waiting five minutes.
    state["token"]["retry_at_ms"] = json!(0);
    fs::write(&ledger, state.to_string()).expect("release retry deadline");
    fs::write(home.join("accept"), "").expect("allow fixture check-in");
    let mut second = gateway(home);
    wait_for(|| fs::read_to_string(&ledger).is_ok_and(|state| state.contains("claimed"))).await;
    let view = run_cli_json(home, &["plugin", "view", ID, "--json"], &[]).await;
    let view = view.to_string();
    assert!(
        view.contains("Account check-in") && view.contains("+7 credits") && view.contains("3 days")
    );
    let entries = read_lines(&calls);
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[0]["input"]["operation_id"],
        entries[1]["input"]["operation_id"]
    );
    second.0.kill().await.expect("stop second gateway");

    let _third = gateway(home);
    // Update through the recorded local source with no new grants. The old
    // browser/OAuth slot remains settled, and the next slot uses new code.
    manifest["version"] = json!("1.1.0");
    fs::write(source.join("mixin-plugin.json"), manifest.to_string()).expect("updated manifest");
    fs::write(
        source.join("main.mjs"),
        FIXTURE.replace("version:'1.0.0'", "version:'1.1.0'"),
    )
    .expect("updated sidecar");
    let updated = run_cli_json(home, &["plugin", "update", ID, "--json"], &[]).await;
    assert_eq!(updated["version"], "1.1.0");
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        read_lines(&calls).len(),
        2,
        "settled account retried after restart"
    );
    account(home, &["use", "second"]).await;
    wait_for(|| read_lines(&calls).len() == 3).await;
    assert_ne!(
        read_lines(&calls)[1]["account_ref"],
        read_lines(&calls)[2]["account_ref"]
    );
    account(home, &["use", "default"]).await;
    account(home, &["remove", "second"]).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        read_lines(&calls).len(),
        3,
        "prior account checked in again after switching back"
    );
    set_options(home, json!({"region":"intl"}), json!({})).await;
    wait_for(|| read_lines(&calls).len() == 4).await;
    assert_eq!(read_lines(&calls)[3]["keys"], json!(["session_intl"]));
    assert_eq!(read_lines(&calls)[3]["version"], "1.1.0");
    run_cli_json(home, &["plugin", "disable", ID, "--json"], &[]).await;
    set_options(
        home,
        json!({"region":"cn"}),
        json!({"token":"SYNTHETIC-ROTATED"}),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        read_lines(&calls).len(),
        4,
        "disabled plugin scheduled account work"
    );
    assert_eq!(read_lines(&notices).len(), 1);
}
