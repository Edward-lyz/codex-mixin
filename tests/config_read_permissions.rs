//! Reading the provider configuration must not rewrite the state directory
//! permissions. Windows expands an inheritable private DACL to every existing
//! descendant, so doing that on every `provider list` walks agent session trees
//! with hundreds of thousands of entries and blocks GUI queries for minutes.

use std::fs;
use std::path::Path;

use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::CONFIG_VERSION;

mod common;

#[test]
fn relocate_keeps_encrypted_state_and_client_home_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let old = root.join("home/.codex-mixin");
    let new = root.join("new state");
    save_stored_config_to_path(&old.join("config.json"), &StoredGatewayConfig::default()).unwrap();
    fs::create_dir_all(old.join("codex-restore")).unwrap();
    fs::write(old.join("codex-restore/original"), b"restore").unwrap();
    // Keep the last commit in a live WAL while another process relocates.
    let db = rusqlite::Connection::open(old.join("context.db")).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE saved (v TEXT); INSERT INTO saved VALUES ('latest');").unwrap();
    assert!(old.join("context.db-wal").is_file());
    let cli = || {
        let mut cmd = common::cli(root);
        cmd.env_remove("CODEX_GATEWAY_CONFIG")
            .env_remove("CODEX_MIXIN_HOME")
            .env_remove("CODEX_MIXIN_SERVICE_LOCATION")
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("OPENCODE_CONFIG");
        cmd
    };
    for dry in [true, false] {
        let mut cmd = cli();
        cmd.args(["--no-tui", "config", "relocate"])
            .arg(&new)
            .arg("--json");
        if dry {
            cmd.arg("--dry-run");
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(new.exists(), !dry);
    }
    let output = cli().args(["interface", "--json"]).output().unwrap();
    let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(info["paths"]["state"], serde_json::json!(new));
    assert_eq!(
        info["paths"]["context_db"],
        serde_json::json!(new.join("context.db"))
    );
    assert_eq!(
        info["paths"]["codex_models_cache"],
        serde_json::json!(root.join("codex/models_cache.json"))
    );
    assert_eq!(
        fs::read(new.join("codex-restore/original")).unwrap(),
        b"restore"
    );
    assert!(new.join("config.json.key").is_file());
    let copied = rusqlite::Connection::open(new.join("context.db")).unwrap();
    let value: String = copied
        .query_row("SELECT v FROM saved", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "latest");
    drop(copied);
    drop(db);
    assert!(
        cli()
            .args(["provider", "list", "--json"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let output = cli()
        .env("CODEX_MIXIN_HOME", root.join("override"))
        .args(["interface", "--json"])
        .output()
        .unwrap();
    let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        info["paths"]["state"],
        serde_json::json!(root.join("override"))
    );
    fs::rename(&new, root.join("offline")).unwrap();
    // The OS login task pins both the config and the location, unlike an
    // explicit user override that is independent of the persisted choice.
    let location = walkdir::WalkDir::new(root)
        .into_iter()
        .flatten()
        .find(|entry| entry.file_name() == "state-home.json")
        .unwrap()
        .into_path();
    let service = cli()
        .env("CODEX_GATEWAY_CONFIG", new.join("config.json"))
        .env("CODEX_MIXIN_SERVICE_LOCATION", &location)
        .args(["start", "--log-file"])
        .arg(new.join("gateway.log"))
        .output()
        .unwrap();
    assert!(!service.status.success());
    assert!(String::from_utf8_lossy(&service.stderr).contains("offline"));
    assert!(!new.exists());
    assert!(
        !cli()
            .args(["provider", "list", "--json"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let output = cli()
        .args(["config", "location", "--json"])
        .output()
        .unwrap();
    let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(info["offline"], true);
    let output = cli()
        .args(["config", "relocate", "--reset", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(info["recover_default"], true);
    assert!(root.join("offline/config.json").is_file());
    let output = cli()
        .args(["config", "location", "--json"])
        .output()
        .unwrap();
    let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(info["state"], serde_json::json!(old));
}

#[test]
fn relocation_checks_custom_client_and_recovers_interrupted_references() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let old = root.join("home/.codex-mixin");
    let new = root.join("new state");
    let pi = root.join("custom pi");
    let file = pi.join("models.json");
    let cli = || {
        let mut cmd = common::cli(root);
        cmd.env_remove("CODEX_GATEWAY_CONFIG")
            .env_remove("CODEX_MIXIN_HOME")
            .env_remove("CODEX_MIXIN_SERVICE_LOCATION")
            .env_remove("PI_CODING_AGENT_DIR");
        cmd
    };
    let key = old.join("pi-api-key");
    codex_mixin::clients::pi::install(
        &file,
        &key,
        "127.0.0.1:8787".parse().unwrap(),
        vec![],
        "fixture",
    )
    .unwrap();
    let before = fs::read(&file).unwrap();
    let rejected = cli()
        .args(["config", "relocate"])
        .arg(&new)
        .arg("--dry-run")
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("PI_CODING_AGENT_DIR"));
    assert!(!new.exists());
    let switched = cli()
        .env("PI_CODING_AGENT_DIR", &pi)
        .args(["config", "relocate"])
        .arg(&new)
        .output()
        .unwrap();
    assert!(
        switched.status.success(),
        "{}",
        String::from_utf8_lossy(&switched.stderr)
    );
    let after = fs::read(&file).unwrap();
    assert!(codex_mixin::clients::pi::is_managed(&file, &new.join("pi-api-key")).unwrap());
    let location = walkdir::WalkDir::new(root)
        .into_iter()
        .flatten()
        .find(|entry| entry.file_name() == "state-home.json")
        .unwrap()
        .into_path();
    let journal = location.with_extension("pending");
    // The CLI writer runs in a separate process while publication owns the lock.
    let publication = fs::File::options()
        .read(true)
        .write(true)
        .open(location.with_extension("publish-lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&publication).unwrap();
    let save = [
        "config",
        "cors",
        "set",
        "--origin",
        "https://example.test",
        "--json",
    ];
    let blocked = cli().args(save).output().unwrap();
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("retry"));
    let blocked = cli()
        .args(["connect", "pi", "--agent-dir"])
        .arg(&pi)
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("retry"));
    assert_eq!(fs::read(&file).unwrap(), after);
    drop(publication);
    assert!(cli().args(save).output().unwrap().status.success());
    let saved = cli()
        .args(["config", "cors", "get", "--json"])
        .output()
        .unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&saved.stdout).unwrap();
    assert_eq!(saved["cors_allowed_origins"][0], "https://example.test");
    // Reopen snapshots on either side of the location-file commit point.
    let pending = serde_json::to_vec(&serde_json::json!({
        "source":old, "destination":new,
        "changes":[{"path":file,"before":before,"after":after}]
    }))
    .unwrap();
    fs::write(&journal, &pending).unwrap();
    fs::write(&file, &before).unwrap();
    assert!(
        cli()
            .args(["config", "location"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(&file).unwrap(), after);
    assert!(!journal.exists());
    // Manual changes win; location inspection still works and future CLI
    // invocations do not keep replaying the same conflicting snapshot.
    fs::write(&journal, &pending).unwrap();
    fs::write(&file, b"{}").unwrap();
    let inspected = cli()
        .args(["config", "location", "--json"])
        .output()
        .unwrap();
    assert!(inspected.status.success());
    assert!(String::from_utf8_lossy(&inspected.stderr).contains("conflict-"));
    assert_eq!(fs::read(&file).unwrap(), b"{}");
    assert!(!journal.exists());
    fs::write(&file, &after).unwrap();
    fs::remove_file(&location).unwrap();
    let mut unpublished: serde_json::Value = serde_json::from_slice(&pending).unwrap();
    unpublished["transfer"] = serde_json::json!(fs::read(new.join(".mixin-state")).unwrap());
    fs::write(&journal, serde_json::to_vec(&unpublished).unwrap()).unwrap();
    assert!(
        cli()
            .args(["config", "location"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(&file).unwrap(), before);
    assert!(!new.exists(), "the interrupted target must be reusable");
    assert!(!journal.exists());
}

#[cfg(unix)]
#[test]
fn doctor_fix_reports_permission_repair_as_one_json_document() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = root.join("config.json");
    save_stored_config_to_path(&config, &StoredGatewayConfig::default()).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
    // An unreadable runtime record leaves a separate issue for the final
    // report and prevents doctor from trying to start a background process.
    fs::write(root.join("runtime.json"), b"{").unwrap();

    let repair = || {
        let output = common::cli(root)
            .args([
                "--no-tui",
                "--json-errors",
                "doctor",
                "--quick",
                "--fix",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let report = repair();
    assert_eq!(report["ok"], false);
    assert_eq!(report["repairs"][0]["fix"], "fix_config_permissions");
    assert_eq!(report["repairs"][0]["ok"], true);
    assert_eq!(
        fs::metadata(&config).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(repair().get("repairs").is_none());
}

#[test]
fn provider_list_keeps_state_directory_permissions() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.json");
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            config_version: CONFIG_VERSION,
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();

    grant_other_users_read(directory.path());
    let before = acl_snapshot(directory.path());

    let output = common::cli(directory.path())
        .args(["providers", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "provider list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        acl_snapshot(directory.path()),
        before,
        "reading the configuration must not rewrite state directory permissions"
    );
}

#[cfg(unix)]
fn grant_other_users_read(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn acl_snapshot(path: &Path) -> Vec<u8> {
    use std::os::unix::fs::PermissionsExt;

    format!("{:o}", fs::metadata(path).unwrap().permissions().mode()).into_bytes()
}

#[cfg(windows)]
fn grant_other_users_read(path: &Path) {
    let status = std::process::Command::new("icacls")
        .arg(path)
        .args(["/grant", "*S-1-5-32-545:R"])
        .status()
        .expect("run icacls");
    assert!(status.success(), "icacls could not grant Users read access");
}

#[cfg(windows)]
fn acl_snapshot(path: &Path) -> Vec<u8> {
    let snapshot = path.join("acl-snapshot.txt");
    let _ = fs::remove_file(&snapshot);
    let status = std::process::Command::new("icacls")
        .arg(path)
        .arg("/save")
        .arg(&snapshot)
        .status()
        .expect("run icacls");
    assert!(status.success(), "icacls could not snapshot the DACL");
    let acl = fs::read(&snapshot).unwrap();
    let _ = fs::remove_file(&snapshot);
    acl
}
