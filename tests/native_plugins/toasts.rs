use super::*;
use std::fs;

#[tokio::test]
async fn scoped_plugin_toast_is_visible_only_for_current_installation() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let source = home.join("plugin");
    fs::create_dir(&source).unwrap();
    let manifest = json!({
        "schema_version":2,"id":"notifier","version":"1.0.0","name":"Notice","description":"Local test",
        "plugin_api":{"major":1,"min_minor":1,"max_minor":1},"kinds":["tools"],
        "runtime":{"kind":"node_stdio","entry":"index.mjs"},"requires":["ui.action@1","host.toast@1"],
        "ui":{"actions":[{"id":"notify","label":"Notify"}]},
        "settings_schema":[{"key":"token","label":"Test","kind":"secret"}],
        "permissions":{"secrets":"own_namespace","credentials":{"action.run/notify":["token"]}}
    });
    fs::write(source.join("mixin-plugin.json"), manifest.to_string()).unwrap();
    fs::write(
        source.join("mixin-sdk.mjs"),
        include_str!("../../skills/mixin-plugin-development/assets/hello-mixin-sdk/mixin-sdk.mjs"),
    )
    .unwrap();
    fs::write(source.join("index.mjs"),r#"
import {serve} from './mixin-sdk.mjs';
serve({capabilities:['ui.action@1','host.toast@1'],actions:['notify'],mixin:{action:{
 run:async({mixin})=>{
   await mixin.tui.showToast({title:'Check',message:'Done '+mixin.credentials.get('token'),variant:'success'});
   return {ok:true,message:'ok'};
 }
}}});
"#).unwrap();
    run_cli_json(
        home,
        &[
            "plugin",
            "install",
            source.to_str().unwrap(),
            "--grant=ui.action@1",
            "--grant=host.toast@1",
            "--grant-credential=action.run/notify:token",
            "--json",
        ],
        &[],
    )
    .await;
    run_cli_json(
        home,
        &[
            "plugin",
            "config",
            "set",
            "--id=notifier",
            "--secrets-json",
            r#"{"token":"fixture-private"}"#,
            "--json",
        ],
        &[],
    )
    .await;
    run_cli_json(
        home,
        &[
            "plugin",
            "action",
            "--id=notifier",
            "--action=notify",
            "--json",
        ],
        &[],
    )
    .await;
    let status = run_cli_json(home, &["plugin", "status", "--json"], &[]).await;
    assert_eq!(status["toasts"][0]["plugin_id"], "notifier");
    assert_eq!(status["toasts"][0]["variant"], "success");
    assert!(
        status["toasts"][0]["message"]
            .as_str()
            .unwrap()
            .starts_with("Done ")
    );
    assert!(!status.to_string().contains("fixture-private"));
    run_cli_json(home, &["plugin", "disable", "notifier", "--json"], &[]).await;
    assert_eq!(
        run_cli_json(home, &["plugin", "status", "--json"], &[]).await["toasts"],
        json!([])
    );
}
