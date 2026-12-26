//! Agent upgrade failures must reach callers through the CLI error envelope.

use serde_json::Value;

mod common;

#[test]
fn a_desktop_only_agent_cannot_report_a_successful_cli_upgrade() {
    let directory = tempfile::tempdir().unwrap();
    let result = common::cli(directory.path())
        .args([
            "--no-tui",
            "--json-errors",
            "agent",
            "upgrade",
            "cursor-local",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    let error: Value = serde_json::from_slice(&result.stderr).unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cursor-local")
    );
}

#[cfg(unix)]
#[test]
fn a_successful_updater_exit_without_a_version_change_is_unverified() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let prefix = directory.path().join("npm");
    let bin = prefix.join("bin");
    let package = prefix.join("lib/node_modules/@openai/codex");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&package).unwrap();
    fs::copy("/usr/bin/true", package.join("codex")).unwrap();
    fs::write(package.join("package.json"), r#"{"version":"0.1.0"}"#).unwrap();
    symlink(package.join("codex"), bin.join("codex")).unwrap();
    symlink("/usr/bin/true", bin.join("npm")).unwrap();

    // The isolated CLI has no registry access. A zero exit plus the old
    // version cannot confirm that the package was upgraded or up to date.
    let result = common::cli(directory.path())
        .env("PATH", bin)
        .args([
            "--no-tui",
            "--json-errors",
            "agent",
            "upgrade",
            "codex",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    let error: Value = serde_json::from_slice(&result.stderr).unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("codex reports 0.1.0 after upgrade"));
}

#[test]
fn editor_launchers_cannot_shadow_a_separate_cli_or_supply_its_version() {
    use std::fs;
    use std::path::{Path, PathBuf};

    fn launcher(dir: &Path, name: &str, version: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let script = dir.join(name);
            fs::write(
                &script,
                format!("#!/bin/sh\necho probe >\"$EDITOR_LOG/{version}\"\necho {version}\n"),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
            script
        }
        #[cfg(windows)]
        {
            let script = dir.join(format!("{name}.cmd"));
            fs::write(
                &script,
                format!("@echo probe >\"%EDITOR_LOG%\\{version}\"\r\n@echo {version}\r\n"),
            )
            .unwrap();
            script
        }
    }

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let fork = root.join("Qoder IDE.app/Contents/Resources/app");
    let fork_bin = fork.join("bin");
    launcher(&fork_bin, "code", "9.9.1");
    fs::write(
        fork.join("product.json"),
        r#"{"applicationName":"qoder","nameShort":"Code"}"#,
    )
    .unwrap();
    let stable = root.join("Visual Studio Code");
    let stable_bin = stable.join("bin");
    let shim = stable_bin.join("copilot-shim");
    fs::create_dir_all(stable.join("resources/app")).unwrap();
    fs::write(
        stable.join("resources/app/product.json"),
        r#"{"nameShort":"Visual Studio Code"}"#,
    )
    .unwrap();
    launcher(&shim, "copilot", "9.9.2");
    launcher(&stable_bin, "code-insiders", "9.9.3");
    launcher(&stable_bin, "codium", "9.9.4");
    let code = launcher(&stable_bin, "code", "1.2.3");

    // An unrelated workspace manifest must not disqualify user wrappers.
    let user_bin = root.join("projects/my-editor/tools/bin");
    fs::write(root.join("product.json"), r#"{"applicationName":"cursor"}"#).unwrap();
    let copilot = launcher(&user_bin, "copilot", "2.3.4");
    let insiders = launcher(&user_bin, "code-insiders", "3.4.5");
    let codium = launcher(&user_bin, "codium", "4.5.6");
    launcher(&user_bin, "code", "9.9.5");
    let aliases = root.join("aliases");
    fs::create_dir_all(&aliases).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(shim.join("copilot"), aliases.join("copilot")).unwrap();

    let log = root.join("probes");
    fs::create_dir_all(&log).unwrap();
    let path = std::env::join_paths([aliases, fork_bin, shim, stable_bin, user_bin]).unwrap();
    let result = common::cli(root)
        .env("PATH", path)
        .env("EDITOR_LOG", &log)
        .args(["--no-tui", "agent", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let listing: Value = serde_json::from_slice(&result.stdout).unwrap();
    let rows = listing["agents"].as_array().unwrap();
    for (id, path, version) in [
        ("vscode", code, "1.2.3"),
        ("copilot", copilot, "2.3.4"),
        ("vscode-insiders", insiders, "3.4.5"),
        ("vscodium", codium, "4.5.6"),
    ] {
        let row = rows.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(row["detected"], true, "{row}");
        assert_eq!(row["cli"]["path"], path.to_str().unwrap(), "{row}");
        assert_eq!(row["cli"]["version"], version, "{row}");
        assert!(log.join(version).is_file());
    }
    assert_eq!(fs::read_dir(log).unwrap().count(), 4);
}
