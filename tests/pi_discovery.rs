//! Pi's installer switches releases without replacing its launcher.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use codex_mixin::application::agent_versions::discover_agent;
use codex_mixin::platform::agent_cli::{find_command, real_executable};

mod common;

fn launcher(directory: &Path) -> PathBuf {
    fs::create_dir_all(directory).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join("pi");
        fs::write(&path, "#!/bin/sh\necho started >\"$PI_LOG\"\necho 9.8.7\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }
    #[cfg(windows)]
    {
        let path = directory.join("pi.cmd");
        fs::write(&path, "@echo started >\"%PI_LOG%\"\r\n@echo 9.8.7\r\n").unwrap();
        path
    }
}

fn activate(install: &Path, version: &str) {
    launcher(
        &install
            .join("releases")
            .join(version)
            .join("node_modules/.bin"),
    );
    fs::write(install.join("current-version"), format!("{version}\r\n")).unwrap();
}

fn check_versions(selected: &Path, install: &Path) {
    assert_eq!(find_command("pi").as_deref(), Some(selected));
    let cli = discover_agent("pi").unwrap();
    assert_eq!(cli.path.as_deref().map(Path::new), Some(selected));
    assert_eq!(cli.version.as_deref(), Some("1.10.0"), "{cli:?}");
    assert_eq!(cli.via.as_deref(), Some("self"));
    let name = selected.file_name().unwrap().to_string_lossy();
    assert_eq!(cli.command, Some(format!("{name} update")));
    assert!(cli.latest.is_none() && !cli.update && cli.error.is_none());

    activate(install, "1.11.0");
    assert_eq!(
        discover_agent("pi").unwrap().version.as_deref(),
        Some("1.11.0")
    );
    for (active, reason) in [("../1.10.0", "current-version"), ("1.12.0", "1.12.0")] {
        fs::write(install.join("current-version"), active).unwrap();
        let broken = discover_agent("pi").unwrap();
        assert_eq!(broken.path.as_deref().map(Path::new), Some(selected));
        assert!(
            broken.version.is_none() && broken.command.is_none(),
            "{broken:?}"
        );
        assert!(
            broken.error.as_deref().unwrap().contains(reason),
            "{broken:?}"
        );
    }

    activate(install, "1.10.0");
    fs::write(
        install.join("managed-install.json"),
        r#"{"kind":"pi-managed-install","schemaVersion":1,"layout":"releases-v1","entrypoint":{"path":"other"}}"#,
    ).unwrap();
    let mismatch = discover_agent("pi").unwrap();
    assert!(mismatch.path.is_none() && mismatch.command.is_none());
    assert!(
        mismatch
            .error
            .as_deref()
            .unwrap()
            .contains("different launcher")
    );
}

fn inspect_install(root: &Path, agent: &Path) {
    // A user's ordinary CLI (even in a system directory) comes first.
    // Check resolution without ever starting one from outside the fixture.
    let prior = find_command("pi");
    let installed = launcher(&agent.join("bin"));
    let install = agent.join("install");
    activate(&install, "1.10.0");
    assert_eq!(find_command("pi"), prior);
    let marker = serde_json::json!({
        "kind":"pi-managed-install", "schemaVersion":1, "layout":"releases-v1",
        "entrypoint":{"type":"script", "path": installed}
    });
    fs::write(
        install.join("managed-install.json"),
        format!("\u{feff}{marker}\r\n"),
    )
    .unwrap();
    if agent.is_relative() {
        assert_eq!(find_command("pi"), prior);
        return;
    }
    assert_eq!(
        find_command("pi").as_ref(),
        Some(prior.as_ref().unwrap_or(&installed))
    );

    #[cfg(unix)]
    {
        // The installer may link the stable script into a PATH directory.
        if prior.is_none() {
            assert_eq!(
                discover_agent("pi").unwrap().path.as_deref(),
                installed.to_str()
            );
        }
        let alias = root.join("path/pi");
        std::os::unix::fs::symlink(&installed, &alias).unwrap();
        check_versions(&alias, &install);
        fs::remove_file(alias).unwrap();
    }
    #[cfg(windows)]
    if prior.is_none() {
        check_versions(&installed, &install);
    }
    assert!(!root.join("started").exists());

    let preferred = launcher(&root.join("path"));
    assert_eq!(find_command("pi").as_ref(), Some(&preferred));
    let cli = discover_agent("pi").unwrap();
    assert_eq!(cli.path.as_deref(), preferred.to_str());
    assert_eq!(cli.version.as_deref(), Some("9.8.7"));
    assert!(cli.via.is_none());
    assert!(root.join("started").is_file());
}

#[test]
fn managed_pi_follows_its_active_release() {
    const CHILD: &str = "CODEX_MIXIN_TEST_PI_INSTALLER";
    if let Some(agent) = std::env::var_os(CHILD) {
        let root = std::env::current_dir().unwrap();
        inspect_install(&root, Path::new(&agent));
        fs::write(root.join("checked"), b"ok").unwrap();
        return;
    }

    // Re-enter only this test with an isolated HOME and PATH. An inventory
    // of every agent could probe unrelated programs in system folders.
    for mode in ["default", "absolute", "tilde", "relative"] {
        let fixture = tempfile::tempdir().unwrap();
        let root = real_executable(fixture.path());
        fs::create_dir(root.join("path")).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        common::isolate(&mut command, &root);
        let agent = match mode {
            "default" => root.join("home/.pi/agent"),
            "relative" => PathBuf::from("project"),
            _ => root.join("home/custom pi"),
        };
        if mode == "tilde" {
            command.env("PI_CODING_AGENT_DIR", "~/custom pi");
        } else if mode != "default" {
            command.env("PI_CODING_AGENT_DIR", &agent);
        }
        let output = command
            .args([
                "--exact",
                "managed_pi_follows_its_active_release",
                "--nocapture",
            ])
            .current_dir(&root)
            .env(CHILD, agent)
            .env("PATH", root.join("path"))
            .env("PI_LOG", root.join("started"))
            .output()
            .unwrap();
        assert!(
            output.status.success() && root.join("checked").is_file(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn explicit_upgrade_uses_the_selected_pi_and_rechecks_the_active_release() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let agent = root.join("home/managed pi");
    let install = agent.join("install");
    let bin = agent.join("bin");
    let script = launcher(&bin);
    activate(&install, "1.11.0");
    activate(&install, "1.10.0");
    fs::write(
        install.join("managed-install.json"),
        r#"{"kind":"pi-managed-install","schemaVersion":1,"layout":"releases-v1"}"#,
    )
    .unwrap();
    fs::write(
        script,
        "#!/bin/sh\n[ \"$*\" = update ] || exit 41\necho 1.11.0 >\"$CURRENT\"\n",
    )
    .unwrap();
    let result = common::cli(root)
        .env("PATH", bin)
        .env("PI_CODING_AGENT_DIR", agent)
        .env("PI_OFFLINE", "1")
        .env("CURRENT", install.join("current-version"))
        .args(["--no-tui", "agent", "upgrade", "pi", "--json"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let response: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(response["cli"]["via"], "self");
    assert_eq!(response["cli"]["version"], "1.11.0");
    assert!(response["cli"]["latest"].is_null());
    assert!(
        response["cli"]["error"]
            .as_str()
            .unwrap()
            .contains("PI_OFFLINE")
    );
}
