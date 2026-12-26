//! A configuration written by an older Mixin keeps working after the Pi
//! compatibility plugin system was removed.
//!
//! The released binary stored providers owned by Pi plugins with the
//! `pi_plugin_package` / `pi_provider_id` pair and a loopback placeholder URL,
//! plus a top-level `pi_npm_registry`. Those fields no longer exist in the typed
//! model, so only the load-time migration can recognize and retire them. This
//! test drives the real CLI against an older configuration and pins the whole
//! upgrade contract: an older file still reads, reading never rewrites it, the
//! first write persists the current version together with a rollback snapshot,
//! and a route that pointed at a retired provider is reported disabled instead
//! of failing every later load.

use std::fs;

use serde_json::{Value, json};

mod common;

/// The loopback placeholder an older Mixin wrote for every Pi-owned provider.
const LEGACY_PI_BRIDGE_URL: &str = "http://127.0.0.1:0";

fn legacy_config(stored_version: u64) -> Value {
    json!({
        "config_version": stored_version,
        "gateway_bind": "127.0.0.1:4099",
        "pi_npm_registry": "https://registry.npmmirror.com",
        "providers": [
            {
                "id": "workbuddy",
                "display_name": "WorkBuddy",
                "enabled": true,
                "protocol": "open_ai_chat",
                "base_url": LEGACY_PI_BRIDGE_URL,
                "api_path": "/v1/chat/completions",
                "model_source": {"kind": "static"},
                "auth": {"header": "authorization_bearer", "api_key": ""},
                "selected_models": ["workbuddy/glm-4.7"],
                "cached_models": [{"id": "workbuddy/glm-4.7"}],
                "pi_plugin_package": "npm:pi-provider-workbuddy",
                "pi_provider_id": "workbuddy"
            },
            {
                "id": "mymodels",
                "display_name": "My Models",
                "enabled": true,
                "protocol": "open_ai_responses",
                "base_url": "https://upstream.invalid",
                "api_path": "/responses",
                "model_source": {"kind": "open_ai_compatible", "path": "/v1/models"},
                "auth": {"header": "authorization_bearer", "api_key": "sk-test"},
                "selected_models": ["model-a"]
            }
        ],
        "fusion_profiles": [],
        "failover_routes": [{"source": "workbuddy/glm-4.7", "fallbacks": ["mymodels/model-a"]}]
    })
}

