//! Unreachable native applications must report an actionable integration
//! error instead of exposing raw HTTP transport details.

use std::fs;

use codex_mixin::clients::frameworks;
use serde_json::{Value, json};

mod common;

#[test]
fn unreachable_alma_reports_an_actionable_error_without_transport_details() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let manifest = frameworks::manifest_path("alma", &root).unwrap();
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::write(
        &manifest,
        json!({
            "kind": "alma",
            "phase": "managed",
            "endpoint": format!("http://127.0.0.1:{port}"),
            "name": "codex-mixin-fixture",
            "provider_id": "provider",
            "base": "http://127.0.0.1:8787/v1",
            "models": ["model"],
            "after_default": "provider:model"
        })
        .to_string(),
    )
    .unwrap();

    let output = common::cli(&root)
        .args(["--no-tui", "--json-errors", "agent", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "agent list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listing: Value = serde_json::from_slice(&output.stdout).unwrap();
    let alma = listing["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["id"] == "alma")
        .expect("Alma must be listed");
    assert_eq!(alma["integration"]["state"], "error");
    let error = alma["integration"]["error"].as_str().unwrap();
    assert!(
        error.contains("Alma is not running"),
        "expected an actionable message, got: {error}"
    );
    for detail in [
        "error sending request",
        "client error",
        "tcp connect",
        "Connection refused",
        "os error",
    ] {
        assert!(
            !error.contains(detail),
            "transport detail leaked into the integration error: {error}"
        );
    }
}
