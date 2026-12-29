//! Baidu OneAPI short recovery retries via `ProviderAdapter` + `RequestRetrier`.
//!
//! Covers: structured user_rate_limit evidence (no bare TPM substring),
//! Retry-After hints bounded by the recovery window, deterministic quota /
//! budget / context exclusions, 5xx and opaque 400 handoff to shared routing,
//! non-Baidu single-send behavior, max extra attempts, slow in-flight recovery
//! completion without cancellation, real gzip -> 415 -> raw sequences above
//! the 64 KiB compression threshold, cancellation during backoff, device
//! SendBudget debits 1:1 with real POSTs under cross-window lock waits, and
//! managed DUCX 401 refresh for both initial and recovery sends.

use std::convert::Infallible;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use codex_mixin::config::{FailoverRoute, StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{
    BaiduAuthBridge, ModelRefreshPolicy, ProviderDefinition, ProviderModel, ProviderModelSource,
    ProviderPreset, ProviderProtocol,
};
use serde_json::{Value, json};

mod common;

#[cfg(unix)]
#[allow(dead_code)]
#[path = "common/ducx.rs"]
mod ducx;

const GATEWAY_KEY: &str = "gateway-key";
const PRIMARY_MODEL: &str = "Primary-Model";
const BACKUP_MODEL: &str = "Backup-Model";

#[derive(Clone)]
struct Reply {
    status: StatusCode,
    retry_after: Option<String>,
    body: String,
}

impl Reply {
    fn json(status: StatusCode, value: Value) -> Self {
        Self {
            status,
            retry_after: None,
            body: value.to_string(),
        }
    }

    fn sse(body: String) -> Self {
        Self {
            status: StatusCode::OK,
            retry_after: None,
            body,
        }
    }

    fn with_retry_after(mut self, value: &str) -> Self {
        self.retry_after = Some(value.to_owned());
        self
    }
}

struct SeenPost {
    #[allow(dead_code)]
    hash_key: Option<String>,
    authorization: Option<String>,
    body: Value,
    is_gzip: bool,
}

type Plan = Arc<dyn Fn(usize, &Value, bool) -> Reply + Send + Sync>;
type Seen = Arc<Mutex<Vec<SeenPost>>>;
type BeforeReply = Arc<
    dyn Fn(usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

/// Mock upstream recording every real POST (OPTIONS probes are not recorded).
async fn spawn_mock(plan: Plan) -> (String, Seen) {
    spawn_mock_full(plan, None).await
}

async fn spawn_mock_full(plan: Plan, before_reply: Option<BeforeReply>) -> (String, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(
            move |headers: axum::http::HeaderMap, bytes: axum::body::Bytes| {
                let plan = plan.clone();
                let captured = captured.clone();
                let before_reply = before_reply.clone();
                async move {
                    let is_gzip = headers
                        .get(header::CONTENT_ENCODING)
                        .and_then(|v| v.to_str().ok())
                        == Some("gzip");
                    let decoded: Vec<u8> = if is_gzip {
                        use std::io::Read;
                        let mut out = Vec::new();
                        if flate2::read::GzDecoder::new(bytes.as_ref())
                            .read_to_end(&mut out)
                            .is_err()
                        {
                            return Response::builder()
                                .status(StatusCode::BAD_REQUEST)
                                .body(Body::empty())
                                .unwrap();
                        }
                        out
                    } else {
                        bytes.to_vec()
                    };
                    let body: Value = serde_json::from_slice(&decoded).unwrap_or(Value::Null);
                    let attempt = {
                        let mut guard = captured.lock().unwrap();
                        let hash_key = headers
                            .get("x-hash-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let authorization = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        guard.push(SeenPost {
                            hash_key,
                            authorization,
                            body: body.clone(),
                            is_gzip,
                        });
                        guard.len()
                    };
                    if let Some(hook) = before_reply.as_ref() {
                        hook(attempt).await;
                    }
                    let reply = plan(attempt, &body, is_gzip);
                    let content_type = if reply.body.starts_with("event:") {
                        "text/event-stream"
                    } else {
                        "application/json"
                    };
                    let mut builder = Response::builder()
                        .status(reply.status)
                        .header(header::CONTENT_TYPE, content_type);
                    if let Some(ra) = reply.retry_after {
                        builder = builder.header("retry-after", ra);
                    }
                    builder.body(Body::from(reply.body)).unwrap()
                }
            },
        )
        .options(|| async {
            (
                [
                    (header::ALLOW, "POST, OPTIONS"),
                    (header::ACCEPT_ENCODING, "gzip"),
                ],
                StatusCode::OK,
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), seen)
}

fn text_sse(text: &str) -> String {
    [
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":PRIMARY_MODEL,"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]
    .into_iter()
    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
    .collect()
}

fn tpm_429() -> Reply {
    Reply::json(
        StatusCode::TOO_MANY_REQUESTS,
        json!({"error":{"type":"user_rate_limit","code":429,"message":"TPM limit exceeded"}}),
    )
}

fn provider_for(
    preset: ProviderPreset,
    id: &str,
    base_url: &str,
    model_id: &str,
) -> ProviderDefinition {
    let mut provider = preset.create(id, "test-upstream-key");
    provider.base_url = base_url.to_owned();
    provider.protocol = ProviderProtocol::AnthropicMessages;
    provider.api_path = "/v1/messages".to_owned();
    provider.anthropic_version = Some("2023-06-01".to_owned());
    provider.cached_models = vec![ProviderModel {
        id: model_id.to_owned(),
        max_output_tokens: Some(8192),
        ..ProviderModel::default()
    }];
    provider.selected_models = vec![model_id.to_owned()];
    provider.model_refresh = Some(ModelRefreshPolicy {
        enabled: false,
        interval_seconds: 3_600,
    });
    if provider.model_source == ProviderModelSource::BaiduOneApi {
        provider.quota_username = Some("test-quota-user".to_owned());
        provider.quota_url = None;
        provider.request_policy.baidu_auth_bridge = Some(BaiduAuthBridge::Disabled);
        provider.request_policy.session_affinity_header = Some("x-hash-key".to_owned());
    }
    provider
}

fn primary_route() -> FailoverRoute {
    FailoverRoute {
        id: None,
        source: format!("{PRIMARY_MODEL}-baidu-oneapi"),
        fallbacks: vec![format!("{BACKUP_MODEL}-backup")],
    }
}

async fn start_gateway(
    root: &Path,
    providers: Vec<ProviderDefinition>,
    failover_routes: Vec<FailoverRoute>,
    env: &[(&str, &str)],
) -> (common::Gateway, String) {
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers,
            failover_routes,
            gateway_api_key: Some(GATEWAY_KEY.to_owned()),
            official_selected_models: Some(Vec::new()),
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();
    let mut command = common::tokio_cli(root);
    command
        .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    for (name, value) in env {
        command.env(name, value);
    }
    let gateway = common::Gateway(command.spawn().unwrap());
    let runtime_path = root.join("runtime.json");
    let bind = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(raw) = fs::read(&runtime_path)
                && let Ok(runtime) = serde_json::from_slice::<Value>(&raw)
                && let Some(bind) = runtime["bind"].as_str()
            {
                break bind.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("gateway did not publish runtime metadata");
    (gateway, bind)
}

async fn send_turn(bind: &str, slug: &str, max_tokens: Option<u64>) -> (StatusCode, String) {
    send_turn_with(bind, slug, max_tokens, None, "say hi").await
}

async fn send_turn_with(
    bind: &str,
    slug: &str,
    max_tokens: Option<u64>,
    metadata: Option<Value>,
    input: &str,
) -> (StatusCode, String) {
    let mut payload = json!({
        "model": slug,
        "stream": true,
        "input": input
    });
    if let Some(max) = max_tokens {
        payload["max_output_tokens"] = json!(max);
    }
    if let Some(meta) = metadata {
        payload["metadata"] = meta;
    }
    let response = reqwest::Client::new()
        .post(format!("http://{bind}/v1/responses"))
        .bearer_auth(GATEWAY_KEY)
        .json(&payload)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    (status, body)
}

fn baidu_slug() -> String {
    format!("{PRIMARY_MODEL}-baidu-oneapi")
}

fn backup_slug() -> String {
    format!("{BACKUP_MODEL}-backup")
}

async fn start_dual_baidu_route(
    primary_up: &str,
    backup_up: &str,
) -> (tempfile::TempDir, common::Gateway, String) {
    let dir = tempfile::tempdir().unwrap();
    let providers = vec![
        provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            primary_up,
            PRIMARY_MODEL,
        ),
        provider_for(ProviderPreset::Custom, "backup", backup_up, BACKUP_MODEL),
    ];
    let (gw, bind) = start_gateway(dir.path(), providers, vec![primary_route()], &[]).await;
    (dir, gw, bind)
}

#[tokio::test]
async fn baidu_tpm_429_short_retry_succeeds() {
    let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| {
        if attempt == 1 {
            tpm_429()
        } else {
            Reply::sse(text_sse("ok"))
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let (status, body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("response.completed"), "{body}");
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn baidu_rate_limit_extra_attempts_capped_at_two() {
    let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| tpm_429())).await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let t0 = Instant::now();
    let (status, _body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert_eq!(
        seen.lock().unwrap().len(),
        3,
        "1 initial + at most 2 extra local attempts, then hand the original 429 to routing"
    );
}

#[tokio::test]
async fn non_baidu_never_retries_429_and_move_path_works() {
    for id in ["custom", "baidu-oneapi"] {
        let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| tpm_429())).await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(ProviderPreset::Custom, id, &upstream, PRIMARY_MODEL);
        let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let (status, _body) = send_turn(&bind, &format!("{PRIMARY_MODEL}-{id}"), Some(1024)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "non-baidu {id} must not retry"
        );
    }
}

#[tokio::test]
async fn failover_429_long_or_date_retry_after_goes_to_backup_without_sleep() {
    let future_http_date = {
        let dt = chrono::Utc::now() + chrono::Duration::hours(1);
        dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
    };
    for retry_after in ["60".to_owned(), future_http_date] {
        let ra = retry_after.clone();
        let (upstream, seen) =
            spawn_mock(Arc::new(move |_, _, _| tpm_429().with_retry_after(&ra))).await;
        let (backup_up, backup_seen) =
            spawn_mock(Arc::new(|_, _, _| Reply::sse(text_sse("from-backup")))).await;
        let (_dir, _gw, bind) = start_dual_baidu_route(&upstream, &backup_up).await;
        let t0 = Instant::now();
        let (status, body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("from-backup"), "{body}");
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "long/date Retry-After must NOT be replayed locally: {retry_after}"
        );
        assert!(!backup_seen.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn unparseable_retry_after_is_treated_as_unknown_and_not_retried() {
    let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| {
        tpm_429().with_retry_after("not-a-date-or-seconds")
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let (status, _body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "unparseable Retry-After must go to route policy, not default sleep"
    );
}

#[tokio::test]
async fn gateway_5xx_and_opaque_400_are_never_locally_replayed() {
    for code in [502, 503, 504, 529] {
        let (upstream, seen) = spawn_mock(Arc::new(move |_, _, _| {
            Reply::json(
                StatusCode::from_u16(code).unwrap(),
                json!({"error":{"message":"already accepted or upstream gateway error"}}),
            )
        }))
        .await;
        let (backup_up, _b_seen) =
            spawn_mock(Arc::new(|_, _, _| Reply::sse(text_sse("backup-ok")))).await;
        let (_dir, _gw, bind) = start_dual_baidu_route(&upstream, &backup_up).await;
        let (status, body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("backup-ok"), "{body}");
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "{code} must NOT be locally replayed even when route fails over"
        );
    }

    {
        let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| tpm_429())).await;
        let (backup_up, b_seen) = spawn_mock(Arc::new(|_, _, _| {
            Reply::json(
                StatusCode::BAD_GATEWAY,
                json!({"error":{"message":"backup bad gateway"}}),
            )
        }))
        .await;
        let (_dir, _gw, bind) = start_dual_baidu_route(&upstream, &backup_up).await;
        let t0 = Instant::now();
        let (status, _body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
        assert!(!status.is_success());
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert!(seen.lock().unwrap().len() <= 3);
        assert_eq!(b_seen.lock().unwrap().len(), 1);
    }

    {
        let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| {
            Reply::json(
                StatusCode::BAD_REQUEST,
                json!({"error":{"message":"Invalid request x-request-id: abc"}}),
            )
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let (status, _body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn deterministic_429_quota_context_and_budget_rejections_not_retried() {
    for body in [
        json!({"error":{"code":"insufficient_user_quota","type":"insufficient_quota","message":"quota exhausted"}}),
        json!({"error":{"code":"insufficient_balance","message":"balance low"}}),
        json!({"error":{"type":"context_length_exceeded","message":"TPM context too large"}}),
        json!({"error":{"type":"request_too_large","message":"request too large"}}),
        json!({"error":{"code":"budget_exhausted","message":"budget_exhausted"}}),
        // Regression for P2: bare TPM message text with a non-rate-limit type.
        json!({"error":{"type":"quota_error","message":"Insufficient balance for this TPM tier"}}),
        // Bare non-JSON TPM text is not structured positive rate-limit evidence.
        Value::String("TPM limit exceeded".to_owned()),
    ] {
        let payload = if let Value::String(text) = &body {
            Reply {
                status: StatusCode::TOO_MANY_REQUESTS,
                retry_after: None,
                body: text.clone(),
            }
        } else {
            Reply::json(StatusCode::TOO_MANY_REQUESTS, body.clone())
        };
        let (upstream, seen) = spawn_mock(Arc::new(move |_, _, _| Reply {
            status: payload.status,
            retry_after: None,
            body: payload.body.clone(),
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let (status, _b) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "deterministic / unstructured rejection must not retry: {body}"
        );
    }
}

#[tokio::test]
async fn baidu_422_uses_output_limit_correction_not_retry() {
    let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| {
        if attempt == 1 {
            Reply::json(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"error":{"message":"max_tokens exceeds limit 4096"}}),
            )
        } else {
            Reply::sse(text_sse("corrected"))
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let (status, body) = send_turn(&bind, &baidu_slug(), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].body["max_tokens"].as_u64(), Some(4096));
}

#[tokio::test]
async fn recovery_send_past_window_completes_then_routes_without_third_post() {
    // Recovery POST #2 starts inside the window, then headers take 2.2s (> 1.5s
    // window). It must NOT be cancelled mid-send (budget/IO consistency); once it
    // returns 429 past the window, no further local POST starts and routing fails over.
    let (upstream, seen) = spawn_mock_full(
        Arc::new(|_, _, _| tpm_429()),
        Some(Arc::new(|attempt| {
            Box::pin(async move {
                if attempt == 2 {
                    tokio::time::sleep(Duration::from_millis(2200)).await;
                }
            })
        })),
    )
    .await;
    let (backup_up, backup_seen) =
        spawn_mock(Arc::new(|_, _, _| Reply::sse(text_sse("fast-backup")))).await;
    let (_dir, _gw, bind) = start_dual_baidu_route(&upstream, &backup_up).await;
    let t0 = Instant::now();
    let (status, body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    let elapsed = t0.elapsed();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("fast-backup"), "{body}");
    assert!(
        elapsed >= Duration::from_millis(2100) && elapsed < Duration::from_secs(10),
        "in-flight recovery send must complete (not be cancelled at 1.5s) before routing: {elapsed:?}"
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "window exhausted after recovery POST #2: no 3rd local POST"
    );
    assert_eq!(backup_seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn recovery_slow_error_body_completes_without_replay_storm() {
    let slow_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let slow_clone = slow_seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/messages",
        post(move || {
            let count = slow_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            async move {
                if count == 1 {
                    let r = tpm_429();
                    return Response::builder()
                        .status(r.status)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r.body))
                        .unwrap();
                }
                let parts = ["{\"error\":", "\"message\":", "\"slow rate note\"}}"];
                let chunks = async_stream::stream! {
                    for part in parts {
                        tokio::time::sleep(Duration::from_millis(650)).await;
                        yield Ok::<_, Infallible>(part.as_bytes().to_vec());
                    }
                };
                Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from_stream(chunks))
                    .unwrap()
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (backup_up, b_seen) = spawn_mock(Arc::new(|_, _, _| {
        Reply::sse(text_sse("backup-after-slow-body"))
    }))
    .await;
    let primary_up = format!("http://{addr}");
    let (_dir, _gw, bind) = start_dual_baidu_route(&primary_up, &backup_up).await;
    let (status, body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("backup-after-slow-body"), "{body}");
    assert_eq!(slow_seen.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(b_seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn compression_415_recovery_shares_two_extra_real_posts() {
    // 100 KiB compressible input (> 64 KiB compression threshold).
    // Initial send negotiates gzip -> 415 -> raw(429) = 2 POSTs (normal initial behavior).
    // Recovery budget allows at most 2 additional real POSTs total, shared with 415 fallback:
    // recovery closure sends gzip(415) (POST #3, budget 2->1) then raw(429) fallback (POST #4, 1->0).
    // Budget is now exhausted, so no further local POST may start.
    let big_input = "a".repeat(100_000);
    let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, is_gzip| {
        if is_gzip {
            Reply::json(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                json!({"error":{"message":"gzip representation unsupported"}}),
            )
        } else {
            let _ = attempt;
            tpm_429()
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let (status, _body) = send_turn_with(&bind, &baidu_slug(), Some(1024), None, &big_input).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let calls = seen.lock().unwrap();
    assert_eq!(
        calls.len(),
        4,
        "2 POSTs from initial encoding negotiation + at most 2 real POSTs in recovery"
    );
    let gzip_flags: Vec<bool> = calls.iter().map(|c| c.is_gzip).collect();
    assert_eq!(
        gzip_flags,
        vec![true, false, true, false],
        "recovery's 2 real POSTs are gzip(415) then its shared raw(429) fallback"
    );
    for call in calls.iter() {
        assert!(
            serde_json::to_vec(&call.body).unwrap().len() > 64 * 1024,
            "sent payload must exceed the 64 KiB compression threshold"
        );
    }
}

#[tokio::test]
async fn compression_415_raw_success_does_not_trigger_recovery() {
    let big_input = "b".repeat(100_000);
    let (upstream, seen) = spawn_mock(Arc::new(|_, _, is_gzip| {
        if is_gzip {
            Reply::json(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                json!({"error":{"message":"gzip unsupported"}}),
            )
        } else {
            Reply::sse(text_sse("raw-ok"))
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let (status, body) = send_turn_with(&bind, &baidu_slug(), Some(1024), None, &big_input).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("response.completed"), "{body}");
    let calls = seen.lock().unwrap();
    assert_eq!(
        calls.len(),
        2,
        "415 encoding negotiation is not a 429 recovery"
    );
    assert!(calls[0].is_gzip && !calls[1].is_gzip);
}

#[tokio::test]
async fn successful_stream_body_is_not_cut_by_recovery_deadline() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c2 = count.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move || {
            let n = c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            async move {
                if n == 1 {
                    let r = tpm_429();
                    return Response::builder()
                        .status(r.status)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r.body))
                        .unwrap();
                }
                let frames = async_stream::stream! {
                    let head = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"Primary-Model\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n";
                    yield Ok::<_, Infallible>(head.as_bytes().to_vec());
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                    let mid = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"slow-part\"}}\n\n".to_owned();
                    yield Ok::<_, Infallible>(mid.into_bytes());
                    tokio::time::sleep(Duration::from_millis(1000)).await;
                    let tail = "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
                    yield Ok::<_, Infallible>(tail.as_bytes().to_vec());
                };
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(frames))
                    .unwrap()
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &format!("http://{addr}"),
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let (status, body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("slow-part"),
        "stream body missing delayed part: {body}"
    );
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn retry_deadline_window_blocks_exceeding_backoff() {
    let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| tpm_429().with_retry_after("1"))).await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let (status, _body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn cancelling_client_request_stops_further_retry_posts() {
    // Retry-After: 1 puts the retrier into a ~1s backoff sleep before POST #2.
    let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| tpm_429().with_retry_after("1"))).await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;

    let client = reqwest::Client::new();
    let url = format!("http://{bind}/v1/responses");
    let task = tokio::spawn(async move {
        let _ = client
            .post(url)
            .bearer_auth(GATEWAY_KEY)
            .json(&json!({"model":format!("{PRIMARY_MODEL}-baidu-oneapi"),"stream":true,"max_output_tokens":1024,"input":"hi"}))
            .send()
            .await;
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while seen.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Give the gateway time to read the 429 body and enter its backoff sleep.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(seen.lock().unwrap().len(), 1);
    task.abort();
    let _ = task.await;
    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "cancelled request must not issue its pending backoff POST after the 1s timer expires"
    );
}

#[tokio::test]
async fn client_metadata_preserved_verbatim_across_recovery_retry() {
    let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| {
        if attempt == 1 {
            tpm_429()
        } else {
            Reply::sse(text_sse("ok"))
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;

    let client = reqwest::Client::new();
    let client_meta = json!({"user_id": "client-owned-uid-123", "trace_tag": "keep-me"});
    let response = client
        .post(format!("http://{bind}/v1/messages"))
        .bearer_auth(GATEWAY_KEY)
        .json(&json!({
            "model": baidu_slug(),
            "max_tokens": 1024,
            "stream": true,
            "metadata": client_meta,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2, "1 initial + 1 recovery POST");
    for call in calls.iter() {
        assert_eq!(
            &call.body["metadata"], &client_meta,
            "client metadata must stay verbatim on every attempt"
        );
    }
}

async fn pair_device(root: &Path, gateway_base: &str, limits_json: &str) -> String {
    let issue = common::tokio_cli(root)
        .args([
            "--no-tui",
            "remote",
            "invite",
            "--url",
            gateway_base,
            "--name",
            "retry-test-device",
            "--limits-json",
            limits_json,
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        issue.status.success(),
        "invite failed: {}",
        String::from_utf8_lossy(&issue.stderr)
    );
    let invite: Value = serde_json::from_slice(&issue.stdout).unwrap();
    let ticket = invite["link"].as_str().unwrap().split_once('#').unwrap().1;
    let client = reqwest::Client::new();
    let device: Value = client
        .post(format!("{gateway_base}/mixin/v1/pair"))
        .bearer_auth(ticket)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    device["key"].as_str().unwrap().to_owned()
}

async fn send_device_turn(base: &str, key: &str) -> (StatusCode, String) {
    send_device_turn_input(base, key, "hi").await
}

async fn send_device_turn_input(base: &str, key: &str, input: &str) -> (StatusCode, String) {
    let response = reqwest::Client::new()
        .post(format!("{base}/mixin/v1/responses"))
        .bearer_auth(key)
        .json(&json!({
            "model": format!("{PRIMARY_MODEL}-baidu-oneapi"),
            "input": input,
            "max_output_tokens": 32,
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    (status, body)
}

async fn device_requests_used(base: &str, key: &str) -> u64 {
    let quotas: Value = reqwest::Client::new()
        .get(format!("{base}/mixin/v1/quotas"))
        .bearer_auth(key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    quotas
        .as_array()
        .into_iter()
        .flatten()
        .find(|q| {
            q["quota_id"].as_str() == Some("access_budget")
                && q["provider_id"].as_str() == Some("baidu-oneapi")
        })
        .and_then(|q| q["used"].as_u64())
        .unwrap_or_else(|| panic!("missing baidu access_budget used counter in {quotas}"))
}

#[tokio::test]
async fn local_send_budget_debits_match_real_post_count() {
    {
        let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| {
            if attempt == 1 {
                tpm_429()
            } else {
                Reply::sse(text_sse("ok"))
            }
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let base = format!("http://{bind}");
        let limits = json!({
            "models": [baidu_slug()],
            "budgets": [{"provider_id":"baidu-oneapi","source":"custom","percent":100,"total":5,"unit":"requests"}]
        })
        .to_string();
        let key = pair_device(dir.path(), &base, &limits).await;
        let (status, body) = send_device_turn(&base, &key).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(device_requests_used(&base, &key).await, 2);
    }

    {
        let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| Reply::sse(text_sse("ok")))).await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let base = format!("http://{bind}");
        let limits = json!({
            "models": [baidu_slug()],
            "budgets": [{"provider_id":"baidu-oneapi","source":"custom","percent":100,"total":1,"unit":"requests"}]
        })
        .to_string();
        let key = pair_device(dir.path(), &base, &limits).await;
        let (s1, b1) = send_device_turn(&base, &key).await;
        assert_eq!(s1, StatusCode::OK, "{b1}");
        let t0 = Instant::now();
        let (s2, b2) = send_device_turn(&base, &key).await;
        assert_eq!(s2, StatusCode::TOO_MANY_REQUESTS, "{b2}");
        assert!(b2.contains("budget_exhausted"), "{b2}");
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn provider_share_budget_exhaustion_follows_route_policy() {
    let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| tpm_429())).await;
    let (backup_up, _b_seen) =
        spawn_mock(Arc::new(|_, _, _| Reply::sse(text_sse("backup-served")))).await;
    let (dir, _gw, bind) = start_dual_baidu_route(&upstream, &backup_up).await;
    let base = format!("http://{bind}");
    let limits = json!({
        "models": [baidu_slug(), backup_slug()],
        "budgets": [{"provider_id":"baidu-oneapi","source":"custom","percent":100,"total":1,"unit":"requests"}]
    })
    .to_string();
    let key = pair_device(dir.path(), &base, &limits).await;

    let (status, body) = send_device_turn(&base, &key).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("backup-served"), "{body}");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "only 1 POST fits local budget on primary; local refusal issues no extra POST"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_debit_lock_wait_past_window_blocks_send_and_charge() {
    // Holding the ledger lock across the recovery window delays the recovery
    // request until after the deadline. The real-POST budget check runs BEFORE
    // charge_send, so once the lock releases the expired recovery POST must
    // NOT be sent and must NOT debit device quota; routing fails over to backup.
    let (post1_tx, post1_rx) = tokio::sync::oneshot::channel::<()>();
    let post1_tx = Arc::new(tokio::sync::Mutex::new(Some(post1_tx)));
    let (locked_tx, locked_rx) = tokio::sync::watch::channel(false);
    let hook: BeforeReply = Arc::new(move |attempt| {
        let post1_tx = post1_tx.clone();
        let mut locked_rx = locked_rx.clone();
        Box::pin(async move {
            if attempt == 1 {
                if let Some(tx) = post1_tx.lock().await.take() {
                    let _ = tx.send(());
                }
                let _ = locked_rx.wait_for(|locked| *locked).await;
            }
        })
    });
    let (upstream, seen) = spawn_mock_full(
        Arc::new(|attempt, _, _| {
            if attempt == 1 {
                tpm_429()
            } else {
                Reply::sse(text_sse("should-not-be-sent"))
            }
        }),
        Some(hook),
    )
    .await;
    let (backup_up, backup_seen) =
        spawn_mock(Arc::new(|_, _, _| Reply::sse(text_sse("backup-served")))).await;
    let (dir, _gw, bind) = start_dual_baidu_route(&upstream, &backup_up).await;
    let base = format!("http://{bind}");
    let limits = json!({
        "models": [baidu_slug(), backup_slug()],
        "budgets": [{"provider_id":"baidu-oneapi","source":"custom","percent":100,"total":20,"unit":"requests"}]
    })
    .to_string();
    let key = pair_device(dir.path(), &base, &limits).await;

    let device_task = {
        let base = base.clone();
        let key = key.clone();
        tokio::spawn(async move { send_device_turn(&base, &key).await })
    };

    tokio::time::timeout(Duration::from_secs(10), post1_rx)
        .await
        .expect("first POST did not reach mock")
        .unwrap();

    let lock_path = dir.path().join("config.json.lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock_file).unwrap();
    locked_tx.send(true).unwrap();

    tokio::time::sleep(Duration::from_millis(2200)).await;
    fs2::FileExt::unlock(&lock_file).unwrap();
    drop(lock_file);

    let (status, body) = tokio::time::timeout(Duration::from_secs(15), device_task)
        .await
        .expect("device turn hung after lock release")
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("backup-served"), "{body}");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "expired recovery POST must not be dispatched after lock release"
    );
    assert_eq!(backup_seen.lock().unwrap().len(), 1);
    assert_eq!(
        device_requests_used(&base, &key).await,
        1,
        "only the 1 real POST sent on primary may be debited"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_cancel_during_debit_lock_wait_releases_without_debit() {
    // Maintainer acceptance case: cancel while the recovery attempt is waiting
    // on the quota lock, then release the lock. There must be no late debit and
    // no late upstream POST once the lock is released.
    let (post1_tx, post1_rx) = tokio::sync::oneshot::channel::<()>();
    let post1_tx = Arc::new(tokio::sync::Mutex::new(Some(post1_tx)));
    let (locked_tx, locked_rx) = tokio::sync::watch::channel(false);
    let hook: BeforeReply = Arc::new(move |attempt| {
        let post1_tx = post1_tx.clone();
        let mut locked_rx = locked_rx.clone();
        Box::pin(async move {
            if attempt == 1 {
                if let Some(tx) = post1_tx.lock().await.take() {
                    let _ = tx.send(());
                }
                let _ = locked_rx.wait_for(|locked| *locked).await;
            }
        })
    });
    let (upstream, seen) = spawn_mock_full(Arc::new(|_, _, _| tpm_429()), Some(hook)).await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let base = format!("http://{bind}");
    let limits = json!({
        "models": [baidu_slug()],
        "budgets": [{"provider_id":"baidu-oneapi","source":"custom","percent":100,"total":20,"unit":"requests"}]
    })
    .to_string();
    let key = pair_device(dir.path(), &base, &limits).await;

    let device_task = {
        let base = base.clone();
        let key = key.clone();
        tokio::spawn(async move { send_device_turn(&base, &key).await })
    };
    tokio::time::timeout(Duration::from_secs(10), post1_rx)
        .await
        .unwrap()
        .unwrap();

    let lock_path = dir.path().join("config.json.lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock_file).unwrap();
    locked_tx.send(true).unwrap();

    // Give the gateway time to receive 429, sleep 50ms backoff, and enter charge_send's lock wait.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(seen.lock().unwrap().len(), 1);
    // Cancel the caller while its recovery send is blocked on the ledger lock.
    device_task.abort();
    let _ = device_task.await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    fs2::FileExt::unlock(&lock_file).unwrap();
    drop(lock_file);
    tokio::time::sleep(Duration::from_millis(400)).await;

    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "cancelled recovery must not emit a POST after lock release"
    );
    assert_eq!(
        device_requests_used(&base, &key).await,
        1,
        "no unsent request may be debited after lock release"
    );
}

#[cfg(unix)]
fn carrier_runs(log: &Path) -> usize {
    fs::read_to_string(log).map_or(0, |text| text.lines().filter(|l| !l.is_empty()).count())
}

#[cfg(unix)]
async fn initial_ducx_mints_done(log: &Path) -> usize {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let runs = carrier_runs(log);
            if runs >= 1 {
                break runs;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("initial DUCX warmup did not mint headers")
}

#[cfg(unix)]
fn ducx_test_provider(root: &Path, upstream: &str) -> ProviderDefinition {
    let counter = root.join("token-counter");
    let body = format!(
        "n=$(cat '{c}' 2>/dev/null || echo 0)\nn=$((n + 1))\necho \"$n\" > '{c}'\nprintf 'CODEX_MIXIN_DUCX_AUTH_V1={{\"version\":1,\"model_token\":\"token-%s\",\"custom_header\":\"custom-%s\"}}\\n' \"$n\" \"$n\"\n",
        c = counter.display()
    );
    let (executable, _log) = ducx::install_ducx(root, &body);
    let mut provider = ducx::ducx_provider(&executable, upstream);
    provider.protocol = ProviderProtocol::AnthropicMessages;
    provider.api_path = "/v1/messages".to_owned();
    provider.anthropic_version = Some("2023-06-01".to_owned());
    provider.cached_models = vec![ProviderModel {
        id: PRIMARY_MODEL.to_owned(),
        max_output_tokens: Some(8192),
        ..ProviderModel::default()
    }];
    provider.selected_models = vec![PRIMARY_MODEL.to_owned()];
    provider.model_refresh = Some(ModelRefreshPolicy {
        enabled: false,
        interval_seconds: 3_600,
    });
    provider.request_policy.baidu_code_report = false;
    provider
}

#[cfg(unix)]
async fn start_ducx_gateway(root: &Path, upstream: &str) -> (common::Gateway, String) {
    let provider = ducx_test_provider(root, upstream);
    start_gateway(root, vec![provider], vec![], &[]).await
}

#[cfg(unix)]
#[tokio::test]
async fn managed_auth_initial_401_refreshes_ducx_then_succeeds() {
    let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| {
        if attempt == 1 {
            Reply::json(
                StatusCode::UNAUTHORIZED,
                json!({"error":{"type":"authentication_error","message":"expired token"}}),
            )
        } else {
            Reply::sse(text_sse("initial-401-refreshed"))
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let (_gw, bind) = start_ducx_gateway(dir.path(), &upstream).await;
    let ducx_log = dir.path().join("ducx-runs.log");
    let runs_before = initial_ducx_mints_done(&ducx_log).await;

    let (status, body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("initial-401-refreshed"), "{body}");
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].authorization.as_deref(), Some("Bearer token-1"));
    assert_eq!(calls[1].authorization.as_deref(), Some("Bearer token-2"));
    assert_eq!(
        carrier_runs(&ducx_log) - runs_before,
        1,
        "exactly one DUCX carrier remint after 401, no retrier-driven extra remints"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn managed_auth_recovery_401_refreshes_ducx_then_succeeds() {
    // POST #1 (token-1) -> 429 triggers local recovery. Recovery send's POST #2
    // (cached token-1) -> 401 triggers the native auth bridge refresh inside
    // send_anthropic_request, reminting token-2 and completing POST #3 -> 200.
    // The retrier sees one in-flight send complete with Ok and never replays.
    let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| match attempt {
        1 => tpm_429(),
        2 => Reply::json(
            StatusCode::UNAUTHORIZED,
            json!({"error":{"type":"authentication_error","message":"expired token"}}),
        ),
        _ => Reply::sse(text_sse("recovery-401-refreshed")),
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let (_gw, bind) = start_ducx_gateway(dir.path(), &upstream).await;
    let ducx_log = dir.path().join("ducx-runs.log");
    let runs_before = initial_ducx_mints_done(&ducx_log).await;

    let (status, body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("recovery-401-refreshed"), "{body}");
    let calls = seen.lock().unwrap();
    assert_eq!(
        calls.len(),
        3,
        "initial 429 + recovery 401 + refreshed POST 200"
    );
    assert_eq!(calls[0].authorization.as_deref(), Some("Bearer token-1"));
    assert_eq!(calls[1].authorization.as_deref(), Some("Bearer token-1"));
    assert_eq!(calls[2].authorization.as_deref(), Some("Bearer token-2"));
    assert_eq!(carrier_runs(&ducx_log) - runs_before, 1);
}

#[cfg(unix)]
#[tokio::test]
async fn managed_auth_persistent_401_stops_after_one_refresh_not_retried() {
    // Initial POST (token-1) gets 401 -> native refresh mints token-2 -> still 401.
    // A 401 must never be classified as a local rate-limit retry.
    let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| {
        Reply::json(
            StatusCode::UNAUTHORIZED,
            json!({"error":{"type":"authentication_error","message":"bad credentials"}}),
        )
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let (_gw, bind) = start_ducx_gateway(dir.path(), &upstream).await;
    let ducx_log = dir.path().join("ducx-runs.log");
    let runs_before = initial_ducx_mints_done(&ducx_log).await;

    let (status, _body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let calls = seen.lock().unwrap();
    assert_eq!(
        calls.len(),
        2,
        "one 401 plus its native refresh, never 429-retried"
    );
    assert_eq!(calls[0].authorization.as_deref(), Some("Bearer token-1"));
    assert_eq!(calls[1].authorization.as_deref(), Some("Bearer token-2"));
    assert_eq!(carrier_runs(&ducx_log) - runs_before, 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_401_and_415_share_real_post_budget_with_matching_used() {
    // Maintainer acceptance: 401 auth-refresh resends and 415 raw fallbacks all
    // draw from ONE recovery budget of at most 2 real POSTs, counted at the same
    // point as charge_send. Device `used` must equal real upstream POST count.
    let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| match attempt {
        1 => Reply::json(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!({"error":{"message":"gzip unsupported"}}),
        ),
        2 => tpm_429(),
        3 => Reply::json(
            StatusCode::UNAUTHORIZED,
            json!({"error":{"type":"authentication_error","message":"expired token"}}),
        ),
        // POST #4 is the 401-refreshed resend. It returns 415 to trigger a raw
        // fallback POST #5, which must be blocked by the exhausted POST budget.
        4 => Reply::json(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!({"error":{"message":"gzip unsupported again"}}),
        ),
        _ => Reply::sse(text_sse("must-not-be-sent-beyond-budget")),
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let provider = ducx_test_provider(dir.path(), &upstream);
    let (_gw, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let base = format!("http://{bind}");
    let limits = json!({
        "models": [baidu_slug()],
        "budgets": [{"provider_id":"baidu-oneapi","source":"custom","percent":100,"total":30,"unit":"requests"}]
    })
    .to_string();
    let key = pair_device(dir.path(), &base, &limits).await;

    let big_input = "c".repeat(100_000);
    let (status, _body) = send_device_turn_input(&base, &key, &big_input).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{_body}");

    {
        let calls = seen.lock().unwrap();
        assert_eq!(
            calls.len(),
            4,
            "initial [gzip 415, raw 429] (2 POSTs) + recovery [gzip 401, refreshed gzip 415] (2 POSTs); \
             415 raw fallback #5 must be blocked by the 2-extra-POST budget"
        );
        let gzip_flags: Vec<bool> = calls.iter().map(|c| c.is_gzip).collect();
        assert_eq!(gzip_flags, vec![true, false, true, true]);
    }

    assert_eq!(
        device_requests_used(&base, &key).await,
        4,
        "device requests meter must equal actual real POSTs sent to upstream (1:1), \
         with zero debit for budget-blocked POSTs"
    );
}

#[tokio::test]
async fn hosted_search_second_call_retries_without_replaying_first_generation() {
    fn client_tool_use_sse() -> String {
        [
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":PRIMARY_MODEL,"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"web_search","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
            json!({"type":"message_stop"}),
        ]
        .into_iter()
        .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
        .collect()
    }

    let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| match attempt {
        1 => Reply::sse(client_tool_use_sse()),
        2 => tpm_429(),
        _ => Reply::sse(text_sse("hosted-search-final-answer")),
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;

    let client = reqwest::Client::new();
    let response = client
        .post(format!("http://{bind}/v1/messages"))
        .bearer_auth(GATEWAY_KEY)
        .json(&json!({
            "model": baidu_slug(),
            "max_tokens": 1024,
            "stream": true,
            "messages": [{"role": "user", "content": "search latest news"}],
            "tools": [{"type": "web_search_20250305", "name": "web_search"}]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("hosted-search-final-answer"), "{body}");

    let calls = seen.lock().unwrap();
    assert_eq!(
        calls.len(),
        3,
        "first client-style generation (1 POST, never replayed) + second forced hosted search (1 initial 429 + 1 recovery 200)"
    );
    assert_ne!(
        calls[0].body["tool_choice"],
        json!({"type":"tool","name":"web_search"}),
        "first generation must not force hosted tool_choice"
    );
    assert_eq!(
        calls[1].body["tool_choice"],
        json!({"type":"tool","name":"web_search"})
    );
    assert_eq!(
        calls[2].body["tool_choice"],
        json!({"type":"tool","name":"web_search"}),
        "recovery retries only the second forced search operation"
    );
}

#[tokio::test]
async fn started_success_stream_is_never_replayed() {
    // 200 response headers arrive immediately; SSE body breaks mid-stream after
    // emitting a partial frame. Once a stream is accepted it must never be replayed.
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c2 = count.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/messages",
        post(move || {
            c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                let (tx, body) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(2);
                tokio::spawn(async move {
                    let head = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"Primary-Model\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n";
                    let _ = tx.send(Ok(axum::body::Bytes::from(head))).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    // Dropping tx closes the SSE stream early without message_stop.
                    drop(tx);
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(futures_util::stream::unfold(body, |mut rx| async move {
                        rx.recv().await.map(|item| (item, rx))
                    })))
                    .unwrap()
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &format!("http://{addr}"),
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;

    let client = reqwest::Client::new();
    let response = client
        .post(format!("http://{bind}/v1/messages"))
        .bearer_auth(GATEWAY_KEY)
        .json(&json!({
            "model": baidu_slug(),
            "max_tokens": 1024,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        count.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "an accepted/started stream must be sent as exactly 1 POST and never replayed"
    );
}

#[tokio::test]
async fn baidu_native_tool_image_413_fallback_compresses_and_succeeds() {
    use base64::Engine as _;

    // 128x96 high-entropy PNG so lossy fallback compression saves bytes.
    let mut img = image::RgbImage::new(128, 96);
    let mut seed = 0x1234_5678u32;
    for px in img.pixels_mut() {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *px = image::Rgb([(seed >> 16) as u8, (seed >> 8) as u8, seed as u8]);
    }
    let mut png_buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut png_buf, image::ImageFormat::Png)
        .unwrap();
    let orig_b64 = base64::engine::general_purpose::STANDARD.encode(png_buf.into_inner());

    let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| {
        if attempt == 1 {
            Reply::json(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"error":{"message":"request body too large"}}),
            )
        } else {
            Reply::sse(text_sse("image-compressed-ok"))
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{bind}/v1/messages"))
        .bearer_auth(GATEWAY_KEY)
        .json(&json!({
            "model": baidu_slug(),
            "max_tokens": 1024,
            "stream": true,
            "messages": [{"role":"user","content":[
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":orig_b64}},
                {"type":"text","text":"describe this image"}
            ]}],
            "tools": [{"type":"web_fetch_20250910","name":"web_fetch"}]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("image-compressed-ok"), "{body}");
    assert!(body.contains("message_stop"), "{body}");

    let calls = seen.lock().unwrap();
    assert_eq!(
        calls.len(),
        2,
        "initial 413 plus exactly 1 image-compressed retry POST, just like main"
    );
    let image_b64 = |v: &Value| -> String {
        v["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .find(|b| b["type"] == "image")
            .and_then(|b| b["source"]["data"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let b1 = image_b64(&calls[0].body);
    let b2 = image_b64(&calls[1].body);
    assert!(
        !b1.is_empty() && !b2.is_empty(),
        "both POSTs must carry the image"
    );
    assert!(
        b2.len() < b1.len(),
        "fallback image base64 should shrink (initial {}, retry {})",
        b1.len(),
        b2.len()
    );
    assert!(
        calls[1].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "web_fetch"),
        "native web_fetch tool must stay present after 413 fallback"
    );
}

#[tokio::test]
async fn recovery_device_budget_exhaustion_reports_local_budget_error() {
    // Device has quota for 1 request; first POST gets upstream user_rate_limit.
    // Before the recovery POST, charge_send finds the local device budget used up.
    // The client/route must see local budget_exhausted (not upstream user_rate_limit).
    let (upstream, seen) = spawn_mock(Arc::new(|_, _, _| tpm_429())).await;
    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &upstream,
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let base = format!("http://{bind}");
    let limits = json!({
        "models": [baidu_slug()],
        "budgets": [{"provider_id":"baidu-oneapi","source":"custom","percent":100,"total":1,"unit":"requests"}]
    })
    .to_string();
    let key = pair_device(dir.path(), &base, &limits).await;

    let (status, body) = send_device_turn(&base, &key).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(body.contains("budget_exhausted"), "{body}");
    assert!(
        !body.contains("user_rate_limit"),
        "local budget exhaustion must not be mislabeled as upstream user_rate_limit: {body}"
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "recovery POST blocked before sending"
    );
    assert_eq!(device_requests_used(&base, &key).await, 1);
}

#[tokio::test]
async fn empty_or_invalid_retry_after_not_retried_only_missing_uses_backoff() {
    for (retry_after, expected_posts) in [
        (Some(""), 1usize),
        (Some("invalid"), 1usize),
        (None, 3usize),
    ] {
        let (upstream, seen) = spawn_mock(Arc::new(move |_, _, _| {
            let mut r = tpm_429();
            r.retry_after = retry_after.map(str::to_owned);
            r
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let (status, _body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            seen.lock().unwrap().len(),
            expected_posts,
            "Retry-After {:?} must yield {expected_posts} POSTs (1 if header present-but-invalid, 3 if absent)",
            retry_after
        );
    }
}

fn small_image_png_b64() -> String {
    use base64::Engine as _;
    let mut img = image::RgbImage::new(128, 96);
    let mut seed = 0x1234_5678u32;
    for px in img.pixels_mut() {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *px = image::Rgb([(seed >> 16) as u8, (seed >> 8) as u8, seed as u8]);
    }
    let mut buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut buf, image::ImageFormat::Png)
        .unwrap();
    base64::engine::general_purpose::STANDARD.encode(buf.into_inner())
}

async fn send_image_web_fetch_turn(
    bind: &str,
    slug: &str,
    image_b64: &str,
) -> (StatusCode, String) {
    let response = reqwest::Client::new()
        .post(format!("http://{bind}/v1/messages"))
        .bearer_auth(GATEWAY_KEY)
        .json(&json!({
            "model": slug,
            "max_tokens": 1024,
            "stream": true,
            "messages": [{"role":"user","content":[
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":image_b64}},
                {"type":"text","text":"describe"}
            ]}],
            "tools": [{"type":"web_fetch_20250910","name":"web_fetch"}]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    (status, body)
}

fn payload_too_large_413() -> Reply {
    Reply::json(
        StatusCode::PAYLOAD_TOO_LARGE,
        json!({"error":{"message":"request body too large"}}),
    )
}

#[tokio::test]
async fn recovery_budget_survives_429_and_413_interleavings() {
    let b64 = small_image_png_b64();

    // Case 1: 429 -> 413 -> 429 -> ... (5th is 200). Once in 429 recovery (budget 2),
    // the 413 image fallback shares the remaining allowance and never starts a new one.
    // Sequence of real POSTs sent: POST#1 (429, initial), POST#2 (413, recovery slot 1),
    // POST#3 (compressed fallback, recovery slot 2 -> receives 3rd planned reply 429).
    // Slots exhausted -> stop. Total POSTs = 3, NOT 5.
    {
        let replies = [
            tpm_429(),
            payload_too_large_413(),
            tpm_429(),
            tpm_429(),
            Reply::sse(text_sse("unreached-200")),
        ];
        let (upstream, seen) = spawn_mock(Arc::new(move |attempt, _, _| {
            replies[attempt.saturating_sub(1).min(replies.len() - 1)].clone()
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gw, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let (status, _body) = send_image_web_fetch_turn(&bind, &baidu_slug(), &b64).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{_body}");
        assert_eq!(
            seen.lock().unwrap().len(),
            3,
            "1 initial 429 + at most 2 real POSTs in the SAME recovery budget (must not reset on 413)"
        );
    }

    // Case 2: 429 -> 429 -> 413 -> 200. The 2 recovery slots are already spent on
    // POST#2 and POST#3 (which returns 413). Outer 413 image fallback must NOT
    // issue POST#4 even though a fresh logical send would otherwise be allowed.
    {
        let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| match attempt {
            1 | 2 => tpm_429(),
            3 => payload_too_large_413(),
            _ => Reply::sse(text_sse("must-not-send-4th")),
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gw, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let (status, _body) = send_image_web_fetch_turn(&bind, &baidu_slug(), &b64).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{_body}");
        assert_eq!(
            seen.lock().unwrap().len(),
            3,
            "recovery budget already used 2 extra POSTs; 413 fallback cannot issue POST#4"
        );
    }

    // Case 3: 429 -> slow 413 (1.7s) -> 200. Recovery POST#2 started inside the
    // 1.5s window but its 413 arrives after the window deadline. The outer 413
    // image fallback must NOT issue POST#3 past the original deadline.
    {
        let (upstream, seen) = spawn_mock_full(
            Arc::new(|attempt, _, _| match attempt {
                1 => tpm_429(),
                2 => payload_too_large_413(),
                _ => Reply::sse(text_sse("must-not-send-past-window")),
            }),
            Some(Arc::new(|attempt| {
                Box::pin(async move {
                    if attempt == 2 {
                        tokio::time::sleep(Duration::from_millis(1700)).await;
                    }
                })
            })),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gw, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let t0 = Instant::now();
        let (status, _body) = send_image_web_fetch_turn(&bind, &baidu_slug(), &b64).await;
        assert!(t0.elapsed() >= Duration::from_millis(1700));
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{_body}");
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "original 1.5s window expired during slow 413: no 3rd recovery/fallback POST may start"
        );
    }

    // Case 4 (preserved baseline): initial request gets 413 BEFORE any 429
    // recovery started -> original image compression fallback behavior is kept.
    // 413 -> (compressed) 429 -> 200: initial 413, compressed send gets 429,
    // which now opens its own 2-POST recovery budget and succeeds on POST#3.
    {
        let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| match attempt {
            1 => payload_too_large_413(),
            2 => tpm_429(),
            _ => Reply::sse(text_sse("ok-after-413-compress")),
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gw, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let (status, body) = send_image_web_fetch_turn(&bind, &baidu_slug(), &b64).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("ok-after-413-compress"), "{body}");
        assert_eq!(
            seen.lock().unwrap().len(),
            3,
            "initial 413 (before any 429 budget) keeps normal compression fallback behavior"
        );
    }
}

#[tokio::test]
async fn undecodable_retry_after_header_is_invalid_not_missing() {
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c2 = count.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/messages",
        post(move || {
            c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                let raw = axum::http::HeaderValue::from_bytes(&[0xff]).unwrap();
                Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::RETRY_AFTER, raw)
                    .body(Body::from(
                        json!({"error":{"type":"user_rate_limit","message":"TPM limit"}})
                            .to_string(),
                    ))
                    .unwrap()
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let provider = provider_for(
        ProviderPreset::BaiduOneApi,
        "baidu-oneapi",
        &format!("http://{addr}"),
        PRIMARY_MODEL,
    );
    let (_gateway, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
    let (status, _body) = send_turn(&bind, &baidu_slug(), Some(1024)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        count.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "present but non-decodable Retry-After (0xff) is Invalid: exactly 1 POST, not 3"
    );
}

fn client_style_search_sse() -> String {
    [
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":PRIMARY_MODEL,"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"web_search","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ]
    .into_iter()
    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
    .collect()
}

async fn send_image_fetch_search_turn(
    bind: &str,
    slug: &str,
    image_b64: &str,
) -> (StatusCode, String) {
    let response = reqwest::Client::new()
        .post(format!("http://{bind}/v1/messages"))
        .bearer_auth(GATEWAY_KEY)
        .json(&json!({
            "model": slug,
            "max_tokens": 1024,
            "stream": true,
            "messages": [{"role":"user","content":[
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":image_b64}},
                {"type":"text","text":"find info about this"}
            ]}],
            "tools": [
                {"type":"web_fetch_20250910","name":"web_fetch"},
                {"type":"web_search_20250305","name":"web_search"}
            ]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    (status, body)
}

#[tokio::test]
async fn hosted_search_second_op_413_inherits_second_op_budget_not_first() {
    let b64 = small_image_png_b64();

    // Direction 1: S / 429->413->429->429->200.
    // Operation 1 gets S (200, 1 POST). Operation 2 gets at most 1 initial + 2 recovery = 3 POSTs,
    // total at most 4 POSTs (NOT 6): POST#2 (429) opens its own B2, POST#3 (413) uses recovery slot 1,
    // outer 413 fallback POST#4 draws the LAST slot of B2 and gets 429; POST#5 is never sent.
    {
        let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| match attempt {
            1 => Reply::sse(client_style_search_sse()),
            2 => tpm_429(),
            3 => payload_too_large_413(),
            4 => tpm_429(),
            _ => Reply::sse(text_sse("must-not-reach-post-5")),
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gw, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let (status, _body) = send_image_fetch_search_turn(&bind, &baidu_slug(), &b64).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{_body}");
        let calls = seen.lock().unwrap();
        assert_eq!(
            calls.len(),
            4,
            "op1 = 1 POST (S), op2 = at most 3 POSTs (1 initial + 2 recovery); outer 413 fallback \
             must inherit op2's budget, never op1's fresh budget"
        );
        assert_ne!(
            calls[0].body["tool_choice"],
            json!({"type":"tool","name":"web_search"})
        );
        for c in &calls[1..] {
            assert_eq!(
                c.body["tool_choice"],
                json!({"type":"tool","name":"web_search"}),
                "all op2 attempts keep forced web_search tool_choice"
            );
        }
    }

    // Direction 2: 429->429->S / 413->200.
    // Op1 spends its own 2 recovery slots (POST#1 429, POST#2 429, POST#3 S=200).
    // Switching to op2 resets the shared session budget, so op2's initial 413 is treated as an
    // INDEPENDENT initial 413 (not blocked by op1's exhausted budget) and its compressed POST succeeds.
    {
        let (upstream, seen) = spawn_mock(Arc::new(|attempt, _, _| match attempt {
            1 | 2 => tpm_429(),
            3 => Reply::sse(client_style_search_sse()),
            4 => payload_too_large_413(),
            _ => Reply::sse(text_sse("second-op-compressed-ok")),
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_for(
            ProviderPreset::BaiduOneApi,
            "baidu-oneapi",
            &upstream,
            PRIMARY_MODEL,
        );
        let (_gw, bind) = start_gateway(dir.path(), vec![provider], vec![], &[]).await;
        let (status, body) = send_image_fetch_search_turn(&bind, &baidu_slug(), &b64).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("second-op-compressed-ok"), "{body}");
        assert!(body.contains("message_stop"), "{body}");
        let calls = seen.lock().unwrap();
        assert_eq!(
            calls.len(),
            5,
            "op1 = 3 POSTs (429,429,S), op2 = initial 413 + compressed 200 (2 POSTs); \
             op1's spent budget must not block op2's independent 413 compression"
        );
        assert_eq!(
            calls[3].body["tool_choice"],
            json!({"type":"tool","name":"web_search"})
        );
        assert_eq!(
            calls[4].body["tool_choice"],
            json!({"type":"tool","name":"web_search"})
        );
        let b1 = calls[3].body["messages"][0]["content"][0]["source"]["data"]
            .as_str()
            .unwrap_or("")
            .len();
        let b2 = calls[4].body["messages"][0]["content"][0]["source"]["data"]
            .as_str()
            .unwrap_or("")
            .len();
        assert!(
            b1 > 0 && b2 < b1,
            "op2's compressed image should shrink ({b1} -> {b2})"
        );
    }
}