fn run_ok(root: &std::path::Path, config_path: &std::path::Path, args: &[&str]) {
    let output = common::cli(root)
        .env("CODEX_GATEWAY_CONFIG", config_path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_json(root: &std::path::Path, config_path: &std::path::Path, args: &[&str]) -> Value {
    let output = common::cli(root)
        .env("CODEX_GATEWAY_CONFIG", config_path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{args:?} returned no JSON: {error}"))
}

fn provider_ids(value: &Value) -> Vec<String> {
    value["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|provider| provider["id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn importing_a_backup_preserves_unreadable_and_newer_configurations() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let source = root.join("source.json");
    let backup = root.join("portable.b64");
    let backup = backup.to_str().unwrap();
    fs::write(&source, serde_json::to_vec(&legacy_config(3)).unwrap()).unwrap();
    run_ok(root, &source, &["--no-tui", "config", "export", backup]);

    let config = root.join("config.json");
    let version = u64::from(codex_mixin::provider::CONFIG_VERSION);
    let import = ["--no-tui", "--json-errors", "config", "import", backup];
    for original in [
        String::new(),
        r#"{"config_version":3,"providers":["#.to_owned(),
        json!({"config_version": version, "providers": "private-local-value"}).to_string(),
        json!({"provider_preset": "private-local-value"}).to_string(),
        json!({"encryption": "private-local-value", "nonce": "", "ciphertext": ""}).to_string(),
        json!({"config_version": version + 1, "providers": [], "future": true}).to_string(),
    ] {
        fs::write(&config, &original).unwrap();
        for args in [&import[..], &["--no-tui", "config", "import", backup]] {
            let output = common::cli(root).args(args).output().unwrap();
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(!stderr.contains("private-local-value"));
            if args.contains(&"--json-errors") {
                let error: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
                let message = error["error"]["message"].as_str().unwrap();
                assert!(message.contains("left unchanged"));
            } else {
                assert!(stderr.contains("left unchanged"));
            }
            assert!(fs::read_to_string(&config).unwrap() == original);
            assert!(!root.join("config.json.key").exists());
        }
    }

    // A first restore and a confirmed replacement of readable state still work.
    fs::rename(&config, root.join("saved-original.json")).unwrap();
    #[cfg(unix)]
    {
        let link = root.join("linked.json");
        std::os::unix::fs::symlink(&config, &link).unwrap();
        let rejected = common::cli(root)
            .env("CODEX_GATEWAY_CONFIG", &link)
            .args(import)
            .output()
            .unwrap();
        assert!(!rejected.status.success());
        assert!(link.is_symlink());
    }
    run_ok(root, &config, &import);
    run_ok(
        root,
        &config,
        &["--no-tui", "provider", "disable", "mymodels"],
    );
    run_ok(root, &config, &import);
    let restored = run_json(
        root,
        &config,
        &["--no-tui", "config", "--scope", "stored", "--json"],
    );
    assert_eq!(provider_ids(&restored), ["mymodels"]);
    assert_eq!(restored["providers"][0]["enabled"], true);
}

#[test]
fn an_older_configuration_retires_pi_providers_and_upgrades_on_first_write() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config_path = root.join("config.json");
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&legacy_config(3)).unwrap(),
    )
    .unwrap();

    // Reading reports the current version without touching the stored file, so
    // an upgrade never strands a rollback during a read-only command.
    let listed = run_json(
        root,
        &config_path,
        &["--no-tui", "providers", "list", "--json"],
    );
    assert_eq!(
        listed["config_version"].as_u64(),
        Some(u64::from(codex_mixin::provider::CONFIG_VERSION)),
        "a version 3 file must be read as the current version"
    );
    assert_eq!(
        provider_ids(&listed),
        vec!["mymodels".to_owned()],
        "the Pi-owned provider must be retired while the user's own provider stays"
    );
    let route_warnings = listed["route_warnings"].as_array().unwrap();
    assert!(
        route_warnings
            .iter()
            .any(|warning| warning["model"] == json!("workbuddy/glm-4.7")
                && warning["enabled"] == json!(false)),
        "the route that referenced the retired provider must be reported disabled: {route_warnings:?}"
    );

    let on_disk: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(on_disk["config_version"].as_u64(), Some(3));
    assert!(
        on_disk.get("pi_npm_registry").is_some(),
        "reading must not rewrite the stored configuration"
    );

    // The first explicit write persists the current version, drops the retired
    // fields for good, and snapshots the file it replaces. Writers always
    // encrypt, so the retired-field check goes through the decrypted `stored`
    // view rather than the raw file.
    run_ok(
        root,
        &config_path,
        &["--no-tui", "provider", "disable", "mymodels"],
    );
    let stored = run_json(
        root,
        &config_path,
        &["--no-tui", "config", "--json", "--scope", "stored"],
    );
    assert_eq!(
        stored["config_version"].as_u64(),
        Some(u64::from(codex_mixin::provider::CONFIG_VERSION))
    );
    assert_eq!(provider_ids(&stored), vec!["mymodels".to_owned()]);
    assert!(
        stored.get("pi_npm_registry").is_none(),
        "the retired registry setting must not survive a write"
    );
    for provider in stored["providers"].as_array().unwrap() {
        assert!(provider.get("pi_provider_id").is_none());
        assert!(provider.get("pi_plugin_package").is_none());
    }

    let snapshot = config_path.with_file_name(format!(
        "{}.v{}-migration.backup",
        config_path.file_name().unwrap().to_str().unwrap(),
        codex_mixin::provider::CONFIG_VERSION
    ));
    assert!(
        snapshot.is_file(),
        "upgrading an older configuration must leave a rollback snapshot at {}",
        snapshot.display()
    );
    // The snapshot keeps the pre-upgrade document, encrypted like the live file
    // so a rollback is a plain restore.
    let snapshot: Value = serde_json::from_slice(&fs::read(&snapshot).unwrap()).unwrap();
    assert_eq!(snapshot["encryption"].as_str(), Some("aes-256-gcm"));
    assert!(snapshot.get("ciphertext").is_some());
    assert!(snapshot.get("config_version").is_none());
}

#[test]
fn migration_errors_do_not_print_values_from_the_old_file_or_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = root.join("config.json");
    let snapshot = root.join("config.json.v1.backup");
    let source = root.join("source.json");
    let backup = root.join("portable.b64");
    let backup = backup.to_str().unwrap();
    fs::write(&source, serde_json::to_vec(&legacy_config(3)).unwrap()).unwrap();
    run_ok(root, &source, &["--no-tui", "config", "export", backup]);

    let marker = "private-migration-field";
    let check = |target: &str| {
        let original = fs::read(&config).unwrap();
        for json_errors in [false, true] {
            let mut cmd = common::cli(root);
            cmd.env("RUST_LOG", "warn");
            if json_errors {
                cmd.arg("--json-errors");
            }
            let output = cmd
                .args(["--no-tui", "config", "import", backup])
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(!stderr.contains(marker));
            let message = if json_errors {
                let error: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
                error["error"]["message"].as_str().unwrap().to_owned()
            } else {
                stderr
            };
            assert!(message.contains(target));
            assert!(message.contains("move it aside"));
            assert!(fs::read(&config).unwrap() == original);
        }
    };
    // Legacy retirement can log both a provider and the route referencing it
    // before the old document fails its final CORS validation.
    let mut retired = legacy_config(3);
    retired["providers"][1]["preset_id"] = json!("agy-business");
    retired["providers"][1]["id"] = json!(marker);
    retired["failover_routes"][0]["source"] = json!(format!("{marker}/model-a"));
    retired["cors_allowed_origins"] = json!(["https://example.invalid/path"]);
    for damaged in [
        retired,
        json!({"provider_preset": marker}),
        json!({"upstream_kind": marker}),
        json!({"encryption": marker, "nonce": "", "ciphertext": ""}),
    ] {
        fs::write(&config, damaged.to_string()).unwrap();
        check("config.json");
    }
    fs::write(&config, r#"{"provider_preset":"custom"}"#).unwrap();
    let invalid = json!({"encryption": marker, "nonce": "", "ciphertext": ""}).to_string();
    fs::write(&snapshot, &invalid).unwrap();
    check("config.json.v1.backup");
    assert!(fs::read_to_string(&snapshot).unwrap() == invalid);
}

#[test]
fn importing_over_a_legacy_file_requires_a_recoverable_original() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let source = root.join("source.json");
    let backup = root.join("portable.b64");
    let backup = backup.to_str().unwrap();
    fs::write(&source, serde_json::to_vec(&legacy_config(3)).unwrap()).unwrap();
    run_ok(root, &source, &["--no-tui", "config", "export", backup]);

    let config = root.join("config.json");
    let snapshot = root.join("config.json.v1.backup");
    let mut original = json!({
        "provider_preset": "custom",
        "upstream_base_url": "https://legacy.invalid",
        "gateway_bind": "127.0.0.1:4567",
        "local_note": "original"
    });
    fs::write(&config, original.to_string()).unwrap();
    let import = ["--no-tui", "config", "import", backup];
    let expect_conflict = |document: &str, previous: &[u8]| {
        let blocked = common::cli(root).args(import).output().unwrap();
        assert!(!blocked.status.success());
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("migration snapshot"));
        assert!(fs::read_to_string(&config).unwrap() == document);
        assert!(fs::read(&snapshot).unwrap() == previous);
    };

    // A failed earlier write left an incomplete file under the final name.
    fs::write(&snapshot, b"partial").unwrap();
    expect_conflict(&original.to_string(), b"partial");
    fs::rename(&snapshot, root.join("previous-partial")).unwrap();
    run_ok(root, &config, &import);
    let saved = fs::read(&snapshot).unwrap();
    let envelope: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(envelope["encryption"], "aes-256-gcm");
    let show = ["--no-tui", "config", "--scope", "stored", "--json"];
    assert_eq!(provider_ids(&run_json(root, &config, &show)), ["mymodels"]);

    // Restoring the private snapshot must recover the old settings. A retry
    // can reuse it, but an unrecognized user edit makes it a different file.
    fs::copy(&snapshot, &config).unwrap();
    let restored = run_json(root, &config, &show);
    assert_eq!(restored["gateway_bind"], "127.0.0.1:4567");
    assert_eq!(
        restored["providers"][0]["base_url"],
        "https://legacy.invalid"
    );
    run_ok(root, &config, &import);
    assert!(fs::read(&snapshot).unwrap() == saved);
    original["local_note"] = json!("edited");
    fs::write(&config, original.to_string()).unwrap();
    expect_conflict(&original.to_string(), &saved);
}

