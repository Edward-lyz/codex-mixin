//! A TLS-terminating proxy in front of the upstreams breaks model discovery,
//! speed tests and gateway output with an untrusted-certificate error that
//! names neither the proxy nor a way out. Every surface that reports the
//! failure must name the proxy instead.

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::routing::get;
use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{ProviderModel, ProviderModelSource, ProviderPreset, ProviderProtocol};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

const PROVIDER_ID: &str = "intercepted";
const MODEL_ID: &str = "intercepted-model";
const GATEWAY_KEY: &str = "gateway-key";
const PROXY_HINT: &str = "TLS-terminating proxy";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Discovery through a proxy that re-signs upstream certificates fails, and
/// the failure is reported with the proxy on every surface: the structured
/// error envelope, the human error line, `interface --json` and `doctor`.
#[tokio::test(flavor = "multi_thread")]
async fn intercepted_discovery_names_the_proxy_on_every_surface() {
    let upstream = spawn_untrusted_upstream().await;
    let (proxy, tunnels) = spawn_connect_proxy().await;
    let proxy_url = format!("http://{proxy}");
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(root, &config(format!("https://{upstream}"), None));

    let discover = run_cli(
        root,
        Some(&proxy_url),
        &[
            "--no-tui",
            "--json-errors",
            "providers",
            "discover",
            PROVIDER_ID,
        ],
    )
    .await;
    assert!(
        !discover.status.success(),
        "{}",
        String::from_utf8_lossy(&discover.stdout)
    );
    let envelope: Value = serde_json::from_str(last_line(&discover.stderr)).unwrap();
    assert_eq!(envelope["protocol_version"], 1);
    assert!(
        envelope["error"]["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains(PROXY_HINT)),
        "{envelope}"
    );
    assert!(
        tunnels.load(Ordering::SeqCst) >= 1,
        "the upstream was reached without the proxy"
    );

    let human = run_cli(
        root,
        Some(&proxy_url),
        &["--no-tui", "providers", "discover", PROVIDER_ID],
    )
    .await;
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(stderr.contains("hint: "), "{stderr}");
    assert!(stderr.contains(PROXY_HINT), "{stderr}");

    let interface = run_cli(root, Some(&proxy_url), &["--no-tui", "interface", "--json"]).await;
    let interface: Value = serde_json::from_slice(&interface.stdout).unwrap();
    assert_eq!(interface["proxy"]["in_effect"], true, "{interface}");
    assert_eq!(interface["proxy"]["source"], "environment", "{interface}");
    let targets = interface["proxy"]["targets"].as_array().unwrap();
    assert!(
        targets
            .iter()
            .any(|target| target["host"] == "127.0.0.1" && target["proxy"] == proxy_url.as_str()),
        "{interface}"
    );

    let doctor = run_cli(
        root,
        Some(&proxy_url),
        &["--no-tui", "doctor", "--quick", "--json"],
    )
    .await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let check = check(&report, "upstream_tls_trust");
    assert_eq!(check["status"], "warning", "{report}");
    assert!(
        check["fix_hint"]
            .as_str()
            .is_some_and(|hint| hint.contains(PROXY_HINT)),
        "{report}"
    );
}

/// The same provider reached directly stays quiet: no proxy in effect, no
/// hint, and `doctor` reports the upstream TLS trust as healthy.
#[tokio::test(flavor = "multi_thread")]
async fn a_direct_upstream_reports_no_proxy_and_no_hint() {
    let upstream = spawn_models_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(root, &config(format!("http://{upstream}"), None));

    let discover = run_cli(
        root,
        None,
        &["--no-tui", "providers", "discover", PROVIDER_ID],
    )
    .await;
    assert!(
        discover.status.success(),
        "{}",
        String::from_utf8_lossy(&discover.stderr)
    );
    let stderr = String::from_utf8_lossy(&discover.stderr);
    assert!(!stderr.contains("hint: "), "{stderr}");

    let interface = run_cli(root, None, &["--no-tui", "interface", "--json"]).await;
    let interface: Value = serde_json::from_slice(&interface.stdout).unwrap();
    assert_eq!(interface["proxy"]["in_effect"], false, "{interface}");

    let doctor = run_cli(root, None, &["--no-tui", "doctor", "--quick", "--json"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(
        check(&report, "upstream_tls_trust")["status"],
        "ok",
        "{report}"
    );
}

/// Output through the gateway fails the same way, and the run log records the
/// rejected certificate so `doctor` reports it as an error rather than a
/// warning about a proxy that might be in the path.
#[tokio::test(flavor = "multi_thread")]
async fn intercepted_gateway_output_is_diagnosed_from_the_run_log() {
    let upstream = spawn_untrusted_upstream().await;
    let (proxy, _tunnels) = spawn_connect_proxy().await;
    let proxy_url = format!("http://{proxy}");
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_config(
        root,
        &config(format!("https://{upstream}"), Some(GATEWAY_KEY.to_owned())),
    );

    let mut command = common::tokio_cli(root);
    command
        .args(["start", "--bind", "127.0.0.1:0", "--log-file"])
        .arg(root.join("gateway.log"))
        .env("HTTPS_PROXY", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let gateway = common::Gateway(command.spawn().unwrap());
    let bind = wait_for_bind(&root.join("runtime.json")).await;
    // The gateway routes on the catalog slug, not the upstream model id.
    let model = format!("{MODEL_ID}-{PROVIDER_ID}");
    let response = reqwest::Client::new()
        .post(format!("http://{bind}/v1/chat/completions"))
        .bearer_auth(GATEWAY_KEY)
        .json(&json!({
            "model": model,
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false,
        }))
        .send()
        .await
        .unwrap();
    assert!(
        !response.status().is_success(),
        "the intercepted upstream answered {}",
        response.status()
    );
    wait_for_log(
        &root.join("gateway.log"),
        "upstream certificate is not trusted",
    )
    .await;
    // `start` writes daemon metadata only when it daemonizes. Record the
    // foreground gateway so doctor reads the --log-file it was given rather
    // than the default path.
    std::fs::write(
        root.join("daemon.json"),
        serde_json::to_vec(&json!({
            "pid": gateway.0.id().unwrap_or_default(),
            "bind": bind.to_string(),
            "started_at": 1,
            "log_file": root.join("gateway.log"),
        }))
        .unwrap(),
    )
    .unwrap();
    drop(gateway);

    let doctor = run_cli(
        root,
        Some(&proxy_url),
        &["--no-tui", "doctor", "--quick", "--json"],
    )
    .await;
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let check = check(&report, "upstream_tls_trust");
    assert_eq!(check["status"], "error", "{report}");
    assert!(
        check["fix_hint"]
            .as_str()
            .is_some_and(|hint| hint.contains(PROXY_HINT)),
        "{report}"
    );
}

fn config(base_url: String, gateway_api_key: Option<String>) -> StoredGatewayConfig {
    let mut provider = ProviderPreset::Custom.create(PROVIDER_ID, "upstream-key");
    provider.base_url = base_url;
    provider.protocol = ProviderProtocol::OpenAiChat;
    provider.api_path = "/v1/chat/completions".to_owned();
    provider.model_source = ProviderModelSource::OpenAiCompatible {
        path: "/v1/models".to_owned(),
    };
    provider.cached_models = vec![ProviderModel {
        id: MODEL_ID.to_owned(),
        ..ProviderModel::default()
    }];
    provider.selected_models = vec![MODEL_ID.to_owned()];
    provider.models_refreshed_at_ms = Some(1);
    StoredGatewayConfig {
        gateway_api_key,
        providers: vec![provider],
        ..StoredGatewayConfig::default()
    }
}

fn save_config(root: &Path, config: &StoredGatewayConfig) {
    save_stored_config_to_path(&root.join("config.json"), config).unwrap();
}

/// Runs the binary against `root`, optionally through `proxy`. The shared
/// isolation points at a dead proxy and bypasses loopback; a real interception
/// needs neither, so both are replaced.
async fn run_cli(root: &Path, proxy: Option<&str>, args: &[&str]) -> Output {
    let root = root.to_path_buf();
    let proxy = proxy.map(str::to_owned);
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let mut command = common::cli(&root);
        if let Some(proxy) = proxy {
            command
                .env("HTTPS_PROXY", &proxy)
                .env("https_proxy", &proxy)
                .env_remove("NO_PROXY")
                .env_remove("no_proxy")
                .env_remove("ALL_PROXY")
                .env_remove("all_proxy");
        }
        command.args(&args).output().unwrap()
    })
    .await
    .unwrap()
}

fn last_line(stderr: &[u8]) -> &str {
    std::str::from_utf8(stderr).unwrap().lines().last().unwrap()
}

fn check<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .expect("doctor report lists checks")
        .iter()
        .find(|check| check["id"] == id)
        .unwrap_or_else(|| panic!("doctor report is missing {id}: {report}"))
}

/// A TLS upstream whose certificate is signed by a root no client trusts: the
/// shape a TLS-terminating proxy presents after re-signing a request.
async fn spawn_untrusted_upstream() -> SocketAddr {
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certified.signing_key.serialize_der(),
    ));
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![certified.cert.der().clone()], key)
    .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // Clients reject the root during the handshake, so nothing
                // after it is reachable by design.
                let _ = acceptor.accept(stream).await;
            });
        }
    });
    address
}

