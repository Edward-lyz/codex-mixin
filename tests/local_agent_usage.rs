mod common;

use std::path::Path;

use chrono::{TimeDelta, Utc};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[test]
fn lists_native_calls_offline_and_pairs_gateway_copies_before_limiting() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let now = Utc::now();
    let at = |seconds| (now - TimeDelta::seconds(seconds)).to_rfc3339();
    // Minimal metering projections of real JSONL layouts. The CLI reads
    // these without a linked Agent, running gateway, or installed Magpie.
    write_log(
        root,
        "codex/sessions/2026/01/01/rollout-fixture.jsonl",
        [
            json!({"type":"session_meta","timestamp":at(300),"payload":{"id":"test-codex-session"}}),
            json!({"type":"turn_context","timestamp":at(299),"payload":{"model":"sample-codex"}}),
            json!({"type":"token_usage_record","timestamp":at(180),"payload":{
                "session_id":"test-codex-session","response_id":"test-codex-response","model":"sample-codex",
                "thread_token_usage":{"total_tokens":120},
                "usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":20}
            }}),
            json!({"type":"event_msg","timestamp":at(179),"payload":{"type":"token_count","info":{
                "total_token_usage":{"total_tokens":120},
                "last_token_usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":20}
            }}}),
            json!({"type":"event_msg","timestamp":at(178),"payload":{"type":"token_count","info":{
                "total_token_usage":{"total_tokens":240},
                "last_token_usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":20}
            }}}),
        ],
    );
    write_log(
        root,
        "home/.claude/projects/fixture/test-claude-session.jsonl",
        [1, 12].into_iter().map(|output| {
            json!({"type":"assistant","timestamp":at(210),"sessionId":"test-claude-session",
                "message":{"id":"test-claude-message","model":"sample-claude","content":"private fixture text",
                    "usage":{"input_tokens":7,"cache_read_input_tokens":10,"cache_creation_input_tokens":3,
                             "output_tokens":output}}
            })
        }),
    );
    write_log(
        root,
        "home/.gemini/antigravity-cli/brain/test-agy-session/.system_generated/logs/transcript_full.jsonl",
        [
            json!({"source":"MODEL","status":"DONE","step_index":1,"created_at":at(240),
                "model":"sample-agy","input_tokens":42,"cache_read_tokens":8,"output_tokens":6}),
            json!({"source":"MODEL","status":"DONE","step_index":2,"created_at":at(239),
                "model":"sample-agy"}),
        ],
    );

    assert!(usage(root, &["--agent", "codex"]).is_empty());
    let native = usage(root, &["--include-local"]);
    assert_eq!(native.len(), 4, "{native:?}");
    assert!(native.iter().all(|row| {
        row["source"] == "local_session"
            && row["provider_id"] == ""
            && row["estimated_cost_usd"].is_null()
    }));
    assert_eq!(native[0]["input_tokens"], 70);
    assert_eq!(native[1]["cache_hit_percent"], 30.0);
    let claude = usage(root, &["--include-local", "--agent", "Claude Code"]);
    assert_eq!(claude.len(), 1);
    assert_eq!(claude[0]["output_tokens"], 12);
    let agy = usage(
        root,
        &[
            "--include-local",
            "--agent",
            "Antigravity CLI",
            "--limit",
            "1",
        ],
    );
    assert_eq!(agy.len(), 1);
    assert_eq!(agy[0]["upstream_model_id"], "sample-agy");

    // A stopped gateway's SQLite ledger can still replace exactly one
    // overlapping native reply, even when both native replies used the
    // same model and returned the same counts within the matching window.
    let ledger = Connection::open(root.join("usage.sqlite3")).unwrap();
    ledger
        .execute_batch(
            "CREATE TABLE token_usage_turns (
                id INTEGER PRIMARY KEY, at_ms INTEGER, session TEXT, provider_id TEXT,
                catalog_slug TEXT, upstream_model_id TEXT, returned_model TEXT,
                protocol TEXT, prefix_state TEXT, input_tokens INTEGER,
                cache_read_tokens INTEGER, cache_creation_tokens INTEGER,
                output_tokens INTEGER, reasoning_tokens INTEGER, reasoning_chars INTEGER,
                ttft_ms REAL, output_tps REAL, client TEXT
            );",
        )
        .unwrap();
    ledger
        .execute(
            "INSERT INTO token_usage_turns VALUES
             (1, ?1, 'other-tag', 'relay', 'sample-codex', 'sample-codex', NULL,
              'responses', 'cold', 70, 30, NULL, 20, NULL, 0, NULL, NULL, 'Codex')",
            params![(now - TimeDelta::seconds(180)).timestamp_millis()],
        )
        .unwrap();
    drop(ledger);
    let combined = usage(root, &["--include-local", "--agent", "codex"]);
    assert_eq!(combined.len(), 2, "{combined:?}");
    assert_eq!(combined[0]["source"], "local_session");
    assert_eq!(combined[1]["source"], "gateway");
    assert_eq!(combined[1]["provider_id"], "relay");
    assert_eq!(usage(root, &["--agent", "codex"]).len(), 1);

    // Do not remove a local call when its gateway copy is outside the
    // explicitly selected time window.
    let since = (now - TimeDelta::milliseconds(179_500))
        .timestamp_millis()
        .to_string();
    let recent = usage(
        root,
        &["--include-local", "--agent", "codex", "--since-ms", &since],
    );
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0]["source"], "local_session");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let locked = root.join("home/.claude/projects/locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Administrator test runs can still read a mode-000 directory.
        let restricted = std::fs::read_dir(&locked).is_err();
        let output = usage_command(root, &["--include-local"]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let report = usage_report(output);
        assert_eq!(report["turns"].as_array().unwrap().len(), 4);
        if restricted {
            assert_eq!(report["unreadable_agents"], json!(["Claude"]));
        }
    }

    let conflicting = usage_command(root, &["--include-local", "--provider", "relay"]);
    assert!(!conflicting.status.success());
}