#[test]
fn a_version_two_configuration_still_upgrades() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config_path = root.join("config.json");
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&legacy_config(2)).unwrap(),
    )
    .unwrap();

    let listed = run_json(
        root,
        &config_path,
        &["--no-tui", "providers", "list", "--json"],
    );
    assert_eq!(
        listed["config_version"].as_u64(),
        Some(u64::from(codex_mixin::provider::CONFIG_VERSION))
    );
    assert_eq!(provider_ids(&listed), vec!["mymodels".to_owned()]);
}

#[test]
fn export_keeps_the_last_usable_backup_when_import_limits_would_reject_it() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let source = root.join("source.json");
    let file = root.join("portable.b64");
    let backup = file.to_str().unwrap();
    let export = ["--no-tui", "config", "export", backup];
    fs::write(&source, serde_json::to_vec(&legacy_config(3)).unwrap()).unwrap();
    run_ok(root, &source, &export);
    let previous = fs::read(&file).unwrap();

    let config = root.join("config.json");
    let expect_refusal = |reason: &str| {
        let output = common::cli(root).args(export).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
        assert!(fs::read(&file).unwrap() == previous);
    };
    // Local settings can be saved before the first provider is configured.
    run_ok(
        root,
        &config,
        &["--no-tui", "config", "cors", "set", "--disable"],
    );
    expect_refusal("no providers");

    // The portable limit applies to the Base64 file, not the JSON payload.
    let mut large = legacy_config(3);
    large["plugin_market_url"] = Value::String("x".repeat(12 * 1024 * 1024));
    fs::write(&config, serde_json::to_vec(&large).unwrap()).unwrap();
    drop(large);
    expect_refusal("configuration backup exceeds");

    let restored = root.join("restored.json");
    run_ok(root, &restored, &["--no-tui", "config", "import", backup]);
    let stored = run_json(
        root,
        &restored,
        &["--no-tui", "config", "--scope", "stored", "--json"],
    );
    assert_eq!(provider_ids(&stored), ["mymodels"]);
}