/// A CONNECT proxy that tunnels to the requested address and counts the
/// tunnels it opened, so a test can prove the proxy was in the path.
async fn spawn_connect_proxy() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let tunnels = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&tunnels);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let Some(target) = read_connect_target(&mut client).await else {
                    return;
                };
                let Ok(mut upstream) = TcpStream::connect(target).await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                if client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    (address, tunnels)
}

/// Reads the `CONNECT host:port` request head and answers with its target.
async fn read_connect_target(client: &mut TcpStream) -> Option<SocketAddr> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 512];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = client.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        head.extend_from_slice(&chunk[..read]);
    }
    let text = String::from_utf8_lossy(&head);
    text.lines().next()?.split_whitespace().nth(1)?.parse().ok()
}

/// A plain HTTP model catalog for the direct, healthy baseline.
async fn spawn_models_upstream() -> SocketAddr {
    let app = axum::Router::new().route(
        "/v1/models",
        get(|| async { Json(json!({"object": "list", "data": [{"id": MODEL_ID}]})) }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}

async fn wait_for_bind(path: &Path) -> String {
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(runtime) = serde_json::from_slice::<Value>(&bytes)
            && let Some(bind) = runtime["bind"].as_str()
        {
            return bind.to_owned();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the gateway never published runtime metadata"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_log(path: &Path, needle: &str) {
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
    loop {
        if std::fs::read_to_string(path).is_ok_and(|text| text.contains(needle)) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the gateway log never recorded {needle}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
