use super::*;
use axum::{Json, body::Body, routing::get};
use std::convert::Infallible;

// The two scenarios use the same real issuer, gateway and priced fixture.
struct SampleHost {
    root: tempfile::TempDir,
    cache_keys: Arc<Mutex<Vec<Value>>>,
    used: Arc<AtomicUsize>,
    wallet: Arc<Mutex<Value>>,
    resumed_reads: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
    base: String,
    client: reqwest::Client,
}

async fn sampled_host(absolute: bool) -> (SampleHost, common::Gateway) {
    let root = tempfile::tempdir().unwrap();
    let cache_keys = Arc::new(Mutex::new(Vec::new()));
    let observed = cache_keys.clone();
    let used = Arc::new(AtomicUsize::new(1900));
    let usage = used.clone();
    let wallet = Arc::new(Mutex::new(
        json!({"unit":"requests","limit":100,"used":80,"reset_at":"2099-01-01T00:00:00Z"}),
    ));
    let balance = wallet.clone();
    let resumed_reads = Arc::new(AtomicUsize::new(0));
    let reads = resumed_reads.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let vendor = Router::new()
        .route(
            "/v1/responses",
            post(move |Json(body): Json<Value>| {
                observed.lock().unwrap().push(body["prompt_cache_key"].clone());
                async move {
                quota_warmup_http_response(body["model"].as_str().unwrap())
                }
            }),
        )
        .route(
            "/quota",
            get(move || {
                let used = usage.load(Ordering::SeqCst) as f64 / 100.0;
                let counter = balance.lock().unwrap().clone();
                let reads=reads.clone();
                async move {
                    if absolute {
                        return Json(counter);
                    }
                    if used==5.0 {
                        // Two callers racing to wake the idle meter must wait
                        // for the same slow observation of a later week.
                        reads.fetch_add(1,Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(450)).await;
                        return Json(json!({"unit":"percent","limit":100,"used":used,
                            "window_seconds":604800,"reset_at":(chrono::Utc::now()+chrono::Duration::days(1)).to_rfc3339()}));
                    }
                    Json(json!({"unit":"percent","limit":100,"used":used,
                        "reset_at":"2099-01-01T00:00:00Z"}))
                }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, vendor).await.unwrap() });
    fs::write(
        root.path().join("models_dev_api.json"),
        json!({"weights":{"models":{
            "small":{"cost":{"input":1,"output":1}},
            "medium":{"cost":{"input":3,"output":3}},
            "large":{"cost":{"input":4,"output":4}}
        }}})
        .to_string(),
    )
    .unwrap();
    let mut provider = ProviderPreset::Custom.create("weights", "local-fixture");
    provider.base_url = url.clone();
    provider.quota_url = Some(format!("{url}/quota"));
    provider.model_source = ProviderModelSource::Static;
    provider.model_selection = ModelSelectionMode::All;
    provider.cached_models = ["small", "medium", "large"]
        .into_iter()
        .map(|id| ProviderModel {
            id: id.into(),
            ..Default::default()
        })
        .collect();
    save_stored_config_to_path(
        &root.path().join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            gateway_api_key: Some("local-only".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let (gateway, base) = launch_sampled(root.path()).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    (
        SampleHost {
            root,
            cache_keys,
            used,
            wallet,
            resumed_reads,
            server,
            base,
            client,
        },
        gateway,
    )
}

async fn launch_sampled(root: &std::path::Path) -> (common::Gateway, String) {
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

impl SampleHost {
    fn counter(&self, used: u64, cap: u64) {
        let mut row = self.wallet.lock().unwrap();
        row["used"] = json!(used);
        row["limit"] = json!(cap);
    }
    async fn issue(&self, name: &str, percent: u8) -> String {
        let policy = json!({"models":["small-weights","medium-weights"],"budgets":[
            {"source":"sampled","provider_id":"weights","quota_id":"quota","percent":percent}
        ]});
        let output = common::tokio_cli(self.root.path())
            .args([
                "--no-tui",
                "remote",
                "invite",
                "--name",
                name,
                "--url",
                &self.base,
                "--json",
                "--limits-json",
                &policy.to_string(),
            ])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let invite: Value = serde_json::from_slice(&output.stdout).unwrap();
        let ticket = invite["link"].as_str().unwrap().split_once('#').unwrap().1;
        let paired: Value = self
            .client
            .post(format!("{}/mixin/v1/pair", self.base))
            .bearer_auth(ticket)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        paired["key"].as_str().unwrap().to_owned()
    }
    async fn send(&self, model: &str, key: &str) -> StatusCode {
        let mount = if key == "local-only" { "" } else { "/mixin" };
        let response = self
            .client
            .post(format!("{}{mount}/v1/responses", self.base))
            .bearer_auth(key)
            .json(&json!({"model":model,"input":"hello","stream":true,"prompt_cache_key":"shared"}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        if status.is_success() {
            assert!(text.contains("response.completed"));
        }
        status
    }
    async fn readings(&self) -> std::collections::HashMap<String, Value> {
        let out = common::tokio_cli(self.root.path())
            .args(["--no-tui", "remote", "devices", "--json"])
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
        let list: Value = serde_json::from_slice(&out.stdout).unwrap();
        list["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| {
                (
                    d["name"].as_str().unwrap().to_owned(),
                    d["meters"][0].clone(),
                )
            })
            .collect::<std::collections::HashMap<_, _>>()
    }
    async fn wait_used(
        &self,
        name: &str,
        expected: f64,
    ) -> std::collections::HashMap<String, Value> {
        tokio::time::timeout(STARTUP_TIMEOUT, async {
            loop {
                let rows = self.readings().await;
                if rows[name]["used"].as_f64() == Some(expected) {
                    break rows;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        })
        .await
        .expect("the upstream debit should settle at the current limit")
    }
}

#[tokio::test]
async fn sampled_absolute_quota_charges_the_spender_when_capacity_changes() {
    let (host, _gateway) = sampled_host(true).await;
    let a = host.issue("one", 5).await;
    let b = host.issue("two", 50).await;
    // Only A spent during the top-up. Its cost is 20 / 200, even
    // though upstream utilization fell from 80% to 50%.
    assert_eq!(host.send("small-weights", &a).await, StatusCode::OK);
    host.counter(100, 200);
    assert_eq!(host.wait_used("one", 10.).await["two"]["used"], 0.);
    assert_eq!(
        host.send("small-weights", &a).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // The next 8 / 200 was B's alone; no prior pending A weight remains.
    assert_eq!(host.send("small-weights", &b).await, StatusCode::OK);
    host.counter(108, 200);
    assert_eq!(host.wait_used("two", 4.).await["one"]["used"], 10.);
    host.server.abort();
}

/// Restore a host that slept across a dated reset. Both turns are real; the
/// synthetic receipt times place only B's completed turn in the current window.
#[tokio::test]
async fn sampled_zero_at_rollover_keeps_new_turn_and_migrates_untyped_cursors() {
    let (mut host, gateway) = sampled_host(true).await;
    let a = host.issue("one", 5).await;
    let b = host.issue("two", 30).await;
    assert_eq!(host.send("small-weights", &a).await, StatusCode::OK);
    assert_eq!(host.send("small-weights", &b).await, StatusCode::OK);
    let ledger = host.root.path().join("usage.sqlite3");
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            if rusqlite::Connection::open(&ledger)
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM token_usage_turns WHERE status='completed'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .ok()
                == Some(2)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    drop(gateway);
    let now = chrono::Utc::now().timestamp();
    let start = now - 60;
    let end = start + 3600;
    rusqlite::Connection::open(&ledger).unwrap().execute(
        "UPDATE token_usage_turns SET at_ms=?1 WHERE id=(SELECT MIN(id) FROM token_usage_turns)",
        [(start-2)*1000]).unwrap();
    let path = host.root.path().join("config.json.devices.json");
    let mut devices: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for g in devices.as_array_mut().unwrap() {
        let m = &mut g["meters"][0];
        m["reset_at"] = json!(start);
        m["sample"]["attempted_at"] = json!(start - 1);
        m["sample"]["checked_at"] = json!(start - 1);
    }
    fs::write(&path, serde_json::to_vec(&devices).unwrap()).unwrap();
    *host.wallet.lock().unwrap() = json!({"unit":"requests","limit":100,"used":0,"window_seconds":3600,
        "reset_at":chrono::DateTime::from_timestamp(end,0).unwrap().to_rfc3339()});
    let (gateway, new_base) = launch_sampled(host.root.path()).await;
    host.base = new_base;
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while host.readings().await["one"]["reset_at"].as_i64() != Some(end) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    host.counter(8, 100);
    assert_eq!(host.wait_used("two", 8.).await["one"]["used"], 0.);
    // A new pending request precedes an upgrade from #397. It must not
    // inherit an 8-requests -> 80-tokens change; B's earned debit is retained.
    assert_eq!(host.send("small-weights", &a).await, StatusCode::OK);
    drop(gateway);
    let mut devices: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for g in devices.as_array_mut().unwrap() {
        // B's older plugin did not report an end date. A newly declared
        // cutoff for this same account is not 80 invented points of usage.
        if g["name"] == "two" {
            g["meters"][0]["reset_at"] = json!(i64::MAX);
        }
        let s = &mut g["meters"][0]["sample"];
        s.as_object_mut().unwrap().remove("dimension");
        s["attempted_at"] = json!(start - 1);
    }
    fs::write(&path, serde_json::to_vec(&devices).unwrap()).unwrap();
    {
        let mut wallet = host.wallet.lock().unwrap();
        wallet["unit"] = json!("tokens");
        wallet.as_object_mut().unwrap().remove("window_seconds");
    }
    host.counter(80, 200);
    let (_gateway, new_base) = launch_sampled(host.root.path()).await;
    host.base = new_base;
    // First use forces validation even when the previous poll was recent.
    assert_eq!(host.send("small-weights", &b).await, StatusCode::OK);
    let meters = host.readings().await;
    assert_eq!(meters["one"]["used"], 0.);
    assert_eq!(meters["two"]["used"], 8.);
    assert_eq!(meters["two"]["unattributed"], 0.);
    host.counter(84, 200);
    assert_eq!(host.wait_used("two", 10.).await["one"]["used"], 0.);
    host.server.abort();
}

/// Shares are charged against changes observed after issuance, not the
/// account's initial balance. A 1:3:4 price split must include local work.
#[tokio::test]
async fn sampled_window_attributes_two_shares_and_local_usage() {
    let (host, gateway) = sampled_host(false).await;
    let a = host.issue("one", 2).await;
    let b = host.issue("two", 50).await;
    assert_eq!(host.readings().await["one"]["used"].as_f64(), Some(0.0));
    let directory: Value = host
        .client
        .get(format!("{}/mixin/v1/models", host.base))
        .bearer_auth(&a)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(directory["data"].as_array().unwrap().len(), 2);
    assert_eq!(directory["limits"]["budgets"], json!([]));
    assert_eq!(directory["sampled_budgets"][0]["quota_id"], "quota");
    assert_eq!(host.send("large-weights", &a).await, StatusCode::FORBIDDEN);
    for (model, key) in [
        ("small-weights", a.as_str()),
        ("medium-weights", &b),
        ("large-weights", "local-only"),
    ] {
        assert_eq!(host.send(model, key).await, StatusCode::OK);
    }
    {
        let keys = host.cache_keys.lock().unwrap();
        assert_eq!(keys.len(), 3);
        assert!(keys[0].is_string() && keys[1].is_string());
        assert_ne!(keys[0], keys[1]);
        assert_ne!(keys[0], "shared");
        assert_ne!(keys[1], "shared");
        assert_eq!(keys[2], "shared");
    }
    // Represent a delayed report without sleeping for over a minute. These
    // are the three real, correctly priced replies from the fixture gateway.
    let ledger = host.root.path().join("usage.sqlite3");
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            if let Ok(db) = rusqlite::Connection::open(&ledger)
                && db
                    .query_row("SELECT COUNT(*) FROM token_usage_turns", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .ok()
                    == Some(3)
            {
                db.execute("UPDATE token_usage_turns SET at_ms=at_ms-61000", [])
                    .unwrap();
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    let before = host.readings().await["one"]["sampled_at"].as_i64().unwrap();
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while host.readings().await["one"]["sampled_at"].as_i64().unwrap() <= before {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    })
    .await
    .unwrap();
    host.used.store(2700, Ordering::SeqCst);
    let rows = host.wait_used("one", 1.0).await;
    assert_eq!(rows["two"]["used"].as_f64(), Some(3.0));
    let allocation = &rows["one"]["last_allocation"];
    assert_eq!(allocation["local_points"].as_f64(), Some(4.0));
    assert_eq!(allocation["other_points"].as_f64(), Some(3.0));
    assert_eq!(allocation["turns"][0]["model"], "small");
    assert_eq!(allocation["turns"][0]["points"].as_f64(), Some(1.0));
    assert_eq!(allocation["basis"], "usd");
    assert_eq!(allocation["total_requests"], 3);
    let recipient: Value = host
        .client
        .get(format!("{}/mixin/v1/quotas", host.base))
        .bearer_auth(&a)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(recipient[0]["used"].as_f64(), Some(1.0));
    assert_eq!(recipient[0]["remaining"].as_f64(), Some(1.0));
    assert!(recipient[0].get("last_allocation").is_none());
    assert_eq!(rows["one"]["unit"], "percent");
    assert_eq!(rows["one"]["quota_id"], "quota");
    assert_eq!(host.send("small-weights", &a).await, StatusCode::OK);
    host.used.store(2800, Ordering::SeqCst);
    let rows = host.wait_used("one", 2.0).await;
    assert_eq!(rows["two"]["used"].as_f64(), Some(3.0));
    assert_eq!(rows["one"]["sample_status"], "exhausted");
    assert_eq!(rows["one"]["last_allocation"]["basis"], "single_owner");
    assert_eq!(
        host.send("small-weights", &a).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(host.send("medium-weights", &b).await, StatusCode::OK);
    assert_eq!(
        host.send("small-weights", "local-only").await,
        StatusCode::OK
    );
    // Reopening the actual server must not lose its cursor or grant a new allowance.
    drop(gateway);
    let mut restarted = common::Gateway(
        common::tokio_cli(host.root.path())
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let runtime = wait_for_runtime(&host.root.path().join("runtime.json"), &mut restarted.0).await;
    let blocked = host
        .client
        .post(format!("http://{}/mixin/v1/responses", runtime.bind))
        .bearer_auth(&a)
        .json(&json!({"model":"small-weights","input":"continued","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(host.readings().await["one"]["used"].as_f64(), Some(2.0));
    drop(restarted);

    // Restore the isolated fixture as if the host had slept through multiple
    // resets. Only the local reply is in the latest week, so neither short
    // link owes any of the new five-point change.
    let now = chrono::Utc::now().timestamp();
    let path = host.root.path().join("config.json.devices.json");
    let mut devices: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for grant in devices.as_array_mut().unwrap() {
        let past = now - 10 * 86400;
        grant["paired_at"] = json!(past);
        let meter = &mut grant["meters"][0];
        meter["reset_at"] = json!(past);
        for key in ["activity_at", "attempted_at", "checked_at"] {
            meter["sample"][key] = json!(past);
        }
    }
    fs::write(&path, serde_json::to_vec(&devices).unwrap()).unwrap();
    let db = rusqlite::Connection::open(&ledger).unwrap();
    db.execute(
        "UPDATE token_usage_turns SET at_ms=CASE WHEN grant_id IS NULL THEN ?1 ELSE ?2 END",
        rusqlite::params![(now - 86400) * 1000, (now - 8 * 86400) * 1000],
    )
    .unwrap();
    drop(db);
    host.used.store(500, Ordering::SeqCst);
    let mut resumed = common::Gateway(
        common::tokio_cli(host.root.path())
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let runtime = wait_for_runtime(&host.root.path().join("runtime.json"), &mut resumed.0).await;
    let wake = |key: &str| {
        host.client
            .post(format!("http://{}/mixin/v1/responses", runtime.bind))
            .bearer_auth(key)
            .json(&json!({"model":"small-weights","input":"fresh","stream":true}))
            .send()
    };
    let (one, two) = tokio::join!(wake(&a), wake(&b));
    for response in [one, two] {
        assert!(
            response
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap()
                .contains("response.completed")
        );
    }
    assert_eq!(host.resumed_reads.load(Ordering::SeqCst), 1);
    let fresh = host.readings().await;
    assert_eq!(fresh["one"]["used"].as_f64(), Some(0.0));
    assert_eq!(fresh["two"]["used"].as_f64(), Some(0.0));
    drop(resumed);
    // Now miss a reset without a measured span. The two just-completed remote
    // requests must not split a balance from an unidentified intervening window.
    let mut devices: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for grant in devices.as_array_mut().unwrap() {
        let meter = &mut grant["meters"][0];
        let past = now - 10 * 86400;
        meter["reset_at"] = json!(past);
        for key in ["activity_at", "attempted_at", "checked_at"] {
            meter["sample"][key] = json!(past);
        }
    }
    fs::write(&path, serde_json::to_vec(&devices).unwrap()).unwrap();
    host.used.store(700, Ordering::SeqCst);
    let mut resumed = common::Gateway(
        common::tokio_cli(host.root.path())
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let runtime = wait_for_runtime(&host.root.path().join("runtime.json"), &mut resumed.0).await;
    let response = host
        .client
        .post(format!("http://{}/mixin/v1/responses", runtime.bind))
        .bearer_auth(&b)
        .json(&json!({"model":"small-weights","input":"wake","stream":true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(response.contains("response.completed"));
    let baseline = host.readings().await;
    for name in ["one", "two"] {
        assert_eq!(baseline[name]["used"].as_f64(), Some(0.));
        assert_eq!(baseline[name]["unattributed"].as_f64(), Some(7.));
    }
    host.used.store(800, Ordering::SeqCst);
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while host.readings().await["two"]["used"].as_f64() != Some(1.) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(host.readings().await["one"]["used"].as_f64(), Some(0.));
    host.server.abort();
}

/// Drive the real issuer, middleware, relay and ledger. The first provider
/// advertises a measurable request quota. The second only has a percentage.
#[tokio::test]
async fn grants_enforce_model_concurrency_and_provider_shares() {
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let release = Arc::new(Notify::new());
    let sends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts = sends.clone();
    let upstream = Router::new()
        .route("/v1/responses", post(move |State(gate): State<Arc<Notify>>, headers: HeaderMap, bytes: axum::body::Bytes| {
            attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move {
            if headers.contains_key(header::CONTENT_ENCODING) {
                return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
            }
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let model = body["model"].as_str().unwrap().to_owned();
            if model == "failed" {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            if model != "slow" {
                return quota_warmup_http_response(&model);
            }
            let frames = async_stream::stream! {
                yield Ok::<_, Infallible>("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ready\"}\n\n".to_owned());
                gate.notified().await;
                yield Ok(quota_warmup_sse(&model).replace("\"input_tokens\":12", "\"input_tokens\":1200"));
            };
            Response::builder().header(header::CONTENT_TYPE, "text/event-stream").body(Body::from_stream(frames)).unwrap()
        }}).options(|| async { [(header::ACCEPT_ENCODING, "gzip")] }))
        .route("/requests", get(|| async {
            Json(json!({"unit":"requests","limit":10,"used":3,
                "reset_at":(chrono::Utc::now()+chrono::Duration::hours(1)).to_rfc3339()}))
        }))
        .route("/percent", get(|| async {
            Json(json!({"unit":"percent","limit":100,"used":70,
                "reset_at":(chrono::Utc::now()+chrono::Duration::hours(1)).to_rfc3339()}))
        }))
        .with_state(release.clone());
    let vendor = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let provider = |id: &str, models: &[&str], quota: &str| {
        let mut provider = ProviderPreset::Custom.create(id, "fixture-only");
        provider.base_url = url.clone();
        provider.quota_url = Some(format!("{url}/{quota}"));
        provider.model_source = ProviderModelSource::Static;
        provider.model_selection = ModelSelectionMode::All;
        provider.cached_models = models
            .iter()
            .map(|id| ProviderModel {
                id: (*id).into(),
                ..Default::default()
            })
            .collect();
        provider
    };
    let config = root.path().join("config.json");
    let mut host = StoredGatewayConfig {
        providers: vec![
            provider("shared", &["slow", "fast", "failed"], "requests"),
            provider("other", &["fast"], "percent"),
        ],
        failover_routes: vec![
            codex_mixin::config::FailoverRoute {
                id: None,
                source: "failed-shared".into(),
                fallbacks: vec!["fast-other".into()],
            },
            codex_mixin::config::FailoverRoute {
                id: Some("two".into()),
                source: "fast-shared".into(),
                fallbacks: vec!["fast-other".into()],
            },
        ],
        ..Default::default()
    };
    save_stored_config_to_path(&config, &host).unwrap();
    let mut gateway = common::Gateway(
        common::tokio_cli(root.path())
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let runtime = wait_for_runtime(&root.path().join("runtime.json"), &mut gateway.0).await;
    let base = format!("http://{}", runtime.bind);
    let api = format!("{base}/mixin/v1");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    let policy = json!({"models":["fast-shared","slow-shared"], "max_concurrent":1,
        "budgets":[{"provider_id":"shared","source":"official","percent":20}]});
    let issue = common::tokio_cli(root.path())
        .args([
            "--no-tui",
            "remote",
            "invite",
            "--url",
            &base,
            "--name",
            "tablet",
            "--limits-json",
            &policy.to_string(),
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        issue.status.success(),
        "{}",
        String::from_utf8_lossy(&issue.stderr)
    );
    let invite: Value = serde_json::from_slice(&issue.stdout).unwrap();
    assert_eq!(invite["meters"][0]["limit"], 2);
    let ticket = invite["link"].as_str().unwrap().split_once('#').unwrap().1;
    let device: Value = client
        .post(format!("{api}/pair"))
        .bearer_auth(ticket)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let key = device["key"].as_str().unwrap();
    let get_json = async |path: &str, key: &str| -> Value {
        client
            .get(format!("{api}/{path}"))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    };
    let call = |model: &str, credential: &str| {
        client
            .post(format!("{api}/responses"))
            .bearer_auth(credential)
            .json(&json!({"model":model, "input":"hello", "max_output_tokens":32, "stream":true}))
            .send()
    };
    let models = get_json("models", key).await;
    assert_eq!(models["data"].as_array().unwrap().len(), 2);
    assert_eq!(models["providers"].as_array().unwrap().len(), 1);
    for hidden in ["fast-other", "auto/two", "failed-shared"] {
        assert_eq!(
            call(hidden, key).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    let mut slow = call("slow-shared", key)
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(slow.chunk().await.unwrap().is_some());
    // A configuration reload must not make an in-flight slot available.
    host.providers[0].display_name = "Renamed".into();
    save_stored_config_to_path(&config, &host).unwrap();
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while get_json("models", key).await["providers"][0]["display_name"] != "Renamed" {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        call("fast-shared", key).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    release.notify_one();
    assert!(slow.text().await.unwrap().contains("response.completed"));
    assert!(
        call("fast-shared", key)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );
    assert_eq!(
        call("fast-shared", key).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let quotas = get_json("quotas", key).await;
    assert_eq!(quotas.as_array().unwrap().len(), 1);
    assert_eq!(quotas[0]["used"], 2);
    assert_eq!(quotas[0]["remaining"], 0);

    // An allowed direct target does not grant its otherwise working fallback.
    let restricted = common::tokio_cli(root.path())
        .args([
            "--no-tui",
            "config",
            "keys",
            "create",
            "--name",
            "single",
            "--model",
            "failed-shared",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(restricted.status.success());
    let restricted: Value = serde_json::from_slice(&restricted.stdout).unwrap();
    let blocked = call("failed-shared", restricted["key"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::BAD_GATEWAY);

    // A limited API key is independent of the device and can use both paths.
    let limits = json!({"models":["fast-shared", "failed-shared", "fast-other", "auto/two"],
        "budgets":[{"provider_id":"other","percent":25,"total":800,"unit":"tokens","period":"month"},
                   {"source":"custom","percent":100,"total":3}]});
    let issued = common::tokio_cli(root.path())
        .args([
            "--no-tui",
            "config",
            "keys",
            "create",
            "--name",
            "limited",
            "--json",
            "--limits-json",
            &limits.to_string(),
        ])
        .output()
        .await
        .unwrap();
    assert!(
        issued.status.success(),
        "{}",
        String::from_utf8_lossy(&issued.stderr)
    );
    let grant: Value = serde_json::from_slice(&issued.stdout).unwrap();
    let direct = grant["key"].as_str().unwrap();
    assert_eq!(grant["meters"][0]["source"], "custom");
    assert_eq!(grant["meters"][0]["limit"], 200);
    for path in [
        "usage",
        "usage/daily?days=1",
        "usage/series?window=24h&by_provider=true",
    ] {
        assert_eq!(get_json(path, direct).await, json!([]));
    }
    let hidden = client
        .get(format!("{base}/v1/models/slow-shared"))
        .header("x-api-key", direct)
        .send()
        .await
        .unwrap();
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        client
            .get(format!("{base}/v1/usage/turns"))
            .bearer_auth(direct)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let chat = client.post(format!("{base}/v1/chat/completions")).header("x-api-key",direct)
        .json(&json!({"model":"fast-other","messages":[{"role":"user","content":"hello"}],"max_tokens":32}))
        .send().await.unwrap();
    assert_eq!(chat.status(), StatusCode::OK);
    // No polling: the next read after completion must see the actual charge.
    let rows = get_json("quotas", direct).await;
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|row| row["provider_id"] == "other" && row["used"] == 15)
    );
    assert_eq!(get_json("usage", direct).await[0]["request_count"], 1);
    assert_eq!(
        get_json("usage/daily?days=1", direct).await[0]["request_count"],
        1
    );
    let series = get_json("usage/series?window=24h&by_provider=true", direct).await;
    assert_eq!(series[0]["requests"], 1);
    assert_eq!(series[0]["provider_id"], "other");
    // An authorized fallback debits the real provider, as well as the
    // per-grant attempt budget for both upstream attempts.
    assert!(
        call("failed-shared", direct)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );
    let by_provider = get_json("usage", direct).await;
    assert!(
        by_provider
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["provider_id"] == "other" && r["request_count"] == 2)
    );
    assert_eq!(
        call("fast-other", direct).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let revoke = common::tokio_cli(root.path())
        .args([
            "--no-tui",
            "config",
            "keys",
            "revoke",
            grant["id"].as_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(revoke.status.success());
    assert_eq!(
        call("fast-other", direct).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    // A compressed POST gets a 415, then only the second grant has
    // enough requests left to send the plain representation.
    for total in [1, 2] {
        let result = common::tokio_cli(root.path())
            .args([
                "--no-tui",
                "config",
                "keys",
                "create",
                "--name",
                "retry",
                "--json",
                "--limits-json",
                &json!({"budgets":[{"source":"custom","percent":100,"total":total}]}).to_string(),
            ])
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let auth: Value = serde_json::from_slice(&result.stdout).unwrap();
        let retry = auth["key"].as_str().unwrap();
        sends.store(0, std::sync::atomic::Ordering::Relaxed);
        let reply = client
            .post(format!("{api}/responses"))
            .bearer_auth(retry)
            .json(&json!({"model":"fast-shared","stream":true,"input":"x".repeat(70 * 1024)}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            reply.status(),
            if total == 1 {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::OK
            }
        );
        assert_eq!(sends.load(std::sync::atomic::Ordering::Relaxed), total);
        assert_eq!(get_json("quotas", retry).await[0]["used"], total);
    }
    // Hold two live reservations across a failed ledger publication.
    // A different process must recover both overages exactly once.
    let result = common::tokio_cli(root.path())
        .args([
            "--no-tui",
            "config",
            "keys",
            "create",
            "--name",
            "recover",
            "--json",
            "--limits-json",
            &json!({"budgets":[{"unit":"tokens","source":"custom","percent":100,"total":1000}]})
                .to_string(),
        ])
        .output()
        .await
        .unwrap();
    assert!(result.status.success());
    let auth: Value = serde_json::from_slice(&result.stdout).unwrap();
    let recovery = auth["key"].as_str().unwrap();
    let mut first = call("slow-shared", recovery)
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(first.chunk().await.unwrap().is_some());
    let mut second = call("slow-shared", recovery)
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(second.chunk().await.unwrap().is_some());
    let ledger = config.with_added_extension("devices.json");
    let saved = root.path().join("saved");
    std::fs::rename(&ledger, &saved).unwrap();
    std::fs::create_dir(&ledger).unwrap();
    release.notify_waiters();
    for stream in [first, second] {
        assert!(stream.text().await.unwrap().contains("response.completed"));
    }
    std::fs::remove_dir(&ledger).unwrap();
    std::fs::rename(&saved, &ledger).unwrap();
    for _ in 0..2 {
        let listed = common::tokio_cli(root.path())
            .args(["--no-tui", "config", "keys", "list", "--json"])
            .output()
            .await
            .unwrap();
        assert!(listed.status.success());
        let data: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
        let row = data
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == auth["id"])
            .unwrap();
        assert_eq!(row["meters"][0]["used"], 2406);
        assert!(row.get("pending").is_none());
    }
    assert_eq!(
        call("fast-shared", recovery).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    host.context.enabled = true;
    host.providers[0].display_name = "Context enabled".into();
    save_stored_config_to_path(&config, &host).unwrap();
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while get_json("models", key).await["providers"][0]["display_name"] != "Context enabled" {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    let issued = common::tokio_cli(root.path())
        .args([
            "--no-tui",
            "config",
            "keys",
            "create",
            "--name",
            "fork",
            "--json",
            "--max-concurrent",
            "1",
        ])
        .output()
        .await
        .unwrap();
    assert!(issued.status.success());
    let fork: Value = serde_json::from_slice(&issued.stdout).unwrap();
    let owner = fork["key"].as_str().unwrap();
    let compact = client.post(format!("{api}/responses/compact")).bearer_auth(owner)
        .header("thread-id","parent").json(&json!({"model":"fast-shared","input":[
            {"role":"user","content":"private opening"},{"role":"assistant","content":"private reply"},
            {"role":"user","content":"second question"}]})).send().await.unwrap()
        .error_for_status().unwrap().json::<Value>().await.unwrap();
    let checkpoint = &compact["output"][0];
    assert!(checkpoint["encrypted_content"].is_string());
    let replay = |endpoint: &str, who: &str| {
        client.post(format!("{api}/{endpoint}"))
        .bearer_auth(who).header("thread-id","child")
        .json(&json!({"model":"fast-shared","stream":true,"input":[checkpoint,{"role":"user","content":"follow up"}]}))
        .send()
    };
    for endpoint in ["responses", "responses/compact"] {
        let reply = replay(endpoint, key).await.unwrap();
        assert_eq!(
            reply.status(),
            StatusCode::BAD_REQUEST,
            "{}",
            reply.text().await.unwrap()
        );
    }
    let own = replay("responses", owner).await.unwrap();
    assert_eq!(
        own.status(),
        StatusCode::OK,
        "{}",
        own.text().await.unwrap()
    );
    assert!(own.text().await.unwrap().contains("response.completed"));
    vendor.abort();
}
