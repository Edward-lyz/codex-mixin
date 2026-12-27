use super::*;
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn stop_requires_managed_locks_to_be_released_without_a_successor() {
    // The signal adapter keeps the synthetic PID live after TERM. Switch the
    // locks/metadata while it is paused; no real process receives any signal.
    const PID: u32 = 999_999_937;
    for (initial_locks, keep_one, successor, succeeds) in [
        ([true, true], false, false, true),
        ([true, false], false, false, false),
        ([false, true], false, false, false),
        ([true, true], true, false, false),
        ([true, true], false, true, false),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write_local_gateway_config(root);
        let mut records = json!({
            "pid":PID, "bind":"127.0.0.1:0", "started_at":1,
            "version":"1.0.0", "log_file":root.join("gateway.log")
        });
        let mut locks = Vec::new();
        for (name, locked) in ["runtime.json", "daemon.json"]
            .into_iter()
            .zip(initial_locks)
        {
            fs::write(root.join(name), records.to_string()).unwrap();
            let file = fs::File::create(root.join(format!("{name}.lock"))).unwrap();
            if locked {
                fs2::FileExt::try_lock_exclusive(&file).unwrap();
            }
            locks.push(file);
        }
        let pointer = root.join("gateway-log.json");
        fs::write(&pointer, b"unchanged diagnostic pointer").unwrap();
        let adapter = root.join("kill");
        fs::write(
            &adapter,
            r#"#!/bin/sh
set -eu
[ "$2" = "$FIXTURE_PID" ] || exit 2
case "$1" in
    -0) exit 0 ;;
    -TERM)
        echo TERM >> "$SYNC/signals"
        rm -f "$SYNC/runtime.json" "$SYNC/daemon.json"
        : > "$SYNC/paused"
        n=0
        while [ ! -f "$SYNC/resume" ]; do
            [ "$n" -lt 1000 ] || exit 1
            sleep .01; n=$((n+1))
        done ;;
    -KILL) echo KILL >> "$SYNC/signals"; exit 1 ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let mut child = common::tokio_cli(root)
            .args([
                "--no-tui",
                "service",
                "stop",
                "--force",
                "--allow-codex-disconnect",
            ])
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .env("FIXTURE_PID", PID.to_string())
            .env("SYNC", root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(STARTUP_TIMEOUT, async {
            while !root.join("paused").exists() {
                assert!(child.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        locks.pop();
        if !keep_one {
            locks.clear();
        }
        if successor {
            records["started_at"] = json!(2);
            fs::write(root.join("runtime.json"), records.to_string()).unwrap();
        }
        fs::write(root.join("resume"), []).unwrap();
        let output = tokio::time::timeout(DAEMON_COMMAND_TIMEOUT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.success(), succeeds, "{stderr}");
        if !succeeds {
            assert!(stderr.contains("gateway owner changed"), "{stderr}");
        }
        assert_eq!(fs::read_to_string(root.join("signals")).unwrap(), "TERM\n");
        assert_eq!(fs::read(pointer).unwrap(), b"unchanged diagnostic pointer");
        if successor {
            assert_eq!(
                fs::read_to_string(root.join("runtime.json")).unwrap(),
                records.to_string()
            );
        }
    }
}
