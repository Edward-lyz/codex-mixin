mod common;

use std::path::Path;

use chrono::{TimeDelta, Utc};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[test]
fn usage_rejects_ignored_day_ranges_before_reading_data() {
    let temp = tempfile::tempdir().unwrap();
    for flags in [
        &["--series", "--days", "30"][..],
        &[
            "--turns",
            "--include-local",
            "--days",
            "0",
            "--since-ms",
            "1",
        ],
    ] {
        let output = common::cli(temp.path())
            .args(["--no-tui", "--json-errors", "usage", "--json"])
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{flags:?}");
        assert!(output.stdout.is_empty());
        let failure: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(failure["error"]["code"], "invalid_arguments");
        assert_eq!(failure["error"]["committed"], false);
        assert!(
            failure["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--days")
        );
    }
}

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
    let ledger = gateway_ledger(root);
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

#[test]
fn codex_cache_writes_split_on_only_one_side_keep_the_gateway_reply() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let now = Utc::now();
    // All prompts have 130 input tokens including 110 reads. Only the last
    // two pairs describe the same reply with the write split on one side.
    let samples = [
        (None, Some(9), false),
        (Some(0), Some(9), true),
        (Some(7), Some(9), true),
        (None, Some(9), true),
        (Some(9), None, true),
    ];
    let time = |i: usize| now - TimeDelta::seconds(100 - i as i64 * 15);
    let mut total = 0;
    write_log(
        root,
        "codex/sessions/2026/01/01/rollout-writes.jsonl",
        samples.iter().enumerate().map(|(i, (write, _, _))| {
            let mut counters = json!({
                "input_tokens":130,"cached_input_tokens":110,"output_tokens":40+i
            });
            if let Some(write) = write {
                counters["cache_write_input_tokens"] = json!(write);
            }
            total += 170 + i;
            json!({"type":"token_usage_record","timestamp":time(i).to_rfc3339(),"payload":{
                "session_id":"test-codex-session","response_id":format!("response-{i}"),
                "model":"shared-relay","thread_token_usage":{"total_tokens":total},"usage":counters
            }})
        }),
    );
    let args = ["--include-local", "--agent", "codex"];
    let local = usage(root, &args);
    assert_eq!(local.len(), samples.len());
    let session = local[0]["session"].as_str().unwrap();
    let ledger = gateway_ledger(root);
    for (i, (_, write, same_session)) in samples.into_iter().enumerate() {
        ledger
            .execute(
                "INSERT INTO token_usage_turns VALUES
                 (NULL, ?1, ?2, 'relay', 'shared-relay', 'shared', NULL,
                  'responses', 'cold', ?3, 110, ?4, ?5, NULL, 0, NULL, NULL, 'Codex')",
                params![
                    time(i).timestamp_millis() - 1000,
                    if same_session { session } else { "other-tag" },
                    20 - write.unwrap_or(0),
                    write,
                    40 + i,
                ],
            )
            .unwrap();
    }
    drop(ledger);
    let rows = usage(root, &args);
    let unpaired: Vec<_> = rows
        .iter()
        .filter(|row| row["source"] == "local_session")
        .map(|row| row["output_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(unpaired, [42, 41, 40]);
    assert_eq!(rows.len(), 8);
    let page = usage(
        root,
        &["--include-local", "--agent", "codex", "--limit", "2"],
    );
    assert_eq!(page.len(), 2);
    assert!(
        page.iter()
            .all(|row| row["source"] == "gateway" && row["provider_id"] == "relay")
    );
    assert_eq!(page[0]["output_tokens"], 44);
    assert_eq!(page[1]["output_tokens"], 43);
}

#[test]
fn folded_codex_writes_preserve_model_ids_and_yield_to_exact_splits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let now = Utc::now();
    let at = |seconds| now - TimeDelta::seconds(seconds);
    let samples = [
        (70, "gpt-4o-2024-05-13", "same", 40, None),
        (50, "vendor-a/shared", "same", 41, None),
        (30, "shared", "same", 42, None),
        // The older call is closer, but this one matches the exact split
        // in the existing short-window pass for different session tags.
        (28, "shared", "other", 42, Some(9)),
    ];
    let mut total = 0;
    write_log(
        root,
        "codex/sessions/2026/01/01/rollout-models.jsonl",
        samples
            .into_iter()
            .map(|(seconds, model, session, output, write)| {
                total += 130 + output;
                json!({"type":"token_usage_record","timestamp":at(seconds).to_rfc3339(),"payload":{
                    "session_id":session,"response_id":format!("response-{seconds}"),"model":model,
                    "thread_token_usage":{"total_tokens":total},
                    "usage":{"input_tokens":130,"cached_input_tokens":110,
                             "cache_write_input_tokens":write,"output_tokens":output}
                }})
            }),
    );
    let args = ["--include-local", "--agent", "codex"];
    let local = usage(root, &args);
    assert_eq!(local.len(), 4);
    let session = local[1]["session"].as_str().unwrap();
    let ledger = gateway_ledger(root);
    for (seconds, model, output) in [
        (71, "gpt-4o-2024-11-20", 40),
        (51, "vendor-b/shared", 41),
        (31, "shared", 42),
    ] {
        ledger
            .execute(
                "INSERT INTO token_usage_turns VALUES
                 (NULL, ?1, ?2, 'relay', ?3, ?3, NULL,
                  'responses', 'cold', 11, 110, 9, ?4, NULL, 0, NULL, NULL, 'Codex')",
                params![at(seconds).timestamp_millis(), session, model, output],
            )
            .unwrap();
    }
    drop(ledger);
    let rows = usage(root, &args);
    assert_eq!(rows.len(), 6, "{rows:?}");
    let remaining: Vec<_> = rows
        .iter()
        .filter(|row| row["source"] == "local_session")
        .map(|row| row["local_call_id"].as_str().unwrap())
        .collect();
    let expected: Vec<_> = local[1..]
        .iter()
        .map(|row| row["local_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(remaining, expected);
}

fn gateway_ledger(root: &Path) -> Connection {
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
