//! Local agent versions and upgrade failures through the CLI.

use serde_json::Value;

mod common;

fn list_agents(root: &std::path::Path) -> Value {
    let result = common::cli(root)
        .env("PATH", root.join("bin with spaces"))
        .env("PROBE_LOG", root.join("probe.log"))
        .env_remove("CLINE_NO_AUTO_UPDATE")
        .args(["--no-tui", "agent", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

fn agent<'a>(listing: &'a Value, id: &str) -> &'a Value {
    listing["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
}

#[cfg(unix)]
fn write_script(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn npm_launchers_report_their_own_package_versions_without_starting_agents() {
    use std::fs;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let bin = root.join("bin with spaces");
    let agents = [
        ("cline", "cline", "3.4.5"),
        ("gemini", "@google/gemini-cli", "0.2.1-beta.3"),
    ];
    for (id, package, version) in agents {
        let package_dir = bin.join("node_modules").join(package);
        fs::create_dir_all(package_dir.join("dist")).unwrap();
        fs::write(package_dir.join("dist/main.js"), "// synthetic entry").unwrap();
        fs::write(
            package_dir.join("package.json"),
            serde_json::json!({
                "name": package, "version": version, "bin": {(id): "dist/main.js"}
            })
            .to_string(),
        )
        .unwrap();
        #[cfg(unix)]
        write_script(
            &bin.join(id),
            &format!(
                "echo started >>\"$PROBE_LOG\"\nexec node \"$basedir/node_modules/{package}/dist/main.js\" \"$@\""
            ),
        );
        #[cfg(windows)]
        fs::write(
            bin.join(format!("{id}.cmd")),
            format!(
                "@echo started >>\"%PROBE_LOG%\"\r\nnode \"%~dp0node_modules\\{package}\\dist\\main.js\" %*\r\n"
            ),
        )
        .unwrap();
    }
    let listing = list_agents(root);
    assert!(!root.join("probe.log").exists());
    for (id, _, version) in agents {
        let row = agent(&listing, id);
        assert_eq!(row["detected"], true, "{row}");
        #[cfg(unix)]
        let launcher = bin.join(id);
        #[cfg(windows)]
        let launcher = bin.join(format!("{id}.cmd"));
        assert_eq!(row["cli"]["path"], launcher.to_str().unwrap());
        assert_eq!(row["cli"]["version"], version, "{row}");
        assert!(row["cli"]["latest"].is_null());
        assert_eq!(row["cli"]["update"], false);
    }
}

#[cfg(unix)]
#[test]
fn a_cline_probe_disables_auto_update_and_ignores_unrelated_metadata() {
    use std::fs;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let bin = root.join("bin with spaces");
    let package = bin.join("node_modules/cline");
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("index.js"), "// unrelated entry").unwrap();
    fs::write(
        package.join("package.json"),
        r#"{"name":"unrelated","bin":"index.js","version":"9.9.9"}"#,
    )
    .unwrap();
    let launcher = bin.join("cline");
    write_script(
        &launcher,
        r#"target="$basedir/node_modules/cline/index.js"
[ "$1" = "--version" ] && [ "$CLINE_NO_AUTO_UPDATE" = 1 ] || exit 42
echo 'Cline 1.2.3' >&2"#,
    );
    write_script(
        &bin.join("kimi"),
        r#"[ -z "$CLINE_NO_AUTO_UPDATE" ] || exit 43
echo 'Kimi 2.3.4'"#,
    );
    let listing = list_agents(root);
    let row = agent(&listing, "cline");
    assert_eq!(row["cli"]["path"], launcher.to_str().unwrap());
    assert_eq!(row["cli"]["version"], "1.2.3", "{row}");
    assert_eq!(agent(&listing, "kimi")["cli"]["version"], "2.3.4");
}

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
