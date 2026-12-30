use super::*;
use axum::Json;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{Datelike, Utc};
use codex_mixin::provider::ProviderProtocol;
use ring::digest::{SHA256, digest};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

const MODEL: &str = "sample-history";
const THREAD: &str = "fixture-private-history-thread";
const INPUT: &str = "fixture-private-prompt-for-the-history-database";
const INVALID_KEY: &str = "sk-invalid-fixture-grant";
const UPSTREAM_KEY: &str = "fixture-upstream-grant";

async fn keys(root: &Path, args: &[&str]) -> Value {
    let output = common::tokio_cli(root)
        .args(["--no-tui", "config", "keys"])
        .args(args)
        .arg("--json")
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn start_gateway(root: &Path) -> (common::Gateway, String) {
    let mut gateway = common::Gateway(
        common::tokio_cli(root)
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let runtime = wait_for_runtime(&root.join("runtime.json"), &mut gateway.0).await;
    (gateway, format!("http://{}", runtime.bind))
}

fn bodies(path: &Path) -> Vec<Vec<u8>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.prepare("SELECT body FROM history ORDER BY body")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn body_id(body: &[u8]) -> String {
    let hash = digest(&SHA256, body);
    format!(
        "{:016x}",
        u64::from_be_bytes(hash.as_ref()[..8].try_into().unwrap())
    )
}

async fn completed(response: reqwest::Response, expected_ack: &str) {
    let response = response.error_for_status().unwrap();
    assert_eq!(response.headers()["x-mixin-base-ack"], expected_ack);
    assert_eq!(response.headers()["x-mixin-splice"], "1");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["id"], "resp_history_fixture");
}

fn delta_missed(response: reqwest::Response) {
    assert_eq!(response.status(), StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(response.headers()["x-mixin-delta-miss"], "1");
}

#[tokio::test]
async fn gateway_request_history_is_encrypted_persistent_and_revoked_per_grant() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let observed = inputs.clone();
    let vendor = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            assert!(body["previous_response_id"].is_null());
            observed.lock().unwrap().push(body["input"].clone());
            async move {
                let mut response = json!({"id":"resp_history_fixture","object":"response",
                    "status":"completed","model":body["model"],"output":[]});
                if body["input"] == "first question" || body["input"].is_array() {
                    response["id"] = json!(if body["input"].is_array() {
                        "resp_second"
                    } else {
                        "resp_first"
                    });
                    response["output"] = json!([{"type":"message","role":"assistant",
                        "content":[{"type":"output_text","text":"fixture-private-reply"}]}]);
                }
                if body["stream"] == true {
                    let event = json!({"type":"response.completed","response":response});
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        format!("data: {event}\n\n"),
                    )
                        .into_response()
                } else {
                    Json(response).into_response()
                }
            }
        }),
    );
    let upstream_task = tokio::spawn(async move { axum::serve(listener, vendor).await.unwrap() });

    let mut provider = ProviderPreset::Custom.create("history", UPSTREAM_KEY);
    provider.base_url = format!("http://{upstream}");
    provider.api_path = "/v1/responses".into();
    provider.protocol = ProviderProtocol::OpenAiResponses;
    provider.model_source = ProviderModelSource::Static;
    provider.model_selection = ModelSelectionMode::All;
    provider.cached_models = vec![ProviderModel {
        id: "sample".into(),
        ..Default::default()
    }];
    let config = root.join("config.json");
    save_stored_config_to_path(
        &config,
        &StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
    let ordinary = keys(root, &["create", "--name", "ordinary"]).await;
    let limited = keys(root, &["create", "--name", "limited", "--model", MODEL]).await;
    let ordinary_key = ordinary["key"].as_str().unwrap();
    let limited_key = limited["key"].as_str().unwrap();
    let (mut gateway, base) = start_gateway(root).await;

    let history = config.with_added_extension("history");
    let fingerprint = URL_SAFE_NO_PAD.encode(digest(&SHA256, ordinary_key.as_bytes()));
    let limited_db = history.join(format!("{}.sqlite3", limited["id"].as_str().unwrap()));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    // Use the same thread and request in both grants, above the history size threshold.
    let input = INPUT.repeat(64);
    let raw = json!({"model":MODEL,"input":input,"stream":false}).to_string();
    let start = raw.find(INPUT).unwrap();
    let addition = "continued-";
    let next = format!("{}{addition}{}", &raw[..start], &raw[start..]);
    let id = body_id(raw.as_bytes());
    let next_id = body_id(next.as_bytes());
    let mut delta = Vec::new();
    delta.extend_from_slice(&(start as u32).to_be_bytes());
    delta.extend_from_slice(&((raw.len() - start) as u32).to_be_bytes());
    delta.extend_from_slice(&zstd::bulk::compress(addition.as_bytes(), 1).unwrap());

    let request = |base: &str, mount: &str, key: &str| {
        client
            .post(format!("{base}{mount}/v1/responses"))
            .header(header::CONTENT_TYPE, "application/json")
            .header("thread-id", THREAD)
            .bearer_auth(key)
    };
    let plain =
        |base: &str, mount: &str, key: &str| request(base, mount, key).body(raw.clone()).send();
    let resume = |base: &str, mount: &str, key: &str| {
        request(base, mount, key)
            .header("x-mixin-body-enc", "zstd-splice")
            .header("x-mixin-body-base", &id)
            .header("x-mixin-body-id", &next_id)
            .body(delta.clone())
            .send()
    };
    assert_eq!(
        plain(&base, "/mixin", INVALID_KEY).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(inputs.lock().unwrap().is_empty());
    assert!(fs::read_dir(&history).map_or_else(
        |error| error.kind() == std::io::ErrorKind::NotFound,
        |mut entries| entries.next().is_none()
    ));

    completed(plain(&base, "", ordinary_key).await.unwrap(), &id).await;
    let ordinary_db = fs::read_dir(&history)
        .unwrap()
        .find_map(|file| {
            let file = file.unwrap();
            let name = file.file_name();
            let name = name.to_str().unwrap();
            (name.starts_with("key-") && name.ends_with(".sqlite3")).then(|| file.path())
        })
        .unwrap();
    assert_ne!(
        ordinary_db,
        history.join(format!("key-{fingerprint}.sqlite3"))
    );
    let ordinary_bodies = bodies(&ordinary_db);
    assert_eq!(ordinary_bodies.len(), 1);
    assert!(!limited_db.exists());
    delta_missed(resume(&base, "", limited_key).await.unwrap());
    assert_eq!(inputs.lock().unwrap().len(), 1);

    completed(plain(&base, "/mixin", limited_key).await.unwrap(), &id).await;
    let limited_bodies = bodies(&limited_db);
    assert_eq!(limited_bodies.len(), 1);
    assert_ne!(ordinary_bodies, limited_bodies);
    assert_eq!(bodies(&ordinary_db), ordinary_bodies);

    let first = request(&base, "", ordinary_key)
        .json(&json!({"model":MODEL, "input":"first question","stream":true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(first.contains("resp_first"));
    gateway.0.kill().await.unwrap();
    let (mut restarted, base) = start_gateway(root).await;
    completed(resume(&base, "", ordinary_key).await.unwrap(), &next_id).await;
    completed(
        resume(&base, "/mixin", limited_key).await.unwrap(),
        &next_id,
    )
    .await;
    let continued = format!("{addition}{input}");
    assert_eq!(
        *inputs.lock().unwrap(),
        [
            json!(input),
            json!(input),
            json!("first question"),
            json!(continued),
            json!(continued)
        ]
    );
    // The raw provider must never be asked to resolve a foreign response ID.
    let follow = json!({"model": MODEL, "previous_response_id":"resp_first", "input":"next", "stream": false});
    let foreign = request(&base, "/mixin", limited_key)
        .json(&follow)
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::BAD_REQUEST);
    // A native body larger than the 16 MiB snapshot limit must not send an
    // unresolved response id to a provider that shares the upstream account.
    let oversized = request(&base, "/mixin", limited_key)
        .json(&json!({"model":MODEL,"input":"x".repeat(16 * 1024 * 1024),
            "previous_response_id":"resp_first","stream":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::BAD_REQUEST);
    let reply: Value = request(&base, "", ordinary_key)
        .json(&follow)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["id"], "resp_second");
    request(&base, "", ordinary_key)
        .json(&json!({"model":MODEL,"previous_response_id":"resp_second","input":"last","stream":false}))
        .send().await.unwrap().error_for_status().unwrap().bytes().await.unwrap();
    {
        let seen = inputs.lock().unwrap();
        let prefix = seen[5].as_array().unwrap();
        let last = seen[6].as_array().unwrap();
        assert_eq!(prefix[0]["content"], "first question");
        assert_eq!(prefix[1]["content"][0]["text"], "fixture-private-reply");
        assert_eq!(prefix[2]["content"], "next");
        assert!(last.starts_with(prefix));
        assert_eq!(last[4]["content"], "last");
    }
    let compacted: Value = request(&base, "", ordinary_key)
        .json(&json!({"model":MODEL, "previous_response_id":"resp_first",
            "input":[{"type":"compaction_trigger"}],"stream":false}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(compacted["output"][0]["type"], "compaction");
    request(&base, "", ordinary_key)
        .json(
            &json!({"model":MODEL, "previous_response_id":compacted["id"],
            "input":"after checkpoint","stream":false}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(
        inputs
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        "after checkpoint"
    );

    for path in fs::read_dir(&history).unwrap() {
        let contents = fs::read(path.unwrap().path()).unwrap();
        for secret in [
            INPUT,
            "fixture-private-reply",
            THREAD,
            ordinary_key,
            limited_key,
            INVALID_KEY,
            UPSTREAM_KEY,
        ] {
            assert!(
                !contents
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "a history file contains unencrypted private material"
            );
        }
    }

    // Change only the fixtures on disk while the gateway is stopped.
    restarted.0.kill().await.unwrap();
    assert_eq!(
        Connection::open(&limited_db)
            .unwrap()
            .execute("UPDATE metadata SET day = day - 1", [])
            .unwrap(),
        1
    );
    assert!(
        Connection::open(&ordinary_db)
            .unwrap()
            .execute("UPDATE history SET body = zeroblob(length(body))", [])
            .unwrap()
            > 0
    );

    let (_restarted, base) = start_gateway(root).await;
    // Startup maintenance must reset the expired grant before any new request.
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            let day = Connection::open_with_flags(&limited_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .and_then(|db| {
                    db.query_row("SELECT day FROM metadata", [], |row| row.get::<_, i32>(0))
                });
            if day.is_ok_and(|day| day == Utc::now().date_naive().num_days_from_ce()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("startup must roll over the UTC day while retaining the grant database");
    assert!(bodies(&limited_db).is_empty());
    delta_missed(resume(&base, "/mixin", limited_key).await.unwrap());
    delta_missed(resume(&base, "", ordinary_key).await.unwrap());
    // Replaying the identical baseline repairs a damaged ciphertext.
    completed(plain(&base, "", ordinary_key).await.unwrap(), &id).await;
    completed(resume(&base, "", ordinary_key).await.unwrap(), &next_id).await;

    let ordinary_bodies = bodies(&ordinary_db);
    for (grant, revoked) in [(&limited, &limited_db), (&ordinary, &ordinary_db)] {
        let id = grant["id"].as_str().unwrap();
        assert_eq!(keys(root, &["revoke", id]).await["revoked"], id);
        tokio::time::timeout(STARTUP_TIMEOUT, async {
            while revoked.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("revoking a key must remove its history database");
        if revoked == &limited_db {
            assert_eq!(bodies(&ordinary_db), ordinary_bodies);
            assert_eq!(
                plain(&base, "/mixin", limited_key).await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
            assert!(!revoked.exists());
        }
    }
    assert_eq!(inputs.lock().unwrap().len(), 10);
    upstream_task.abort();
}
