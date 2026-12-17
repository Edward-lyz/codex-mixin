use codex_mixin::platform::agent_cli::cursor_runs_grok;

#[test]
fn classifies_cursor_windows_channel_shim_but_not_legacy_cursor() {
    let fixture = tempfile::tempdir().unwrap();
    let shim = fixture.path().join("cursor-agent.cmd");
    std::fs::write(
        &shim,
        "@echo off\r\n\"%LOCALAPPDATA%\\grok\\bin\\AGENT-HOST.EXE\" %*\r\n",
    )
    .unwrap();
    assert!(cursor_runs_grok(&shim));
    std::fs::write(
        &shim,
        "@echo off\r\n\"%LOCALAPPDATA%\\cursor-agent\\cursor.exe\" %*\r\n",
    )
    .unwrap();
    assert!(!cursor_runs_grok(&shim));
}

#[cfg(unix)]
#[test]
fn classifies_switched_cursor_symlink_but_not_legacy_binary() {
    let fixture = tempfile::tempdir().unwrap();
    let launcher = fixture.path().join("cursor-agent");
    let host = fixture.path().join("agent-host-2.0.21-linux-x64");
    std::fs::write(&host, b"fixture, never executed").unwrap();
    std::os::unix::fs::symlink(&host, &launcher).unwrap();
    assert!(cursor_runs_grok(&launcher));
    std::fs::remove_file(&launcher).unwrap();
    std::fs::write(&launcher, b"legacy fixture").unwrap();
    assert!(!cursor_runs_grok(&launcher));
}

mod common;

#[cfg(unix)]
#[test]
fn ordinary_desktop_cannot_connect_or_shadow_cursor() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let root = root.as_path();
    let bin = root.join("bin");
    std::fs::create_dir_all(bin.join("resources/app")).unwrap();
    let executable = bin.join("cursor");
    std::fs::write(&executable, "#!/bin/sh\nexit 99\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        bin.join("resources/app/product.json"),
        r#"{"nameShort":"Grok Build"}"#,
    )
    .unwrap();
    // A download with a branded filename is not an installed desktop client.
    let downloads = root.join("home/Downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let download = downloads.join("Grok_Build_Private_Inference-3.33.38.AppImage");
    std::fs::write(&download, "#!/bin/sh\nexit 98\n").unwrap();
    std::fs::set_permissions(&download, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&download, bin.join("grok-build-private-inference")).unwrap();
    let legacy = root.join("home/.cursor/cli-config.json");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    let original = r#"{"model":{"modelId":"existing"},"other":"untouched"}"#;
    std::fs::write(&legacy, original).unwrap();
    let command = || {
        let mut cli = common::cli(root);
        cli.env("PATH", &bin);
        cli
    };

    let list = command()
        .args(["--no-tui", "agent", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    let agents = payload["agents"].as_array().unwrap();
    assert!(!agents.iter().any(|agent| agent["id"] == "cursor"));
    let desktop = agents
        .iter()
        .find(|agent| agent["id"] == "cursor-local")
        .unwrap();
    assert_eq!(desktop["detected"], false);
    assert_eq!(desktop["integration"]["state"], "unsupported");

    for action in ["connect", "launch", "run"] {
        let output = command()
            .args(["--no-tui", "agent", action, "cursor-local"])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "{action} must refuse standard desktop"
        );
    }
    assert!(!root.join("config.json").exists());
    assert!(!root.join("framework-integrations").exists());
    assert!(!root.join("agent-launchers").exists());
    assert!(!root.join("home/.bashrc").exists());
    assert!(!root.join("home/.zshrc").exists());
    assert_eq!(std::fs::read_to_string(legacy).unwrap(), original);

    // The same executable becomes detectable only with the supported product identity.
    std::fs::write(
        bin.join("resources/app/product.json"),
        r#"{"nameShort":"Grok Build Private Inference"}"#,
    )
    .unwrap();
    let list = command()
        .args(["--no-tui", "agent", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    let desktop = payload["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["id"] == "cursor-local")
        .unwrap();
    assert_eq!(desktop["detected"], true);
    assert_eq!(desktop["integration"]["state"], "unmanaged", "{desktop}");
}

#[test]
fn retired_cursor_disconnect_only_restores_owned_native_fields() {
    use serde_json::json;
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let config = root.join("home/.cursor/cli-config.json");
    let journal = root.join("framework-integrations/cursor.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let before = json!({"model":{"modelId":"before"},"unrelated":"before"});
    let managed = json!({"modelId":"managed","displayModelId":"managed","displayName":"managed"});
    let applied = json!({"model":managed,"hasChangedDefaultModel":true,"unrelated":"before"});
    std::fs::write(
        &config,
        json!({
            "model":managed,"hasChangedDefaultModel":true,"unrelated":"user edit"
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(&journal, json!({"entries":[{
        "path":config,"format":"Json","original":before.to_string(),"applied":applied.to_string(),
        "fields":[
            {"path":["model"],"before":before["model"],"after":managed,"removed":false},
            {"path":["hasChangedDefaultModel"],"before":null,"after":true,"removed":false}
        ]
    }]}).to_string()).unwrap();
    let result = common::cli(&root)
        .args(["--no-tui", "agent", "disconnect", "cursor"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(config).unwrap()).unwrap();
    assert_eq!(
        restored,
        json!({"model":{"modelId":"before"},"unrelated":"user edit"})
    );
    assert!(!journal.exists());
}
