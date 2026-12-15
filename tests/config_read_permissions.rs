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
            .env_remove("CODEX_MIXIN_HOME");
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
