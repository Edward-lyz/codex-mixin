//! Local agent versions and upgrade failures through the CLI.

use serde_json::Value;

mod common;

#[test]
fn npm_versions_use_only_the_selected_launcher() {
    use std::path::PathBuf;
    use std::process::Command;

    const CHILD: &str = "CODEX_MIXIN_TEST_NPM_LAUNCHERS";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        inspect_npm_launchers(&root);
        std::fs::write(root.join("checked"), b"ok").unwrap();
        return;
    }

    // A full inventory also looks in system folders outside PATH. Exercise
    // only the fixture agents through the same public discovery entry point,
    // in a child with a private PATH and home.
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let mut command = Command::new(std::env::current_exe().unwrap());
    common::isolate(&mut command, root);
    let output = command
        .args([
            "--exact",
            "npm_versions_use_only_the_selected_launcher",
            "--nocapture",
        ])
        .current_dir(root)
        .env(CHILD, root)
        .env("PATH", root.join("bin with spaces"))
        .env("PROBE_LOG", root.join("probe.log"))
        .env_remove("CLINE_NO_AUTO_UPDATE")
        .output()
        .unwrap();
    assert!(
        output.status.success() && root.join("checked").is_file(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn inspect_npm_launchers(root: &std::path::Path) {
    use codex_mixin::application::agent_versions::discover_agent;
    use serde_json::json;
    use std::fs;

    let bin = root.join("bin with spaces");
    let manifest = |package: &str, name: &str, entry: Value| {
        let directory = bin.join("node_modules").join(package);
        fs::create_dir_all(directory.join("dist")).unwrap();
        fs::write(directory.join("dist/main.js"), "// synthetic entry").unwrap();
        fs::write(
            directory.join("package.json"),
            json!({"name":name,"version":"3.4.5-beta.3","bin":entry}).to_string(),
        )
        .unwrap();
    };
    for (id, package, entry) in [
        ("cline", "cline", json!("./dist/main.js")),
        (
            "gemini",
            "@google/gemini-cli",
            json!({"gemini":"dist/main.js"}),
        ),
    ] {
        manifest(package, package, entry);
        #[cfg(unix)]
        let launcher = {
            let path = bin.join(id);
            write_script(
                &path,
                &format!(
                    "echo started >>\"$PROBE_LOG\"\nexec node \"$basedir/node_modules/{package}/dist/main.js\" \"$@\""
                ),
            );
            path
        };
        #[cfg(windows)]
        let launcher = {
            let path = bin.join(format!("{id}.cmd"));
            fs::write(
                &path,
                format!(
                    "@echo started >>\"%PROBE_LOG%\"\r\nnode \"%~dp0node_modules\\{package}\\dist\\main.js\" %*\r\n"
                ),
            )
            .unwrap();
            path
        };
        assert_eq!(
            codex_mixin::platform::agent_cli::find_command(id).as_ref(),
            Some(&launcher)
        );
        let info = discover_agent(id).unwrap();
        assert_eq!(info.path.as_deref(), launcher.to_str());
        assert_eq!(info.version.as_deref(), Some("3.4.5-beta.3"), "{info:?}");
        assert!(info.latest.is_none());
        assert!(!info.update);
    }
    assert!(!root.join("probe.log").exists());

    #[cfg(unix)]
    {
        // The package's short name is gemini-cli, so its string bin does
        // not declare a command named gemini. A comment cannot launch Cline.
        manifest(
            "@google/gemini-cli",
            "@google/gemini-cli",
            json!("dist/main.js"),
        );
        write_script(
            &bin.join("gemini"),
            r#"[ -z "$CLINE_NO_AUTO_UPDATE" ] || exit 43
if [ "$1" = "--version" ]; then echo 'Gemini 2.3.4'; exit 0; fi
exec node "$basedir/node_modules/@google/gemini-cli/dist/main.js" "$@""#,
        );
        write_script(
            &bin.join("cline"),
            r#"# exec node "$basedir/node_modules/cline/dist/main.js" "$@"
old="$basedir/node_modules/cline/dist/main.js"
echo 'exec node "$basedir/node_modules/cline/dist/main.js" "$@"' >&2
if [ "$1" = "--version" ]; then
    [ "$CLINE_NO_AUTO_UPDATE" = 1 ] || exit 42
    echo 'Cline 1.2.3' >&2
    exit 0
fi
exec node "$basedir/node_modules/cline/dist/replacement.js" "$@""#,
        );
        assert_eq!(
            discover_agent("cline").unwrap().version.as_deref(),
            Some("1.2.3")
        );
        assert_eq!(
            discover_agent("gemini").unwrap().version.as_deref(),
            Some("2.3.4")
        );

        manifest("cline", "unrelated", json!("dist/main.js"));
        write_script(
            &bin.join("cline"),
            r#"if [ "$1" = "--version" ]; then echo 'Cline 4.5.6'; exit 0; fi
exec node "$basedir/node_modules/cline/dist/main.js" "$@""#,
        );
        assert_eq!(
            discover_agent("cline").unwrap().version.as_deref(),
            Some("4.5.6")
        );
    }
}

#[cfg(unix)]
fn write_script(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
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
