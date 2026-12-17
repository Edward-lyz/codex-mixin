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
