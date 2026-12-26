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

#[cfg(unix)]
fn check_release_links(install: &Path) {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let modules = install.join("releases/1.11.0/node_modules");
    let entry = modules.join(".bin/pi");
    let package = modules.join("@earendil-works/pi-coding-agent");
    fs::create_dir_all(&package).unwrap();
    let target = package.join("cli.js");
    fs::rename(&entry, &target).unwrap();
    symlink("../@earendil-works/pi-coding-agent/cli.js", &entry).unwrap();
    let linked = discover_agent("pi").unwrap();
    assert_eq!(linked.version.as_deref(), Some("1.11.0"), "{linked:?}");
    assert_eq!(linked.via.as_deref(), Some("self"));

    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let disabled = discover_agent("pi").unwrap();
    assert!(disabled.version.is_none() && disabled.command.is_none());
    assert!(disabled.error.unwrap().contains("executable"));

    fs::remove_file(&entry).unwrap();
    symlink(install.join("releases/1.10.0/node_modules/.bin/pi"), &entry).unwrap();
    let stale = discover_agent("pi").unwrap();
    assert!(stale.version.is_none() && stale.command.is_none());
    assert!(stale.error.unwrap().contains("outside release 1.11.0"));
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
    #[cfg(unix)]
    check_release_links(install);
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
fn installation(agent: &Path, version: &str) -> PathBuf {
    let install = agent.join("install");
    let script = launcher(&agent.join("bin"));
    activate(&install, version);
    fs::write(
        install.join("managed-install.json"),
        r#"{"kind":"pi-managed-install","schemaVersion":1,"layout":"releases-v1"}"#,
    )
    .unwrap();
    script
}

#[cfg(unix)]
fn upgrade(root: &Path, agent: &Path, path: &std::ffi::OsStr) -> std::process::Output {
    common::cli(root)
        .env("PATH", path)
        .env("PI_CODING_AGENT_DIR", agent)
        .env("PI_OFFLINE", "1")
        .env("PI_LOG", root.join("started"))
        .env("CURRENT", agent.join("install/current-version"))
        .args([
            "--no-tui",
            "--json-errors",
            "agent",
            "upgrade",
            "pi",
            "--json",
        ])
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn explicit_upgrade_rejects_another_installation_taking_over_path() {
    for retarget in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let first = root.join("home/managed pi");
        let second = root.join("another pi");
        let script = installation(&first, "1.10.0");
        installation(&second, "2.0.0");
        let (path, change) = if retarget {
            // Keep the same PATH name but replace the underlying install.
            let alias = root.join("path");
            fs::create_dir(&alias).unwrap();
            std::os::unix::fs::symlink(&script, alias.join("pi")).unwrap();
            (
                alias.into_os_string(),
                "/bin/ln -sf '../another pi/bin/pi' \"$0\"",
            )
        } else {
            // A non-executable first launcher leaves the second on PATH.
            (
                std::env::join_paths([first.join("bin"), second.join("bin")]).unwrap(),
                "/bin/chmod 600 \"$0\"",
            )
        };
        fs::write(
            script,
            format!("#!/bin/sh\n[ \"$*\" = update ] || exit 41\n{change}\n"),
        )
        .unwrap();
        let result = upgrade(root, &first, &path);
        assert!(!result.status.success());
        let error: serde_json::Value = serde_json::from_slice(&result.stderr).unwrap();
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("installation changed"),
            "{error}"
        );
        assert!(!root.join("started").exists());
    }
}

#[cfg(unix)]
#[test]
fn explicit_upgrade_rechecks_the_active_release_by_semver_precedence() {
    for (before, after, advanced) in [
        ("1.10.0", "1.11.0", true),
        ("1.2.3+build", "1.2.2", false),
        ("1.2.3+build", "1.2.3", false),
        ("1.2.3+build", "1.2.4+other", true),
        ("1.2.3-rc.10+build", "1.2.3-rc.2+other", false),
        ("1.2.3-rc.10", "1.2.3+build", true),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let agent = root.join("home/managed pi");
        activate(&agent.join("install"), after);
        let script = installation(&agent, before);
        fs::write(
            script,
            format!("#!/bin/sh\n[ \"$*\" = update ] || exit 41\necho '{after}' >\"$CURRENT\"\n"),
        )
        .unwrap();
        let result = upgrade(root, &agent, agent.join("bin").as_os_str());
        assert_eq!(
            result.status.success(),
            advanced,
            "{before} to {after}: {result:?}"
        );
        if advanced {
            let response: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
            assert_eq!(response["cli"]["via"], "self");
            assert_eq!(response["cli"]["version"], after);
            assert!(response["cli"]["latest"].is_null());
            assert!(
                response["cli"]["error"]
                    .as_str()
                    .unwrap()
                    .contains("PI_OFFLINE")
            );
        } else {
            let error: serde_json::Value = serde_json::from_slice(&result.stderr).unwrap();
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("after upgrade"),
                "{error}"
            );
        }
    }
}
