//! Real Node sidecar and encrypted store; neither credentials nor upstreams are real.
use super::*;
use codex_mixin::plugin_host::{SidecarPool, store};
use std::fs;
const PREP: &str = "provider.prepare_request";
const FIXTURE: &str = r#"
import fs from 'node:fs';import path from 'node:path';import readline from 'node:readline';
const file=path.join(process.env.MIXIN_PLUGIN_DATA_DIR,'calls');
for await (const line of readline.createInterface({input:process.stdin})){
  const {id,method,params:p}=JSON.parse(line);let result,error;
  if(method==='plugin.handshake')result={api:p.api,accepted:p.offered};
  if(method==='provider.list_models')result={models:[{id:'m1'}]};
  if(method==='provider.prepare_request'){
    const c=p.credentials||{};const mode=c.manual?'static':c.browser;
    result={uses_refresh_credential:!c.manual,headers:{'x-fixture':mode||'none'}};
    if(p.input.model_id==='missing-signal')delete result.uses_refresh_credential;
    if(p.input.model_id==='expired')error={code:-32000,message:'fixture',data:{code:'credential_expired'}};
  }
  if(method==='auth.refresh'){
    fs.appendFileSync(file,p.input.reason+'\n');
    if(Object.keys(p.credentials||{}).join(',')!=='browser'||p.credentials.browser==='unavailable'){
      error={code:-32000,message:'fixture',data:{code:'unavailable'}};
    }else{
      result={credential_update:{key:'browser',expected_revision:p.input.credential_revision,value:'fresh',expires_at_ms:Date.now()+3600000}};
    }
  }
  console.log(JSON.stringify({jsonrpc:'2.0',id,...(error?{error}:{result})}));
}
"#;
#[tokio::test]
async fn refresh_follows_the_selected_granted_credential_only() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let dir = home.join("source");
    fs::create_dir(&dir).unwrap();
    let url = "http://127.0.0.1:9";
    let manifest = json!({"id":"cred-fixture","name":"Fixture","description":"Local selection test","version":"1.0.0","schema_version":2,"plugin_api":{"major":1,"min_minor":0,"max_minor":0},
        "kinds":["provider"],"requires":["provider.http@1","provider.selected_credential@1","auth.refresh@1"],"runtime":{"kind":"node_stdio","entry":"main.mjs"},
        "capabilities":{"provider":{"provider_id":"cred-fixture","display_name":"Fixture","protocol":"openai_chat","base_url":url,"credential_purpose":"browser"}},
        "permissions":{"fs_data":true,"secrets":"own_namespace","upstream_origins":[url],"credentials":{"provider.prepare_request":["manual","browser"],"auth.refresh":["browser"]}},
        "settings_schema":[{"key":"manual","label":"Manual","kind":"secret"},{"key":"browser","label":"Browser","kind":"secret"}]});
    fs::write(
        dir.join("mixin-plugin.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(dir.join("main.mjs"), FIXTURE).unwrap();
    let common = [
        "plugin",
        "install",
        dir.to_str().unwrap(),
        "--grant",
        "provider.http@1",
        "--grant",
        "provider.selected_credential@1",
        "--grant",
        "auth.refresh@1",
        "--grant-origin",
        url,
        "--grant-credential",
        "provider.prepare_request:manual",
        "--grant-credential",
        "auth.refresh:browser",
    ];
    run_cli_json(
        home,
        &[
            &common[..],
            &[
                "--grant-credential",
                "provider.prepare_request:browser",
                "--json",
            ],
        ]
        .concat(),
        &[],
    )
    .await;
    let root = home.join("native-plugins");
    let plugin = store::load_plugin(&root, "cred-fixture").unwrap();
    let pool = SidecarPool::default();
    let tx = |value: &str, ttl: u64| {
        let s = store::credential_snapshot(&root, "cred-fixture", "browser").unwrap();
        let now = store::now_ms();
        store::commit_credential(&root,&plugin,"browser","auth.refresh",&s,json!({"credential_update":{"key":"browser","value":value,"expected_revision":s.revision,"expires_at_ms":now+ttl}}),now+60000).unwrap();
    };
    let data = plugin.data_dir.join("calls");
    let calls = || fs::read_to_string(&data).unwrap_or_default();
    let prepare = |force, model| {
        pool.call_plugin(
            &root,
            &plugin,
            PREP,
            json!({"model_id":model,"default_url":url,"force_refresh":force}),
        )
    };
    store::update_plugin_secrets(&root, "cred-fixture", |v| {
        v.insert("manual".into(), "synthetic".into());
        true
    })
    .unwrap();
    tx("unavailable", 15000);
    for force in [false, true] {
        assert_eq!(
            prepare(force, "m1").await.unwrap()["headers"]["x-fixture"],
            "static"
        );
    }
    assert_eq!(calls(), "");
    assert!(
        prepare(false, "missing-signal")
            .await
            .unwrap_err()
            .to_string()
            .contains("invalid provider credential selection")
    );
    store::update_plugin_secrets(&root, "cred-fixture", |v| v.remove("manual").is_some()).unwrap();
    assert!(prepare(false, "m1").await.is_err());
    assert_eq!(calls(), "expiring\n");
    tx("old", 15000);
    let (a, b) = tokio::join!(prepare(false, "m1"), prepare(false, "m1"));
    for v in [a, b] {
        assert_eq!(v.unwrap()["headers"]["x-fixture"], "fresh");
    }
    assert_eq!(calls(), "expiring\nexpiring\n");
    assert_eq!(
        prepare(true, "m1").await.unwrap()["headers"]["x-fixture"],
        "fresh"
    );
    assert_eq!(calls(), "expiring\nexpiring\nauth_rejected\n");
    // A rejection dominates expiry; an unusable response after reprepare must not loop.
    assert!(prepare(true, "expired").await.is_err());
    assert_eq!(
        calls(),
        "expiring\nexpiring\nauth_rejected\nauth_rejected\n"
    );
    // Granting refresh alone does not let prepare read or use its credential.
    run_cli_json(home, &[&common[..], &["--json"]].concat(), &[]).await;
    let restricted = store::load_plugin(&root, "cred-fixture").unwrap();
    for model in ["m1", "expired"] {
        let e = pool
            .call_plugin(
                &root,
                &restricted,
                PREP,
                json!({"model_id":model,"default_url":url,"force_refresh":true}),
            )
            .await
            .unwrap_err();
        assert!(e.to_string().contains("permission_denied"), "{e}");
    }
    assert_eq!(
        calls(),
        "expiring\nexpiring\nauth_rejected\nauth_rejected\n"
    );
}
