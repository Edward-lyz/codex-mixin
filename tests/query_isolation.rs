use std::fs;

use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{CONFIG_VERSION, ProviderModel, ProviderModelSource, ProviderPreset};

mod common;

#[test]
fn models_is_discoverable_and_keeps_hints_out_of_model_ids_and_json() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let query = |args: &[&str]| {
        let output = common::cli(root)
            .arg("--no-tui")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output
    };
    let help = query(&["--help"]);
    assert!(
        String::from_utf8_lossy(&help.stdout)
            .lines()
            .any(|line| line.split_whitespace().next() == Some("models"))
    );
    let model_help = query(&["models", "--help"]);
    assert!(String::from_utf8_lossy(&model_help.stdout).contains("codex-mixin service status"));

    let mut provider = ProviderPreset::Custom.create("east", "fixture");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.cached_models = ["chat", "other"]
        .map(|id| ProviderModel {
            id: id.to_owned(),
            ..Default::default()
        })
        .to_vec();
    provider.selected_models.clear();
    let mut config = StoredGatewayConfig {
        providers: vec![provider],
        ..Default::default()
    };
    let path = root.join("config.json");
    save_stored_config_to_path(&path, &config).unwrap();

    let empty = query(&["models"]);
    assert!(empty.stdout.is_empty());
    let hint = String::from_utf8_lossy(&empty.stderr);
    assert!(hint.contains("codex-mixin provider list"), "{hint}");
    assert!(hint.contains("codex-mixin doctor --quick"), "{hint}");
    let models = || {
        serde_json::from_slice::<serde_json::Value>(&query(&["models", "--json"]).stdout).unwrap()
    };
    assert_eq!(models(), serde_json::json!([]));

    config.providers[0].selected_models.push("chat".to_owned());
    save_stored_config_to_path(&path, &config).unwrap();
    let list = query(&["models"]);
    assert_eq!(String::from_utf8_lossy(&list.stdout).trim(), "chat-east");
    let catalog = models();
    assert_eq!(catalog.as_array().unwrap().len(), 1);
    assert_eq!(catalog[0]["id"], "chat-east");
    assert_eq!(catalog[0]["owned_by"], "east");
}

#[test]
fn info_and_provider_list_ignore_corrupted_managed_client_config() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("gateway.json");
    let codex_home = directory.path().join("codex");
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(
        codex_home.join("config.toml"),
        "# codex-mixin managed config.\n[model_providers",
    )
    .unwrap();
    let mut provider = ProviderPreset::Custom.create("static", "upstream-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["model".to_owned()];
    provider.cached_models = vec![ProviderModel {
        id: "model".to_owned(),
        ..ProviderModel::default()
    }];
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            config_version: CONFIG_VERSION,
            providers: vec![provider],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();

    for args in [
        &["info", "--json"][..],
        &["providers", "list", "--json"][..],
    ] {
        let output = common::cli(directory.path())
            .args(args)
            .env("CODEX_GATEWAY_CONFIG", &config_path)
            .env("CODEX_HOME", &codex_home)
            .env("HOME", directory.path().join("home"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{:?} failed because of an unrelated client config: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
    }
}

#[test]
fn doctor_checks_the_same_log_as_service_logs_without_copying_error_text() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let default_log = root.join("gateway.log");
    let custom_log = root.join("another gateway.log");
    let daemon = root.join("daemon.json");
    fs::write(&default_log, "now INFO default gateway\n").unwrap();
    fs::write(
        &custom_log,
        "then ERROR previous run\nnow INFO gateway process starting\nnow ERROR private-upstream-detail\n",
    )
    .unwrap();
    let query = |args: &[&str]| {
        let output = common::cli(root)
            .current_dir(root)
            .env("CODEX_GATEWAY_LOG_FILE", &default_log)
            .arg("--no-tui")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    let check = || {
        let stdout = query(&["doctor", "--quick", "--json"]);
        assert!(!String::from_utf8_lossy(&stdout).contains("private-upstream-detail"));
        let report: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "gateway_log")
            .unwrap()
            .clone()
    };
    assert_eq!(check()["status"], "ok");

    let metadata = serde_json::json!({
        "pid": std::process::id(), "bind": "127.0.0.1:0", "started_at": 1,
        "log_file": custom_log,
    });
    fs::write(&daemon, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert_eq!(
        query(&["service", "logs", "-n", "1"]),
        b"now ERROR private-upstream-detail\n"
    );
    let warning = check();
    assert_eq!(warning["status"], "warning");
    assert_eq!(warning["detail"], metadata["log_file"]);
    assert!(
        warning["message"]
            .as_str()
            .unwrap()
            .contains("1 error line")
    );
    assert!(
        warning["fix_hint"]
            .as_str()
            .unwrap()
            .contains("service logs")
    );

    fs::remove_file(&custom_log).unwrap();
    fs::create_dir(&custom_log).unwrap();
    assert_eq!(check()["status"], "error");
    let mut legacy = metadata;
    legacy["log_file"] = serde_json::json!("gateway.log");
    fs::write(&daemon, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert_eq!(query(&["service", "logs"]), b"now INFO default gateway\n");
    let uncertain = check();
    assert_eq!(uncertain["status"], "warning");
    assert!(
        uncertain["fix_hint"]
            .as_str()
            .unwrap()
            .contains("startup directory")
    );
    fs::write(&daemon, "{").unwrap();
    assert_eq!(check()["status"], "error");
}

#[test]
fn doctor_finds_a_relative_daemon_log_after_changing_directories() {
    struct Daemon<'a>(&'a std::path::Path);
    impl Drop for Daemon<'_> {
        fn drop(&mut self) {
            let stopped = common::cli(self.0)
                .args(["--no-tui", "stop", "--allow-codex-disconnect"])
                .status();
            if !std::thread::panicking() {
                assert!(
                    stopped
                        .as_ref()
                        .is_ok_and(std::process::ExitStatus::success),
                    "{stopped:?}"
                );
            }
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let launch = root.join("launch");
    let query = root.join("query");
    fs::create_dir(&launch).unwrap();
    fs::create_dir(&query).unwrap();
    fs::write(query.join("local.log"), "now ERROR unrelated log\n").unwrap();
    let mut provider = ProviderPreset::Custom.create("static", "fixture");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["model".to_owned()];
    provider.cached_models = vec![ProviderModel {
        id: "model".to_owned(),
        ..Default::default()
    }];
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            official_selected_models: Some(Vec::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let _daemon = Daemon(root);
    let started = common::cli(root)
        .current_dir(&launch)
        .env("RUST_LOG", "info")
        .args([
            "--no-tui",
            "service",
            "start",
            "--bind",
            "127.0.0.1:0",
            "--log-file",
            "local.log",
        ])
        .status()
        .unwrap();
    assert!(started.success());
    let metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("daemon.json")).unwrap()).unwrap();
    let saved = std::path::Path::new(metadata["log_file"].as_str().unwrap());
    assert!(saved.is_absolute());
    assert_eq!(
        saved.canonicalize().unwrap(),
        launch.join("local.log").canonicalize().unwrap()
    );
    let run = |args: &[&str]| {
        let output = common::cli(root)
            .current_dir(&query)
            .arg("--no-tui")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    let logs = run(&["service", "logs"]);
    assert!(String::from_utf8_lossy(&logs).contains("gateway process starting"));
    let report: serde_json::Value =
        serde_json::from_slice(&run(&["doctor", "--quick", "--json"])).unwrap();
    let log = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "gateway_log")
        .unwrap();
    assert_eq!(log["detail"], metadata["log_file"]);
}