#[test]
fn a_provider_at_the_placeholder_url_without_pi_markers_survives() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config_path = root.join("config.json");
    let mut config = legacy_config(3);
    config["providers"].as_array_mut().unwrap().push(json!({
        "id": "loopback-proxy",
        "display_name": "Local proxy",
        "enabled": true,
        "protocol": "open_ai_chat",
        "base_url": LEGACY_PI_BRIDGE_URL,
        "api_path": "/v1/chat/completions",
        "model_source": {"kind": "static"},
        "auth": {"header": "authorization_bearer", "api_key": "sk-hand-written"},
        "selected_models": ["local/model"]
    }));
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    run_ok(
        root,
        &config_path,
        &["--no-tui", "provider", "disable", "mymodels"],
    );
    let stored = run_json(
        root,
        &config_path,
        &["--no-tui", "config", "--json", "--scope", "stored"],
    );
    assert_eq!(
        provider_ids(&stored),
        vec!["mymodels".to_owned(), "loopback-proxy".to_owned()],
        "only a Pi-marked provider may be retired; a hand-written row pointing \
         at the placeholder URL must survive"
    );
}

/// An earlier release named its rollback snapshot after the version it upgraded
/// to, so a user who already came through version 3 owns a
/// `.v3-migration.backup` beside the configuration. Upgrading again must write its
/// own snapshot and leave that older one untouched, otherwise a rollback restores
/// the wrong document.
#[test]
fn a_previous_migration_snapshot_is_left_alone() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config_path = root.join("config.json");
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&legacy_config(3)).unwrap(),
    )
    .unwrap();
    let stale_path = config_path.with_file_name("config.json.v3-migration.backup");
    let stale_contents = "stale snapshot from the earlier upgrade\n".to_owned();
    fs::write(&stale_path, &stale_contents).unwrap();

    run_ok(
        root,
        &config_path,
        &["--no-tui", "provider", "disable", "mymodels"],
    );

    assert_eq!(
        fs::read_to_string(&stale_path).unwrap(),
        stale_contents,
        "the version 3 snapshot must not be rewritten by a later upgrade"
    );
    let current_snapshot = config_path.with_file_name(format!(
        "config.json.v{}-migration.backup",
        codex_mixin::provider::CONFIG_VERSION
    ));
    assert!(
        current_snapshot.is_file(),
        "the current upgrade must leave its own snapshot at {}",
        current_snapshot.display()
    );
}

