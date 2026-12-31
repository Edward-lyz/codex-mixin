use super::*;

const HANDOFF: &[&str] = &["service", "ensure", "--after-update", "--json"];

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
async fn desktop_update_restarts_even_with_active_request_and_keeps_the_endpoint() {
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
    let upgraded = handoff(root).await;
    // Updating explicitly authorizes interruption. The blocked upstream was
    // never released; the old in-flight turn cannot have completed normally.
    if let Ok(Ok(response)) = reply.await
        && let Ok(body) = response.text().await
    {
        assert!(!body.contains("response.completed"), "{body}");
    }
    upstream.release.notify_one();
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
fn manager_upgrade_restarts_once_preserves_other_profiles_and_retries_unless_stopped() {
    run_manager_fixture("handoff");
}

#[cfg(target_os = "linux")]
#[test]
fn managed_restart_accepts_only_a_vacated_owner_after_native_stop() {
    run_manager_fixture("managed-restart");
}

#[cfg(target_os = "linux")]
fn run_manager_fixture(scenario: &str) {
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
        .arg(scenario)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn launch_agent_file_limit_migration() {
    use codex_mixin::platform::{
        StartupServiceSpec, home_dir_required, install_startup_service,
        startup_service_matches_gateway, startup_service_status,
    };
    use std::process::Command;

    // Run the native installer in a private HOME without loading a launchd job
    // or changing the environment of other tests in this process.
    const ROOT: &str = "MIXIN_TEST_LAUNCH_AGENT_ROOT";
    let Some(root) = std::env::var_os(ROOT) else {
        let directory = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        common::isolate(&mut child, directory.path());
        let status = child
            .env(ROOT, directory.path())
            .arg("--exact")
            .arg("update_handoff::launch_agent_file_limit_migration")
            .status()
            .unwrap();
        assert!(status.success());
        assert!(directory.path().join("home/Library/LaunchAgents").is_dir());
        return;
    };

    let root = std::path::PathBuf::from(root);
    let home = home_dir_required().unwrap();
    assert_eq!(home, root.join("home"));
    let id = std::env::var("CODEX_GATEWAY_SERVICE_ID").unwrap();
    assert!(id.starts_with("test-"));
    let path = home
        .join("Library/LaunchAgents")
        .join(format!("local.codex-mixin.{id}.service.plist"));
    // The status probe allows two seconds for --version. Give a freshly
    // linked CLI its first launch under the normal test command timeout.
    let version = daemon_control(&root, &["--version"]).await;
    assert!(version.status.success(), "{version:?}");
    let cli = common::cli(&root);
    let codex_home = root.join("codex");
    let spec = StartupServiceSpec {
        executable: std::path::Path::new(cli.get_program()),
        log_file: &root.join("gateway.log"),
        config_path: &root.join("config.json"),
        saved_location: None,
        codex_home: Some(&codex_home),
    };
    install_startup_service(&spec).unwrap();
    let output = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-", "--"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let mut plist: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plist["SoftResourceLimits"]["NumberOfFiles"], 1024);
    assert!(plist.get("HardResourceLimits").is_none());
    assert!(startup_service_status(&spec).unwrap().current);

    // A previously generated agent still belongs to this gateway. Only its
    // definition needs refreshing. Respect a larger explicit soft limit.
    plist.as_object_mut().unwrap().remove("SoftResourceLimits");
    fs::write(&path, plist.to_string()).unwrap();
    assert!(startup_service_matches_gateway(&spec, None).unwrap());
    assert!(!startup_service_status(&spec).unwrap().current);
    plist["SoftResourceLimits"] = json!({"NumberOfFiles": 256});
    fs::write(&path, plist.to_string()).unwrap();
    assert!(!startup_service_status(&spec).unwrap().current);
    plist["SoftResourceLimits"]["NumberOfFiles"] = json!(4096);
    fs::write(&path, plist.to_string()).unwrap();
    assert!(startup_service_status(&spec).unwrap().current);
}
