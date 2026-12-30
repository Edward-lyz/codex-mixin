use super::*;

const HANDOFF: &[&str] = &["service", "ensure", "--if-idle", "--json"];

async fn handoff(root: &std::path::Path) -> Value {
    let report = daemon_control(root, HANDOFF).await;
    assert!(
        report.status.success(),
        "{}",
        String::from_utf8_lossy(&report.stderr)
    );
    serde_json::from_slice(&report.stdout).unwrap()
}

// Wait for the real config watcher to publish a committed change before
// changing the fixture version; its initial pass also writes runtime.json.
async fn wait_for_live_config(root: &std::path::Path) {
    let path = root.join("config.json");
    let mut config = load_stored_config_from_path(&path).unwrap().unwrap();
    config.providers[0].display_name = "Update handoff fixture".into();
    save_stored_config_to_path(&path, &config).unwrap();
    let out = daemon_control(root, &["service", "status", "--json"]).await;
    assert!(out.status.success(), "{out:?}");
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    let wanted = status["config_revision"].as_u64().unwrap();
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            let runtime: Value =
                serde_json::from_slice(&fs::read(root.join("runtime.json")).unwrap()).unwrap();
            if runtime["config_fingerprint"].as_u64() == Some(wanted) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

// The daemon fixture uses the real listener and both lifetime locks. Change only
// its reported release, as in daemon_upgrade_keeps_bind_mode.
fn report_version(root: &std::path::Path, version: &str) -> Value {
    let path = root.join("runtime.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["version"] = json!(version);
    fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
    record
}

#[tokio::test]
async fn finished_turn_allows_desktop_upgrade_without_restarting_an_active_gateway() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_local_gateway_config(root);
    let upstream = spawn_blocking_quota_warmup_upstream("finish".into()).await;
    let path = root.join("config.json");
    let mut config = load_stored_config_from_path(&path).unwrap().unwrap();
    let provider = &mut config.providers[0];
    provider.base_url = upstream.url;
    provider.protocol = codex_mixin::provider::ProviderProtocol::OpenAiResponses;
    provider.api_path = "/v1/responses".into();
    provider.selected_models = vec!["finish".into()];
    provider.cached_models[0].id = "finish".into();
    save_stored_config_to_path(&path, &config).unwrap();
    let _cleanup = DaemonGuard(root);
    let log = root.join("chosen.log");
    let started = daemon_control(
        root,
        &[
            "start",
            "--daemon",
            "--bind",
            "127.0.0.1:0",
            "--log-file",
            log.to_str().unwrap(),
        ],
    )
    .await;
    assert!(started.status.success(), "{started:?}");

    wait_for_live_config(root).await;
    let newer = report_version(root, "9999.0.0");
    assert_eq!(handoff(root).await["pid"], newer["pid"]);
    let old = report_version(root, "0.0.0");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    let reply = tokio::spawn(
        client
            .post(format!(
                "http://{}/v1/responses",
                old["bind"].as_str().unwrap()
            ))
            .json(&json!({"model":"finish-local","input":"hello","stream":true}))
            .send(),
    );
    tokio::time::timeout(STARTUP_TIMEOUT, upstream.blocked.notified())
        .await
        .unwrap();
    let busy = handoff(root).await;
    assert_eq!(busy["pid"], old["pid"]);
    assert_eq!(busy["activity"]["active_requests"], 1);

    upstream.release.notify_one();
    let body = reply
        .await
        .unwrap()
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("response.completed"), "{body}");
    let upgraded = handoff(root).await;
    assert_eq!(
        upgraded["gateway_version"],
        env!("CARGO_PKG_VERSION"),
        "{upgraded}"
    );
    assert_ne!(upgraded["pid"], old["pid"]);
    assert_eq!(upgraded["bind"], old["bind"]);
    assert_eq!(upgraded["log"], log.to_str().unwrap());
    assert_eq!(handoff(root).await["pid"], upgraded["pid"]);
    // A new turn, sent to exactly the address used by the old client, is
    // answered by the new listener. Both records name this single owner.
    let daemon: Value =
        serde_json::from_slice(&fs::read(root.join("daemon.json")).unwrap()).unwrap();
    let runtime: Value =
        serde_json::from_slice(&fs::read(root.join("runtime.json")).unwrap()).unwrap();
    for key in ["pid", "bind", "started_at"] {
        assert_eq!(daemon[key], runtime[key]);
    }
    upstream.release.notify_one();
    let body = client
        .post(format!(
            "http://{}/v1/responses",
            old["bind"].as_str().unwrap()
        ))
        .json(&json!({"model":"finish-local","input":"new generation","stream":true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("response.completed"), "{body}");
    let stopped = daemon_control(root, &["stop", "--allow-codex-disconnect"]).await;
    assert!(stopped.status.success(), "{stopped:?}");
    assert_eq!(handoff(root).await["gateway"], "stopped");
}

#[tokio::test]
async fn desktop_upgrade_leaves_an_independent_foreground_gateway_in_place() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_local_gateway_config(root);
    let mut foreground = common::Gateway(
        common::tokio_cli(root)
            .args(["start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    wait_for_runtime(&root.join("runtime.json"), &mut foreground.0).await;
    wait_for_live_config(root).await;
    let old = report_version(root, "0.0.0");
    let status = handoff(root).await;
    assert_eq!(status["gateway"], "running");
    assert_eq!(status["gateway_version"], "0.0.0");
    assert_eq!(status["bind"], old["bind"]);
    assert!(foreground.0.try_wait().unwrap().is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn manager_upgrade_gates_late_http_and_ws_turns_preserves_other_profiles_and_retries_unless_stopped()
 {
    let directory = tempfile::tempdir().unwrap();
    let cli = common::cli(directory.path());
    let mut harness = std::process::Command::new("python3");
    common::isolate(&mut harness, directory.path());
    let run = harness
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/gateway_startup/update_manager.py"
        ))
        .arg(cli.get_program())
        .arg(directory.path())
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}