#[test]
fn a_newer_configuration_than_this_binary_refuses_to_load() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config_path = root.join("config.json");
    let future = u64::from(codex_mixin::provider::CONFIG_VERSION) + 1;
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&legacy_config(future)).unwrap(),
    )
    .unwrap();

    let output = common::cli(root)
        .env("CODEX_GATEWAY_CONFIG", &config_path)
        .args(["--no-tui", "providers", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "a configuration from a newer Mixin must not be silently downgraded"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unsupported config version"),
        "the failure must name the unsupported version"
    );
}

#[test]
fn export_through_an_alias_cannot_replace_live_state_or_rollback_files() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = root.join("config.json");
    fs::write(&config, serde_json::to_vec(&legacy_config(3)).unwrap()).unwrap();
    run_ok(
        root,
        &config,
        &["--no-tui", "provider", "disable", "mymodels"],
    );
    let snapshot = format!(
        "config.json.v{}-migration.backup",
        codex_mixin::provider::CONFIG_VERSION
    );
    let original = fs::read(root.join(&snapshot)).unwrap();
    let folder = root.join("archives");
    fs::create_dir(&folder).unwrap();
    let reserved = "CONFIG.JSON.V1.BACKUP";
    assert!(!root.join(reserved).exists());
    let aliases = [
        folder.join(".."),
        #[cfg(unix)]
        {
            let link = root.join("state-link");
            std::os::unix::fs::symlink(root, &link).unwrap();
            link
        },
    ];
    for alias in aliases {
        for name in [
            "config.json",
            "config.json.key",
            "config.json.lock",
            reserved,
            &snapshot,
        ] {
            let output = common::cli(root)
                .args(["--no-tui", "--json-errors", "config", "export"])
                .arg(alias.join(name))
                .output()
                .unwrap();
            assert!(!output.status.success(), "export replaced {name}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("configuration backup"));
        }
    }
    assert!(!root.join(reserved).exists());
    assert!(fs::read(root.join(&snapshot)).unwrap() == original);
    let show = ["--no-tui", "config", "--scope", "stored", "--json"];
    let stored = run_json(root, &config, &show);
    assert_eq!(provider_ids(&stored), ["mymodels"]);

    // An explicit export to the same filename in another directory still works.
    let backup = folder.join(reserved);
    let backup = backup.to_str().unwrap();
    run_ok(root, &config, &["--no-tui", "config", "export", backup]);
    let restored = root.join("restored/config.json");
    run_ok(root, &restored, &["--no-tui", "config", "import", backup]);
    assert_eq!(
        provider_ids(&run_json(root, &restored, &show)),
        ["mymodels"]
    );
}
