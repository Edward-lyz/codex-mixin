use super::*;
use std::fs;

#[tokio::test]
async fn gateway_scopes_interleaved_requests_and_401_rotation_to_named_seats() {
    exercise_seats(false, false).await;
}

#[tokio::test]
async fn provider_owned_fetch_rotates_only_the_selected_seat() {
    exercise_seats(true, false).await;
}

#[tokio::test]
async fn switching_profiles_during_renewal_keeps_the_original_seat() {
    exercise_seats(false, true).await;
    exercise_seats(true, true).await;
}

async fn exercise_seats(owns_fetch: bool, move_during_refresh: bool) {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let home = tempfile::tempdir().expect("isolated home");
    let root = home.path();
    let provider_id = if owns_fetch {
        "fetch-seat-provider"
    } else {
        "seat-provider"
    };
    let picker_id = if owns_fetch {
        "fetch-seat-picker"
    } else {
        "seat-picker"
    };
    let model_id = format!("m-plugin-{provider_id}");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = seat_upstream(Arc::clone(&seen));
    let addr = spawn_router(upstream).await;
    let origin = format!("http://{addr}");
    let ids = install_seats(root, provider_id, picker_id, &origin, owns_fetch).await;
    let path = root.join("config.json");
    let mut stored = load_stored_config_from_path(&path).unwrap().unwrap();
    // A user-defined target may legitimately match the unqualified provider
    // name. Its request must never enumerate a plugin's credentials.
    let mut independent = ProviderPreset::Custom.create(provider_id, "dummy");
    independent.protocol = ProviderProtocol::OpenAiChat;
    independent.base_url = format!("{origin}/v1");
    independent.api_path = "/chat/completions".to_owned();
    independent.model_source = ProviderModelSource::Static;
    independent.selected_models = vec!["independent".into()];
    independent.cached_models = vec![ProviderModel {
        id: "independent".into(),
        ..Default::default()
    }];
    stored.providers.push(independent);
    let router = build_test_router_with_config_path(gateway_config_from(stored), &path);
    let call = |app: Router, model_id: String| async move {
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/responses")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"model":model_id,"input":"hi","stream":true}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let text = String::from_utf8(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(status, StatusCode::OK, "{text}");
        text
    };
    let _ = call(router.clone(), format!("independent-{provider_id}")).await;
    assert_eq!(std::mem::take(&mut *seen.lock().unwrap()), ["Bearer dummy"]);
    let switch = switch_during_renewal(root, provider_id, move_during_refresh);
    let (one, two, ()) = tokio::join!(
        call(router.clone(), model_id.clone()),
        call(router.clone(), model_id.clone()),
        switch,
    );
    assert!(
        (one.contains("primary") && two.contains("secondary"))
            || (one.contains("secondary") && two.contains("primary")),
        "{one}\n{two}"
    );
    if !owns_fetch {
        let mut actual = seen.lock().unwrap().clone();
        actual.sort();
        assert_eq!(
            actual,
            [
                "Bearer SYNTHETIC-FIRST",
                "Bearer SYNTHETIC-SECOND",
                "Bearer SYNTHETIC-SECOND-renewed"
            ]
        );
    }
    if move_during_refresh {
        // The selected seat is now active. A fresh request must see the new
        // credential, with no second refresh and no overwrite of the old seat.
        let before = seen.lock().unwrap().len();
        assert!(
            call(router.clone(), model_id.clone())
                .await
                .contains("secondary")
        );
        assert!(call(router, model_id).await.contains("primary"));
        if !owns_fetch {
            assert_eq!(seen.lock().unwrap().len(), before + 2);
        }
        run_cli_json(
            root,
            &[
                "plugin",
                "account",
                "use",
                "default",
                "--id",
                provider_id,
                "--json",
            ],
            &[],
        )
        .await;
    }
    verify_seat_identity(root, provider_id, picker_id, &ids, owns_fetch).await;
}