fn write_log(root: &Path, path: &str, rows: impl IntoIterator<Item = Value>) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines = rows
        .into_iter()
        .map(|row| row.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(path, format!("{lines}\n")).unwrap();
}

fn usage(root: &Path, args: &[&str]) -> Vec<Value> {
    let report = usage_report(usage_command(root, args));
    assert_eq!(report["unreadable_agents"], json!([]));
    report["turns"].as_array().unwrap().clone()
}

fn usage_command(root: &Path, args: &[&str]) -> std::process::Output {
    common::cli(root)
        .args(["--no-tui", "usage", "--turns", "--json"])
        .args(args)
        .output()
        .unwrap()
}

fn usage_report(output: std::process::Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("private fixture text"));
    assert!(!text.contains("test-codex-session"));
    assert!(!text.contains("test-codex-response"));
    serde_json::from_str(&text).unwrap()
}

#[test]
fn gateway_turns_keep_namespaced_model_ids_and_distinguish_zero_from_missing_cost() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    // A relay can serve two upstream models with the same short name, and
    // an estimate can be missing for just one reply from the same model.
    let ledger = Connection::open(root.join("usage.sqlite3")).unwrap();
    ledger
        .execute_batch(
            "CREATE TABLE token_usage_turns (
                id INTEGER PRIMARY KEY, at_ms INTEGER, session TEXT, provider_id TEXT,
                catalog_slug TEXT, upstream_model_id TEXT, returned_model TEXT,
                protocol TEXT, prefix_state TEXT, input_tokens INTEGER,
                cache_read_tokens INTEGER, cache_creation_tokens INTEGER,
                output_tokens INTEGER, reasoning_tokens INTEGER, reasoning_chars INTEGER,
                ttft_ms REAL, output_tps REAL, status TEXT, error TEXT,
                estimated_cost_usd REAL, client TEXT
            );",
        )
        .unwrap();
    for (id, model, status, cost) in [
        (1, "north/chat", "completed", Some(0.0)),
        (2, "north/chat", "completed", None),
        (3, "south/chat", "completed", None),
        (4, "south/chat", "failed", None),
    ] {
        ledger
            .execute(
                "INSERT INTO token_usage_turns VALUES
                 (?1, ?1, 'session', 'relay', 'route', ?2, NULL,
                  'responses', 'cold', 5, NULL, NULL, 1, NULL, 0, NULL, NULL,
                  ?3, NULL, ?4, 'Codex')",
                params![id, model, status, cost],
            )
            .unwrap();
    }
    drop(ledger);
    let rows = usage(root, &["--agent", "codex", "--limit", "200"]);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["status"], "failed");
    assert_eq!(rows[1]["upstream_model_id"], "south/chat");
    assert_eq!(rows[2]["upstream_model_id"], "north/chat");
    for row in &rows[1..3] {
        assert_eq!(row["source"], "gateway");
        assert_eq!(row["status"], "completed");
        assert_eq!(row["provider_id"], "relay");
        assert_eq!(row["input_tokens"], 5);
        assert_eq!(row.get("estimated_cost_usd"), Some(&Value::Null));
    }
    assert_eq!(rows[3]["estimated_cost_usd"], 0.0);
}
