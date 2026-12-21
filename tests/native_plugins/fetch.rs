//! Exercise a provider-owned fetch with a real SDK and no vendor connection.
use super::*;
use std::fs;

#[tokio::test]
async fn scoped_provider_fetch_returns_a_stream_and_runs_response_hooks() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("fetcher");
    fs::create_dir(&source).unwrap();
    let origin = "http://127.0.0.1:9";
    let mut manifest = json!({
        "id":"transport","name":"Test transport","version":"1.0.0","description":"Loopback transport",
        "schema_version":2,"plugin_api":{"major":1,"min_minor":1,"max_minor":1},
        "runtime":{"kind":"node_stdio","entry":"index.mjs"},"kinds":["provider","middleware","probe"],
        "requires":["provider.http@1","provider.fetch@1","gateway.on_event@1","gateway.on_response@1","probe.active@1"],
        "capabilities":{"probe":{"enabled":true},"provider":{"provider_id":"transport","display_name":"Demo","protocol":"openai_chat","base_url":origin,"fast_path_http":false}},
        "permissions":{"read_body":true,"mutate_body":true,"secrets":"own_namespace","upstream_origins":[origin],"credentials":{"provider.fetch":["key"]}},
        "settings_schema":[{"key":"key","label":"Test","kind":"secret"}]
    });
    fs::write(
        source.join("mixin-sdk.mjs"),
        include_str!("../../skills/mixin-plugin-development/assets/hello-mixin-sdk/mixin-sdk.mjs"),
    )
    .unwrap();
    fs::write(source.join("index.mjs"),r#"
import {serve} from './mixin-sdk.mjs';
import fs from 'node:fs';
import {join} from 'node:path';
let dropEnd=false, empty=false;
serve({mixin:{
 probe:{
   plan:()=>({challenges:[{id:'probe',prompt:'test',max_tokens:16}]}),
   analyze:({input})=>({summary:'checked',data:{answered:input.observations[0].output_text}}),
 },
 provider:{
   listModels:()=>({models:[{id:'demo',supports_image:true,supports_web_search:false,
     supports_function_tools:true,description:'Test model',ratio:'x0.25',price_type:'credits',
     inputs:['text','image'],outputs:['text'],temperature:false,service_tiers:['priority'],
     cost:{input:2,output:8},variants:['low','high']}]}),
   fetch: async({mixin,input})=>{
     dropEnd=JSON.stringify(input.body).includes('drop-end');
     empty=JSON.stringify(input.body).includes('empty-end');
     if(input.context.kind==='probe' && mixin.credentials.get('key')==='demo-key')
       return Response.json({model:'demo',choices:[{message:{content:'probe-output'},finish_reason:'stop'}]});
     if(!input.context.agent || input.context.has_fallback!==false || !input.context.request_id)throw Error('missing provider context');
     if(JSON.stringify(input.body).includes('hold-open')){
       const folder=process.env.MIXIN_PLUGIN_DATA_DIR;
       return new Response(new ReadableStream({
          start(c){
            c.enqueue(new TextEncoder().encode('data: {"model":"demo","choices":[{"index":0,"delta":{"content":"first"}}]}\n\n'));
          },
          pull(){
            fs.writeFileSync(join(folder,'waiting'),'1');
            return new Promise(()=>{});
          },
          cancel(){fs.writeFileSync(join(folder,'aborted'),'1')}
       }),{headers:{'content-type':'text/event-stream'}});
     }
     if(mixin.credentials.get('key')!=='demo-key'||input.body.model!=='demo'||input.method!=='POST'||!input.url.startsWith('http://127.0.0.1:9/')||JSON.stringify(input).includes('client-secret'))throw Error('projection');
     const stream=new ReadableStream({start(c){
       for(const text of ['one','two'])c.enqueue(new TextEncoder().encode('data: '+JSON.stringify({id:'demo',model:'demo',choices:[{index:0,delta:{content:text},finish_reason:text==='two'?'stop':null}]})+'\n\n'));
       c.enqueue(new TextEncoder().encode('data: [DONE]\n\n'));c.close();
     }});
     return new Response(stream,{headers:{'content-type':'text/event-stream'}});
   }
 },
 gateway:{
   onEvent:({input,mixin})=>{
     if(mixin.credentials.has('key'))throw Error('leak');
     const body=input.body;
     if(body.type==='response.completed' && dropEnd)return mixin.gateway.drop();
     if(body.type==='response.completed' && empty)return mixin.gateway.fail('empty_reply');
     if(body.type==='response.output_text.delta' && body.delta==='one')return mixin.gateway.drop();
     if(body.type==='response.output_text.delta')return mixin.gateway.replace({...body,delta:'rewritten-'+body.delta});
     return {};
   },
   onResponse:({input,mixin})=>mixin.gateway.replace({...input.body,metadata:{test:'checked-terminal'}})
 }
}});
"#).unwrap();
    let args = [
        "plugin",
        "install",
        source.to_str().unwrap(),
        "--grant=provider.http@1",
        "--grant=provider.fetch@1",
        "--grant=probe.active@1",
        "--grant=gateway.on_event@1",
        "--grant=gateway.on_response@1",
        "--grant-origin",
        origin,
        "--grant-credential=provider.fetch:key",
        "--json",
    ];
    manifest["permissions"]["read_body"] = json!(false);
    fs::write(source.join("mixin-plugin.json"), manifest.to_string()).unwrap();
    let rejected = common::tokio_cli(root)
        .arg("--no-tui")
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(!rejected.status.success());
    manifest["permissions"]["read_body"] = json!(true);
    fs::write(source.join("mixin-plugin.json"), manifest.to_string()).unwrap();
    run_cli_json(root, &args, &[]).await;
    run_cli_json(
        root,
        &[
            "plugin",
            "config",
            "set",
            "--id",
            "transport",
            "--secrets-json",
            r#"{"key":"demo-key"}"#,
            "--json",
        ],
        &[],
    )
    .await;
    let path = root.join("config.json");
    let stored = load_stored_config_from_path(&path).unwrap().unwrap();
    let model = &stored
        .providers
        .iter()
        .find(|p| p.id == "plugin-transport")
        .unwrap()
        .cached_models[0];
    assert_eq!(model.supports_image, Some(true));
    assert_eq!(model.supports_function_tools, Some(true));
    assert_eq!(model.supports_web_search, Some(false));
    assert_eq!(model.ratio.as_deref(), Some("x0.25"));
    let catalog = run_cli_json(root, &["plugin", "models", "transport", "--json"], &[]).await;
    assert_eq!(catalog["models"][0]["inputs"], json!(["text", "image"]));
    assert_eq!(catalog["models"][0]["cost"]["output"].as_f64(), Some(8.0));
    assert_eq!(catalog["models"][0]["temperature"], false);
    let probe = run_cli_json(
        root,
        &[
            "plugin",
            "probe",
            "--id=transport",
            "--provider=plugin-transport",
            "--model=demo",
            "--json",
        ],
        &[],
    )
    .await;
    assert_eq!(probe["data"]["answered"], "probe-output");
    let mut cfg = gateway_config_from(stored);
    let long = build_test_router_with_config_path(cfg.clone(), &path);
    cfg.request_timeout = Duration::from_secs(2);
    let router = build_test_router_with_config_path(cfg, &path);
    let answer = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("x-private", "client-secret")
                .header("user-agent", "codex_cli_rs/1.0")
                .body(Body::from(
                    json!({"model":"demo-plugin-transport","input":"hello","stream":true})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = answer.status();
    let wire = String::from_utf8(
        answer
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(status, StatusCode::OK, "{wire}");
    assert!(
        wire.contains("rewritten-two") && wire.contains("checked-terminal"),
        "{wire}"
    );
    assert!(
        !wire.contains("onetwo"),
        "snapshot exposed pre-transform content: {wire}"
    );
    let whole = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":"demo-plugin-transport","input":"hello","stream":false})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let result: Value =
        serde_json::from_slice(&whole.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(result["output"][0]["content"][0]["text"], "rewritten-two");
    assert!(
        !wire.contains("\"delta\":\"one\"") && !wire.contains("demo-key"),
        "{wire}"
    );
    let answer = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":"demo-plugin-transport","input":"drop-end","stream":true})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let wire = String::from_utf8(
        answer
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(wire.matches("event: response.failed").count(), 1, "{wire}");
    assert!(!wire.contains("event: response.completed"));
    let rejected = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":"demo-plugin-transport","input":"empty-end","stream":true})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let wire = String::from_utf8(
        rejected
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(wire.matches("event: response.failed").count(), 1, "{wire}");
    assert!(
        wire.contains("empty_reply") && !wire.contains("event: response.completed"),
        "{wire}"
    );
    let data = root.join("native-plugins/data/transport");
    for (server, revoke) in [(router, false), (long, true)] {
        let answer = server
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/responses")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"model":"demo-plugin-transport","input":"hold-open","stream":true})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let collect =
            tokio::spawn(async move { answer.into_body().collect().await.unwrap().to_bytes() });
        tokio::time::timeout(Duration::from_secs(4), async {
            while !data.join("waiting").exists() {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        if revoke {
            run_cli_json(root, &["plugin", "disable", "transport", "--json"], &[]).await;
        }
        let bytes = tokio::time::timeout(Duration::from_secs(6), collect)
            .await
            .expect("provider stream survived timeout or revocation")
            .unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("response.failed"));
        tokio::time::timeout(Duration::from_secs(3), async {
            while !data.join("aborted").exists() {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        fs::remove_file(data.join("waiting")).unwrap();
        fs::remove_file(data.join("aborted")).unwrap();
    }
}