async fn install_seats(
    root: &Path,
    provider_id: &str,
    picker_id: &str,
    origin: &str,
    owns_fetch: bool,
) -> Vec<String> {
    let provider = root.join("provider");
    let picker = root.join("picker");
    fs::create_dir(&provider).unwrap();
    fs::create_dir(&picker).unwrap();
    let mut provider_manifest = json!({
        "id":provider_id,"name":"Seat provider","description":"Account pool fixture","version":"1.0.0",
        "schema_version":2,"plugin_api":{"major":1,"min_minor":1,"max_minor":1},
        "kinds":["provider"],"runtime":{"kind":"node_stdio","entry":"index.mjs"},
        "requires":["provider.http@1","provider.account_pool@1","auth.refresh@1","auth.import@1"],
        "capabilities":{"provider":{"provider_id":provider_id,"display_name":"Seat provider",
            "protocol":"openai_chat","base_url":format!("{origin}/v1"),"fast_path_http":true,
            "credential_purpose":"session"}},
        "permissions":{"secrets":"own_namespace","upstream_origins":[origin],"fs_data":true,
            "credentials":{"provider.account_pool":["session"],"provider.prepare_request":["session","other"],
                "auth.refresh":["session"], "auth.import":["session"]}},
        "settings_schema":[{"key":"session","label":"Session","kind":"secret"},{"key":"other","label":"Other","kind":"secret"}]
    });
    if owns_fetch {
        provider_manifest["requires"]
            .as_array_mut()
            .unwrap()
            .push(json!("provider.fetch@1"));
        provider_manifest["capabilities"]["provider"]["fast_path_http"] = json!(false);
        provider_manifest["permissions"]["read_body"] = json!(true);
        provider_manifest["permissions"]["mutate_body"] = json!(true);
        provider_manifest["permissions"]["credentials"]["provider.fetch"] =
            json!(["session", "other"]);
    }
    fs::write(
        provider.join("mixin-plugin.json"),
        provider_manifest.to_string(),
    )
    .unwrap();
    fs::write(provider.join("index.mjs"), r#"
import readline from 'node:readline';
import {existsSync,writeFileSync} from 'node:fs';
import {join} from 'node:path';
const streams = new Map();
function send(id,result){console.log(JSON.stringify({jsonrpc:'2.0',id,result}));}
readline.createInterface({input:process.stdin}).on('line', (line) => {
  const {id,method,params:p}=JSON.parse(line);
  if(method==='plugin.handshake') {
    return send(id,{api:p.api,accepted:p.offered,implemented_actions:[],
      implemented_methods:['provider.prepare_request','provider.list_models','auth.refresh','auth.import',
        ...(p.offered.includes('provider.fetch@1')?['provider.fetch','provider.fetch_read']:[])]});
  }
  if(method==='provider.list_models')return send(id,{models:[{id:'m'}]});
  if(method==='auth.import')return send(id,{credential_update:{
    key:'session',expected_revision:p.input.credential_revision,value:p.input.text,
    expires_at_ms:Date.now()+300000,
  }});
  if(method==='provider.fetch_close') { streams.delete(p.id); return; }
  if(method==='provider.fetch_read') {
    const chunk=streams.get(p.input.id);
    streams.delete(p.input.id);
    return send(id,chunk?{chunk}:{done:true});
  }
  const key=Object.keys(p.credentials||{});
  if(key.length!==1||key[0]!=='session'||p.input.account_ref!==p.account_ref||p.auth_key!=='session')
    return console.log(JSON.stringify({jsonrpc:'2.0',id,error:{code:-32000,message:'invalid seat projection'}}));
  const value=p.credentials.session;
  if(method==='auth.refresh') {
    const finish=()=>send(id,{credential_update:{
      key:'session',expected_revision:p.input.credential_revision,value:value+'-renewed',
      expires_at_ms:Date.now()+300000,
    }});
    const hold=join(process.env.MIXIN_PLUGIN_DATA_DIR,'hold');
    if(!existsSync(hold))return finish();
    writeFileSync(hold+'.started','ready');
    const check=setInterval(()=>{
      if (!existsSync(hold)) { clearInterval(check); finish(); }
    },20);
    return;
  }
  if(method==='provider.fetch') {
    const first=value.endsWith('FIRST');
    const rejected=value.endsWith('SECOND');
    if(!rejected) {
      const line='data: '+JSON.stringify({id:'fixture',model:'m',
          choices:[{index:0,delta:{content:first?'primary':'secondary'},finish_reason:'stop'}]})+'\n\ndata: [DONE]\n\n';
      streams.set(p.input.id,Buffer.from(line).toString('base64'));
    }
    return setTimeout(()=>send(id,{status:rejected?401:200,headers:{'content-type':'text/event-stream'}}),first?70:5);
  }
  setTimeout(()=>send(id,{headers:{Authorization:'Bearer '+value}}),value.endsWith('FIRST') ? 70 : 5);
});
"#).unwrap();
    fs::write(picker.join("mixin-plugin.json"),json!({
        "id":picker_id,"name":"Seat picker","description":"Account selection fixture","version":"1.0.0",
        "schema_version":2,"plugin_api":{"major":1,"min_minor":1,"max_minor":1},
        "kinds":["middleware"],"runtime":{"kind":"node_stdio","entry":"index.mjs"},
        "requires":["gateway.on_account@1"],"permissions":{"fs_data":true}
    }).to_string()).unwrap();
    fs::write(picker.join("index.mjs"),r#"
import readline from 'node:readline';
import {appendFileSync} from 'node:fs';
import {join} from 'node:path';
let index=0;
for await (const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p}=JSON.parse(line);
  let result;
  if(method==='plugin.handshake') {
    result={api:p.api,accepted:p.offered,implemented_actions:[],implemented_methods:['gateway.on_account']};
  } else if (p.input.provider_id===process.env.MIXIN_PLUGIN_ID.replace('-picker','-provider')) {
    if(p.input.seats.length)throw Error('unrelated account list');
    result={};
  } else {
    const seats=p.input.seats;
    if(p.credentials||seats.length!==2||JSON.stringify(seats).includes('SYNTHETIC')||
      seats.some(s=>Object.keys(s).sort().join(',')!=='account_ref,enabled,expires_at_ms,selected')) {
      console.log(JSON.stringify({jsonrpc:'2.0',id,error:{code:-32000,message:'invalid seat projection'}}));
      continue;
    }
    const choose=(index++ % 2)===0;
    const folder=process.env.MIXIN_PLUGIN_DATA_DIR;
    appendFileSync(join(folder,'seat-refs'),seats.map(s=>s.account_ref).join('\n')+'\n');
    appendFileSync(join(folder,'seat-status'),JSON.stringify(seats)+'\n');
    result={account_ref:seats.find(s=>s.selected===choose).account_ref};
  }
  console.log(JSON.stringify({jsonrpc:'2.0',id,result}));
}
"#).unwrap();
    let mut install_args = vec![
        "plugin",
        "install",
        provider.to_str().unwrap(),
        "--json",
        "--grant",
        "provider.http@1",
        "--grant",
        "provider.account_pool@1",
        "--grant",
        "auth.refresh@1",
        "--grant",
        "auth.import@1",
        "--grant-origin",
        origin,
        "--grant-credential",
        "provider.account_pool:session",
        "--grant-credential",
        "provider.prepare_request:session",
        "--grant-credential",
        "provider.prepare_request:other",
        "--grant-credential",
        "auth.refresh:session",
        "--grant-credential",
        "auth.import:session",
    ];
    if owns_fetch {
        install_args.extend([
            "--grant",
            "provider.fetch@1",
            "--grant-credential",
            "provider.fetch:session",
            "--grant-credential",
            "provider.fetch:other",
        ]);
    }
    run_cli_json(root, &install_args, &[]).await;
    run_cli_json(
        root,
        &[
            "plugin",
            "install",
            picker.to_str().unwrap(),
            "--json",
            "--grant",
            "gateway.on_account@1",
        ],
        &[],
    )
    .await;
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            provider_id,
            "--secrets-json=@env:SEAT_FIXTURE",
            "--json",
        ],
        &[(
            "SEAT_FIXTURE",
            r#"{"session":"SYNTHETIC-FIRST","other":"SYNTHETIC-NONSEAT"}"#,
        )],
    )
    .await;
    let import = root.join("second");
    fs::write(&import, "SYNTHETIC-SECOND").unwrap();
    let profiles = run_cli_json(
        root,
        &[
            "plugin",
            "account",
            "import",
            "second",
            "--id",
            provider_id,
            "--file",
            import.to_str().unwrap(),
            "--format",
            "provider",
            "--json",
        ],
        &[],
    )
    .await;
    if owns_fetch {
        let path = root
            .join("native-plugins/secrets")
            .join(format!("{provider_id}.json"));
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        state["expires_at_ms"]["@profile/session/second"] = json!(1);
        fs::write(path, state.to_string()).unwrap();
    }
    profiles["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["account_ref"].as_str().unwrap().to_owned())
        .collect()
}

fn seat_upstream(seen: Arc<Mutex<Vec<String>>>) -> Router {
    Router::new().route("/v1/chat/completions", post({
        move |headers: HeaderMap| {
            let seen = seen.clone();
            async move {
                let credential = headers.get("authorization").and_then(|value| value.to_str().ok()).unwrap_or_default();
                seen.lock().unwrap().push(credential.to_owned());
                if credential == "Bearer SYNTHETIC-SECOND" {
                    return (StatusCode::UNAUTHORIZED, "expired").into_response();
                }
                let selected = if credential == "Bearer SYNTHETIC-SECOND-renewed" { "secondary" }
                    else if credential == "Bearer SYNTHETIC-FIRST" { "primary" } else { "invalid" };
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {}\n\ndata: [DONE]\n\n", json!({
                        "id":"fixture","model":"m","choices":[{"index":0,"delta":{"content":selected},"finish_reason":"stop"}]
                    })),
                ).into_response()
            }
        }
    }))
}

async fn switch_during_renewal(root: &Path, provider_id: &str, enabled: bool) {
    if !enabled {
        return;
    }
    let hold = root
        .join("native-plugins/data")
        .join(provider_id)
        .join("hold");
    fs::write(&hold, "pause").unwrap();
    tokio::time::timeout(Duration::from_secs(12), async {
        while !hold.with_extension("started").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("provider did not start renewal");
    run_cli_json(
        root,
        &[
            "plugin",
            "account",
            "use",
            "second",
            "--id",
            provider_id,
            "--json",
        ],
        &[],
    )
    .await;
    fs::remove_file(&hold).unwrap();
}

async fn verify_seat_identity(
    root: &Path,
    provider_id: &str,
    picker_id: &str,
    ids: &[String],
    owns_fetch: bool,
) {
    let after = run_cli_json(
        root,
        &["plugin", "account", "list", "--id", provider_id, "--json"],
        &[],
    )
    .await;
    let exposed = fs::read_to_string(
        root.join("native-plugins/data")
            .join(picker_id)
            .join("seat-refs"),
    )
    .expect("router-visible seats");
    assert_eq!(
        exposed
            .lines()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        2
    );
    assert!(ids.iter().all(|id| !exposed.contains(id)));
    if owns_fetch {
        let file = fs::read_to_string(
            root.join("native-plugins/data")
                .join(picker_id)
                .join("seat-status"),
        )
        .unwrap();
        let rows: Vec<Value> = file
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            rows.iter()
                .flat_map(|rows| rows.as_array().unwrap())
                .any(|seat| seat["selected"] == false
                    && seat["expires_at_ms"] == 1
                    && seat["enabled"] == true)
        );
    }
    for row in after["profiles"].as_array().unwrap() {
        assert!(ids.iter().any(|id| row["account_ref"] == id.as_str()));
        assert_eq!(row["selected"], row["name"] == "default");
        if row["name"] == "second" {
            assert!(row["expires_at_ms"].is_u64());
        }
    }
}
